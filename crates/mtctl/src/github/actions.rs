//! [`Ci`] on GitHub Actions. The train starts the CI workflow with
//! `workflow_dispatch` (inputs `mode`, `batch`, `tip`) on the batch branch,
//! or on the target branch for a release, and the workflow reports back by
//! setting a commit status on the commit it tested.

use anyhow::{Context, Result, bail};
use merge_train_core::{BatchId, CiOutcome, Sha};
use serde::{Deserialize, Serialize};

use super::{CheckConclusion, Client, ListShape, Method, RunStatus, encode_path_segment};
use crate::ports::{Ci, CiRun, batch_branch};
use crate::settings::GitHubActionsSettings;

pub struct GitHubActions {
    client: Client,
    settings: GitHubActionsSettings,
    /// The target branch, where release runs are dispatched.
    target: String,
}

impl GitHubActions {
    pub fn new(client: Client, settings: GitHubActionsSettings, target: String) -> Self {
        Self {
            client,
            settings,
            target,
        }
    }

    /// The ref the workflow runs on for `run`, and the commit it tests.
    fn dispatched_at<'run>(&self, run: &'run CiRun) -> (String, &'run Sha) {
        match run {
            CiRun::Batch { batch, tip } => (batch_branch(*batch), tip),
            CiRun::Release { sha } => (self.target.clone(), sha),
        }
    }

    fn status_outcome(&self, sha: &Sha, context: &str) -> Result<Option<CiOutcome>> {
        let path = self.client.repo_path(&format!(
            "/commits/{}/statuses",
            encode_path_segment(&sha.0)
        ));
        let statuses: Vec<CommitStatus> = self.client.get_list(&path, ListShape::Array)?;
        Ok(ci_outcome(&statuses, context))
    }

    fn dispatch_ci(&self, git_ref: String, inputs: DispatchInputs) -> Result<()> {
        let path = self.client.repo_path(&format!(
            "/actions/workflows/{}/dispatches",
            encode_path_segment(&self.settings.workflow)
        ));
        let payload = serde_json::to_value(DispatchRequest { git_ref, inputs })?;
        self.client.call(Method::Post, &path, Some(&payload), &[])?;
        Ok(())
    }
}

impl Ci for GitHubActions {
    fn start(&self, run: &CiRun) -> Result<()> {
        let (git_ref, tip) = self.dispatched_at(run);
        let inputs = match run {
            CiRun::Batch { batch, .. } => DispatchInputs {
                mode: CiMode::Batch,
                batch: batch.0.to_string(),
                tip: tip.0.clone(),
            },
            CiRun::Release { .. } => DispatchInputs {
                mode: CiMode::Release,
                batch: "0".to_owned(),
                tip: tip.0.clone(),
            },
        };
        self.dispatch_ci(git_ref, inputs)
    }

    fn outcome(&self, run: &CiRun) -> Result<Option<CiOutcome>> {
        match run {
            CiRun::Batch { tip, .. } => self.status_outcome(tip, &self.settings.batch_status),
            CiRun::Release { sha } => self.status_outcome(sha, &self.settings.release_status),
        }
    }

    fn cancel_batch(&self, batch: BatchId) -> Result<()> {
        let path = self.client.repo_path(&format!(
            "/actions/workflows/{}/runs?branch={}",
            encode_path_segment(&self.settings.workflow),
            encode_path_segment(&batch_branch(batch))
        ));
        let runs: Vec<WorkflowRun> = self
            .client
            .get_list(&path, ListShape::Field("workflow_runs"))?;
        for run_id in unfinished_runs(&runs) {
            // 409: the run finished in the meantime.
            self.client.call(
                Method::Post,
                &self
                    .client
                    .repo_path(&format!("/actions/runs/{run_id}/cancel")),
                None,
                &[409],
            )?;
        }
        Ok(())
    }

    /// The logs of the jobs that failed in the newest run of the workflow
    /// for `run` at exactly its commit. Each failing job keeps only its
    /// tail, and the whole is at most `max_bytes`.
    fn failure_log(&self, run: &CiRun, max_bytes: usize) -> Result<String> {
        let (branch, tip) = self.dispatched_at(run);
        let path = self.client.repo_path(&format!(
            "/actions/workflows/{}/runs?branch={}&event=workflow_dispatch",
            encode_path_segment(&self.settings.workflow),
            encode_path_segment(&branch)
        ));
        let runs: Vec<WorkflowRun> = self
            .client
            .get_list(&path, ListShape::Field("workflow_runs"))?;
        let run_id = newest_run_at(&runs, tip).with_context(|| {
            format!("no run of {} on {branch} at {tip}", self.settings.workflow)
        })?;
        let jobs: Vec<Job> = self.client.get_list(
            &self
                .client
                .repo_path(&format!("/actions/runs/{run_id}/jobs")),
            ListShape::Field("jobs"),
        )?;
        let failed = failed_jobs(&jobs);
        if failed.is_empty() {
            bail!("CI run {run_id} has no failed jobs");
        }
        let per_job = max_bytes / failed.len();
        let mut log = String::new();
        for job in failed {
            // Answers with a redirect to the log blob, which ureq follows
            // without the Authorization header.
            let response = self.client.call(
                Method::Get,
                &self
                    .client
                    .repo_path(&format!("/actions/jobs/{}/logs", job.id)),
                None,
                &[],
            )?;
            log.push_str(&format!("===== job `{}` =====\n", job.name));
            log.push_str(&log_tail(&response.body, per_job));
            log.push('\n');
        }
        Ok(log)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum StatusState {
    Success,
    Failure,
    Error,
    Pending,
}

#[derive(Clone, Debug, Deserialize)]
struct CommitStatus {
    id: u64,
    context: String,
    state: StatusState,
}

#[derive(Clone, Debug, Deserialize)]
struct WorkflowRun {
    id: u64,
    status: RunStatus,
    #[serde(default)]
    head_sha: String,
}

#[derive(Clone, Debug, Deserialize)]
struct Job {
    id: u64,
    name: String,
    conclusion: Option<CheckConclusion>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum CiMode {
    Batch,
    Release,
}

#[derive(Debug, Serialize)]
struct DispatchInputs {
    mode: CiMode,
    batch: String,
    tip: String,
}

#[derive(Debug, Serialize)]
struct DispatchRequest {
    #[serde(rename = "ref")]
    git_ref: String,
    inputs: DispatchInputs,
}

/// The newest status with `context` decides; pending or absent means CI has
/// not finished.
fn ci_outcome(statuses: &[CommitStatus], context: &str) -> Option<CiOutcome> {
    let newest = statuses
        .iter()
        .filter(|status| status.context == context)
        .max_by_key(|status| status.id)?;
    match newest.state {
        StatusState::Success => Some(CiOutcome::Green),
        StatusState::Failure => Some(CiOutcome::Red),
        StatusState::Error => Some(CiOutcome::Cancelled),
        StatusState::Pending => None,
    }
}

fn unfinished_runs(runs: &[WorkflowRun]) -> Vec<u64> {
    runs.iter()
        .filter(|run| run.status != RunStatus::Completed)
        .map(|run| run.id)
        .collect()
}

/// Run ids grow over time, so the highest id at `tip` is the newest run.
fn newest_run_at(runs: &[WorkflowRun], tip: &Sha) -> Option<u64> {
    runs.iter()
        .filter(|run| run.head_sha == tip.0)
        .map(|run| run.id)
        .max()
}

fn failed_jobs(jobs: &[Job]) -> Vec<&Job> {
    jobs.iter()
        .filter(|job| {
            matches!(
                job.conclusion,
                Some(
                    CheckConclusion::Failure
                        | CheckConclusion::TimedOut
                        | CheckConclusion::StartupFailure
                )
            )
        })
        .collect()
}

/// The last lines of a job log that fit in `max_bytes`, without the
/// timestamp GitHub puts at the start of every line. A failure's cause is
/// almost always at the end.
fn log_tail(log: &str, max_bytes: usize) -> String {
    let mut kept: Vec<&str> = Vec::new();
    let mut size = 0;
    for line in log.lines().rev() {
        let line = strip_log_timestamp(line);
        if size + line.len() + 1 > max_bytes {
            break;
        }
        size += line.len() + 1;
        kept.push(line);
    }
    kept.reverse();
    kept.join("\n")
}

/// GitHub prefixes each log line with `2026-12-01T00:00:00.1234567Z `.
fn strip_log_timestamp(line: &str) -> &str {
    let line = line.strip_prefix('\u{feff}').unwrap_or(line);
    match line.split_once(' ') {
        Some((stamp, rest))
            if stamp.len() >= 20
                && stamp.ends_with('Z')
                && stamp.as_bytes()[4] == b'-'
                && stamp.as_bytes()[10] == b'T' =>
        {
            rest
        }
        _ => line,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::de::DeserializeOwned;
    use serde_json::Value;

    fn parse<T: DeserializeOwned>(json: &str) -> T {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn the_newest_status_for_the_context_decides() {
        // GitHub lists statuses newest first.
        let statuses: Vec<CommitStatus> = parse(
            r#"[
              {"id": 30, "state": "failure", "context": "merge-train/ci", "description": "red",
               "target_url": "https://example.test/run/2", "created_at": "2026-12-02T11:00:00Z"},
              {"id": 29, "state": "pending", "context": "merge-train/ci", "description": null,
               "target_url": null, "created_at": "2026-12-02T10:00:00Z"},
              {"id": 31, "state": "success", "context": "other", "description": null,
               "target_url": null, "created_at": "2026-12-02T12:00:00Z"}
            ]"#,
        );

        assert_eq!(
            ci_outcome(&statuses, "merge-train/ci"),
            Some(CiOutcome::Red)
        );
        assert_eq!(ci_outcome(&statuses, "other"), Some(CiOutcome::Green));
        assert_eq!(ci_outcome(&statuses, "merge-train/release"), None);
    }

    #[test]
    fn status_states_map_to_outcomes() {
        let outcome = |state: &str| {
            let statuses: Vec<CommitStatus> = parse(&format!(
                r#"[{{"id": 1, "state": "{state}", "context": "ci"}}]"#
            ));
            ci_outcome(&statuses, "ci")
        };

        assert_eq!(outcome("success"), Some(CiOutcome::Green));
        assert_eq!(outcome("failure"), Some(CiOutcome::Red));
        assert_eq!(outcome("error"), Some(CiOutcome::Cancelled));
        assert_eq!(outcome("pending"), None);
    }

    #[test]
    fn only_unfinished_runs_are_cancelled() {
        let response: Value = parse(
            r#"{
              "total_count": 3,
              "workflow_runs": [
                {"id": 7, "name": "CI", "head_branch": "merge-train/batch-3", "status": "completed", "conclusion": "success"},
                {"id": 8, "name": "CI", "head_branch": "merge-train/batch-3", "status": "in_progress", "conclusion": null},
                {"id": 9, "name": "CI", "head_branch": "merge-train/batch-3", "status": "queued", "conclusion": null}
              ]
            }"#,
        );
        let runs: Vec<WorkflowRun> =
            serde_json::from_value(response["workflow_runs"].clone()).unwrap();

        assert_eq!(unfinished_runs(&runs), vec![8, 9]);
    }

    #[test]
    fn triage_reads_the_newest_run_at_the_tip() {
        let runs: Vec<WorkflowRun> = parse(
            r#"[
              {"id": 40, "status": "completed", "head_sha": "aaa"},
              {"id": 42, "status": "completed", "head_sha": "bbb"},
              {"id": 41, "status": "completed", "head_sha": "bbb"},
              {"id": 43, "status": "completed", "head_sha": "ccc"}
            ]"#,
        );

        assert_eq!(newest_run_at(&runs, &Sha::new("bbb")), Some(42));
        assert_eq!(newest_run_at(&runs, &Sha::new("ddd")), None);
    }

    #[test]
    fn triage_reads_only_failed_jobs() {
        let jobs: Vec<Job> = parse(
            r#"[
              {"id": 1, "name": "check", "conclusion": "failure"},
              {"id": 2, "name": "lint", "conclusion": "success"},
              {"id": 3, "name": "report", "conclusion": null},
              {"id": 4, "name": "slow", "conclusion": "timed_out"},
              {"id": 5, "name": "other", "conclusion": "cancelled"}
            ]"#,
        );

        let ids: Vec<u64> = failed_jobs(&jobs).iter().map(|job| job.id).collect();
        assert_eq!(ids, vec![1, 4]);
    }

    #[test]
    fn log_tails_keep_the_end_without_timestamps() {
        let log = "\u{feff}2026-12-01T10:00:00.0000000Z Run cargo test\n\
                   2026-12-01T10:00:01.0000000Z test engine::lands ... ok\n\
                   2026-12-01T10:00:02.0000000Z test engine::splits ... FAILED\n\
                   2026-12-01T10:00:03.0000000Z ##[error]Process completed with exit code 101.";

        assert_eq!(
            log_tail(log, 1000),
            "Run cargo test\ntest engine::lands ... ok\ntest engine::splits ... FAILED\n\
             ##[error]Process completed with exit code 101."
        );
        assert_eq!(
            log_tail(log, 80),
            "test engine::splits ... FAILED\n##[error]Process completed with exit code 101."
        );
        assert_eq!(log_tail("plain line", 100), "plain line");
    }

    #[test]
    fn dispatch_bodies_match_the_workflow_inputs() {
        let request = DispatchRequest {
            git_ref: batch_branch(BatchId(3)),
            inputs: DispatchInputs {
                mode: CiMode::Batch,
                batch: "3".to_owned(),
                tip: "abc".to_owned(),
            },
        };

        assert_eq!(
            serde_json::to_value(request).unwrap(),
            serde_json::json!({
                "ref": "merge-train/batch-3",
                "inputs": {"mode": "batch", "batch": "3", "tip": "abc"}
            })
        );
    }
}
