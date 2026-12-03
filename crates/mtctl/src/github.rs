//! [`Forge`] over the GitHub REST API, as the GITHUB_TOKEN of an Actions run.
//!
//! Calls are budgeted: the token gets 1000 requests an hour per repository,
//! and a pass runs every few minutes. PRs the train already holds at their
//! current head cost nothing beyond the PR list, each PR keeps one comment
//! that is only edited when its text changes, and the decision logic lives in
//! pure functions below so it is tested without a network.

use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use merge_train_core::{
    BatchId, BatchPhase, Blocker, CiOutcome, CiReport, EjectReason, Millis, Notice, PrFacts,
    PrNumber, ReleasePhase, RequeueReason, Sha, Snapshot, State,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::ports::{Forge, batch_branch};
use crate::runtime::DEV;
use crate::settings::Settings;

const API_ROOT: &str = "https://api.github.com";
const PAGE_SIZE: usize = 100;
/// Stops a runaway listing; long lists are truncated, as Mergify does.
const MAX_PAGES: usize = 10;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Marks the one comment per PR that the train keeps up to date.
const STICKY_MARKER: &str = "<!-- merge-train -->";
const WORKFLOWS_DIRECTORY: &str = ".github/workflows/";
/// The tracking issue whose body is the train's status view. It carries the
/// train label and starts with its own marker.
const STATUS_TITLE: &str = "Merge train";
const STATUS_MARKER: &str = "<!-- merge-train-status -->";

pub struct GitHub {
    agent: ureq::Agent,
    repo: String,
    token: String,
    settings: Settings,
    /// Sticky comments seen or written this pass, so each notice costs at most
    /// one listing per PR.
    sticky_comments: RefCell<HashMap<PrNumber, IssueComment>>,
}

impl GitHub {
    pub fn new(repo: &str, token: String, settings: &Settings) -> Result<Self> {
        match repo.split_once('/') {
            Some((owner, name)) if !owner.is_empty() && !name.is_empty() && !name.contains('/') => {
            }
            _ => bail!("repository must be owner/name, got {repo:?}"),
        }
        if token.is_empty() {
            bail!("the GitHub token is empty");
        }
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(REQUEST_TIMEOUT))
            .build();
        Ok(Self {
            agent: ureq::Agent::new_with_config(config),
            repo: repo.to_owned(),
            token,
            settings: settings.clone(),
            sticky_comments: RefCell::new(HashMap::new()),
        })
    }

    fn repo_path(&self, rest: &str) -> String {
        format!("/repos/{}{rest}", self.repo)
    }

    fn send(&self, method: Method, path: &str, payload: Option<&Value>) -> Result<ApiResponse> {
        let url = format!("{API_ROOT}{path}");
        let result = match method {
            Method::Get => self.with_headers(self.agent.get(&url)).call(),
            Method::Delete => self.with_headers(self.agent.delete(&url)).call(),
            Method::Post | Method::Patch => {
                let request = match method {
                    Method::Patch => self.agent.patch(&url),
                    _ => self.agent.post(&url),
                };
                let request = self.with_headers(request);
                match payload {
                    Some(payload) => request.send_json(payload),
                    None => request.send_empty(),
                }
            }
        };
        let mut response = result.with_context(|| format!("{method} {path}"))?;
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .with_context(|| format!("{method} {path}: read the response body"))?;
        Ok(ApiResponse {
            method,
            path: path.to_owned(),
            status,
            body,
        })
    }

    fn with_headers<Body>(
        &self,
        request: ureq::RequestBuilder<Body>,
    ) -> ureq::RequestBuilder<Body> {
        request
            .header("Authorization", format!("Bearer {}", self.token))
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .header("User-Agent", "merge-train")
    }

    /// Sends and fails on anything but 2xx, or on a status in `tolerated`.
    fn call(
        &self,
        method: Method,
        path: &str,
        payload: Option<&Value>,
        tolerated: &[u16],
    ) -> Result<ApiResponse> {
        let response = self.send(method, path, payload)?;
        if response.is_success() || tolerated.contains(&response.status) {
            Ok(response)
        } else {
            Err(response.error())
        }
    }

    /// Every page of a list endpoint. `items` names the array field for
    /// endpoints that wrap their list in an object.
    fn get_list<T: DeserializeOwned>(&self, path: &str, items: ListShape) -> Result<Vec<T>> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut all = Vec::new();
        for page in 1..=MAX_PAGES {
            let page_path = format!("{path}{separator}per_page={PAGE_SIZE}&page={page}");
            let response = self.call(Method::Get, &page_path, None, &[])?;
            let page_items: Vec<T> = match items {
                ListShape::Array => response.json()?,
                ListShape::Field(field) => {
                    let mut wrapper: Value = response.json()?;
                    let list = wrapper.get_mut(field).map(Value::take).with_context(|| {
                        format!("GET {page_path}: no `{field}` in the response")
                    })?;
                    serde_json::from_value(list)
                        .with_context(|| format!("GET {page_path}: parse `{field}`"))?
                }
            };
            let count = page_items.len();
            all.extend(page_items);
            if count < PAGE_SIZE {
                break;
            }
        }
        Ok(all)
    }

    fn dev_head(&self) -> Result<Option<Sha>> {
        let path = self.repo_path(&format!("/git/ref/heads/{}", encode_path_segment(DEV)));
        let response = self.call(Method::Get, &path, None, &[404])?;
        if response.status == 404 {
            return Ok(None);
        }
        let reference: GitReference = response.json()?;
        Ok(Some(Sha(reference.object.sha)))
    }

    fn pull_request_facts(&self, state: &State, pull_request: &PullRequest) -> Result<PrFacts> {
        let pr = PrNumber(pull_request.number);
        let head = Sha(pull_request.head.sha.clone());
        // observe ignores readiness and label time of a PR the train already
        // holds at this head, and it passed the entry bar to get there.
        if let Some(tracked) = state
            .tracked()
            .find(|tracked| tracked.pr == pr && tracked.head == head)
        {
            return Ok(PrFacts {
                pr,
                head,
                labeled_at: tracked.queued_at,
                blocked: None,
            });
        }
        let blocked = self.entry_blocker(pull_request, &head)?;
        // Label time only orders ready PRs, so it is not fetched for the rest.
        let labeled_at = match blocked {
            None => self.labeled_at(pr)?,
            Some(_) => 0,
        };
        Ok(PrFacts {
            pr,
            head,
            labeled_at,
            blocked,
        })
    }

    /// Checked cheapest first, and the permanent blocker before the checks so
    /// the author hears that waiting will not help.
    fn entry_blocker(&self, pull_request: &PullRequest, head: &Sha) -> Result<Option<Blocker>> {
        if pull_request.draft {
            return Ok(Some(Blocker::Draft));
        }
        if self.touches_workflows(PrNumber(pull_request.number))? {
            return Ok(Some(Blocker::ChangesWorkflows));
        }
        self.checks_blocker(head)
    }

    fn checks_blocker(&self, head: &Sha) -> Result<Option<Blocker>> {
        if self.settings.required_checks.is_empty() {
            return Ok(None);
        }
        let path = self.repo_path(&format!(
            "/commits/{}/check-runs",
            encode_path_segment(&head.0)
        ));
        let check_runs: Vec<CheckRun> = self.get_list(&path, ListShape::Field("check_runs"))?;
        Ok(required_checks_blocker(
            &check_runs,
            &self.settings.required_checks,
        ))
    }

    fn touches_workflows(&self, pr: PrNumber) -> Result<bool> {
        let files: Vec<ChangedFile> = self.get_list(
            &self.repo_path(&format!("/pulls/{}/files", pr.0)),
            ListShape::Array,
        )?;
        Ok(changes_workflows(&files))
    }

    fn labeled_at(&self, pr: PrNumber) -> Result<Millis> {
        let events: Vec<IssueEvent> = self.get_list(
            &self.repo_path(&format!("/issues/{}/events", pr.0)),
            ListShape::Array,
        )?;
        match last_labeled_at(&events, &self.settings.label)? {
            Some(labeled_at) => Ok(labeled_at),
            // The labeled event fell past the page cap; queue it last.
            None => Ok(Millis::MAX),
        }
    }

    fn status_outcome(&self, sha: &Sha, context: &str) -> Result<Option<CiOutcome>> {
        let path = self.repo_path(&format!(
            "/commits/{}/statuses",
            encode_path_segment(&sha.0)
        ));
        let statuses: Vec<CommitStatus> = self.get_list(&path, ListShape::Array)?;
        Ok(ci_outcome(&statuses, context))
    }

    fn sticky_comment(&self, pr: PrNumber) -> Result<Option<IssueComment>> {
        if let Some(comment) = self.sticky_comments.borrow().get(&pr) {
            return Ok(Some(comment.clone()));
        }
        let comments: Vec<IssueComment> = self.get_list(
            &self.repo_path(&format!("/issues/{}/comments", pr.0)),
            ListShape::Array,
        )?;
        let sticky = find_sticky_comment(&comments).cloned();
        if let Some(comment) = &sticky {
            self.sticky_comments
                .borrow_mut()
                .insert(pr, comment.clone());
        }
        Ok(sticky)
    }

    /// The logs of the jobs that failed in the newest CI run on
    /// `batch_branch(batch)` at exactly `tip`, for triage. Each failing job
    /// keeps only its tail, and the whole is at most `max_bytes`.
    pub fn failed_ci_log(&self, batch: BatchId, tip: &Sha, max_bytes: usize) -> Result<String> {
        let path = self.repo_path(&format!(
            "/actions/workflows/{}/runs?branch={}&event=workflow_dispatch",
            encode_path_segment(&self.settings.ci_workflow),
            encode_path_segment(&batch_branch(batch))
        ));
        let runs: Vec<WorkflowRun> = self.get_list(&path, ListShape::Field("workflow_runs"))?;
        let run_id = newest_run_at(&runs, tip)
            .with_context(|| format!("no CI run of batch {batch} at {tip}"))?;
        let jobs: Vec<Job> = self.get_list(
            &self.repo_path(&format!("/actions/runs/{run_id}/jobs")),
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
            let response = self.call(
                Method::Get,
                &self.repo_path(&format!("/actions/jobs/{}/logs", job.id)),
                None,
                &[],
            )?;
            log.push_str(&format!("===== job `{}` =====\n", job.name));
            log.push_str(&log_tail(&response.body, per_job));
            log.push('\n');
        }
        Ok(log)
    }

    /// A PR's title, for telling triage what each PR in a batch is.
    pub fn pr_title(&self, pr: PrNumber) -> Result<String> {
        let response = self.call(
            Method::Get,
            &self.repo_path(&format!("/pulls/{}", pr.0)),
            None,
            &[],
        )?;
        let pull_request: PullRequestTitle = response.json()?;
        Ok(pull_request.title)
    }

    /// Creates or edits the PR's one train comment; no call if it already says
    /// `body`.
    fn write_sticky(&self, pr: PrNumber, body: String) -> Result<()> {
        let comment = match self.sticky_comment(pr)? {
            Some(existing) if existing.body.as_deref() == Some(body.as_str()) => return Ok(()),
            Some(existing) => {
                let path = self.repo_path(&format!("/issues/comments/{}", existing.id));
                self.call(
                    Method::Patch,
                    &path,
                    Some(&serde_json::json!({ "body": body })),
                    &[],
                )?
                .json::<IssueComment>()?
            }
            None => {
                let path = self.repo_path(&format!("/issues/{}/comments", pr.0));
                self.call(
                    Method::Post,
                    &path,
                    Some(&serde_json::json!({ "body": body })),
                    &[],
                )?
                .json::<IssueComment>()?
            }
        };
        self.sticky_comments.borrow_mut().insert(pr, comment);
        Ok(())
    }

    fn remove_label(&self, pr: PrNumber) -> Result<()> {
        let path = self.repo_path(&format!(
            "/issues/{}/labels/{}",
            pr.0,
            encode_path_segment(&self.settings.label)
        ));
        // 404: the label is already gone.
        self.call(Method::Delete, &path, None, &[404])?;
        Ok(())
    }

    fn dispatch_ci(&self, git_ref: String, inputs: DispatchInputs) -> Result<()> {
        let path = self.repo_path(&format!(
            "/actions/workflows/{}/dispatches",
            encode_path_segment(&self.settings.ci_workflow)
        ));
        let payload = serde_json::to_value(DispatchRequest { git_ref, inputs })?;
        self.call(Method::Post, &path, Some(&payload), &[])?;
        Ok(())
    }
}

impl Forge for GitHub {
    fn snapshot(&self, state: &State) -> Result<Snapshot> {
        let dev = self.dev_head()?;

        let path = self.repo_path(&format!(
            "/pulls?state=open&base={}",
            encode_path_segment(DEV)
        ));
        let pull_requests: Vec<PullRequest> = self.get_list(&path, ListShape::Array)?;
        let prs = pull_requests
            .iter()
            .filter(|pull_request| pull_request.has_label(&self.settings.label))
            .map(|pull_request| {
                self.pull_request_facts(state, pull_request)
                    .with_context(|| format!("facts for PR #{}", pull_request.number))
            })
            .collect::<Result<Vec<_>>>()?;

        let mut ci = Vec::new();
        for batch in &state.stack {
            if let BatchPhase::Testing { tip, .. } = &batch.phase
                && let Some(outcome) = self.status_outcome(tip, &self.settings.ci_status)?
            {
                ci.push(CiReport {
                    batch: batch.id,
                    tip: tip.clone(),
                    outcome,
                });
            }
        }

        let release_ci = match &state.release {
            Some(ReleasePhase::Testing { sha }) => self
                .status_outcome(sha, &self.settings.release_status)?
                .map(|outcome| (sha.clone(), outcome)),
            _ => None,
        };

        Ok(Snapshot {
            dev,
            prs,
            ci,
            release_ci,
        })
    }

    fn notify(&self, pr: PrNumber, notice: &Notice) -> Result<()> {
        self.write_sticky(pr, render_sticky(notice))
    }

    fn explain_blocked(&self, pr: PrNumber, head: &Sha, blocker: Blocker) -> Result<()> {
        if blocker == Blocker::ChangesWorkflows {
            // Otherwise every pass pays to find out again.
            self.remove_label(pr)?;
        }
        self.write_sticky(pr, render_blocked(&self.settings, head, blocker))
    }

    fn eject(&self, pr: PrNumber, head: &Sha, reason: &EjectReason) -> Result<()> {
        self.remove_label(pr)?;
        let body = render_eject(&self.repo, &self.settings.label, head, reason);
        // A new comment notifies the author; the sticky one stops showing
        // where the PR was in the train.
        let comments_path = self.repo_path(&format!("/issues/{}/comments", pr.0));
        self.call(
            Method::Post,
            &comments_path,
            Some(&serde_json::json!({ "body": body })),
            &[],
        )?;
        self.write_sticky(pr, format!("{STICKY_MARKER}\n{body}"))
    }

    fn start_ci(&self, batch: BatchId, tip: &Sha) -> Result<()> {
        self.dispatch_ci(
            batch_branch(batch),
            DispatchInputs {
                mode: CiMode::Batch,
                batch: batch.0.to_string(),
                tip: tip.0.clone(),
            },
        )
    }

    fn cancel_ci(&self, batch: BatchId) -> Result<()> {
        let path = self.repo_path(&format!(
            "/actions/workflows/{}/runs?branch={}",
            encode_path_segment(&self.settings.ci_workflow),
            encode_path_segment(&batch_branch(batch))
        ));
        let runs: Vec<WorkflowRun> = self.get_list(&path, ListShape::Field("workflow_runs"))?;
        for run_id in unfinished_runs(&runs) {
            // 409: the run finished in the meantime.
            self.call(
                Method::Post,
                &self.repo_path(&format!("/actions/runs/{run_id}/cancel")),
                None,
                &[409],
            )?;
        }
        Ok(())
    }

    fn start_release_ci(&self, sha: &Sha) -> Result<()> {
        self.dispatch_ci(
            DEV.to_owned(),
            DispatchInputs {
                mode: CiMode::Release,
                batch: "0".to_owned(),
                tip: sha.0.clone(),
            },
        )
    }

    fn publish_status(&self, view: &str) -> Result<()> {
        let body = format!("{STATUS_MARKER}\n{view}");
        // Closed issues count too, so closing it does not spawn a new one.
        let path = self.repo_path(&format!(
            "/issues?state=all&sort=created&direction=asc&labels={}",
            encode_path_segment(&self.settings.label)
        ));
        let issues: Vec<Issue> = self.get_list(&path, ListShape::Array)?;
        match find_status_issue(&issues) {
            Some(issue) if issue.body.as_deref() == Some(body.as_str()) => {}
            Some(issue) => {
                self.call(
                    Method::Patch,
                    &self.repo_path(&format!("/issues/{}", issue.number)),
                    Some(&serde_json::json!({ "body": body })),
                    &[],
                )?;
            }
            None => {
                self.call(
                    Method::Post,
                    &self.repo_path("/issues"),
                    Some(&serde_json::json!({
                        "title": STATUS_TITLE,
                        "body": body,
                        "labels": [self.settings.label],
                    })),
                    &[],
                )?;
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Get,
    Post,
    Patch,
    Delete,
}

impl fmt::Display for Method {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
        })
    }
}

#[derive(Clone, Copy, Debug)]
enum ListShape {
    Array,
    Field(&'static str),
}

struct ApiResponse {
    method: Method,
    path: String,
    status: u16,
    body: String,
}

impl ApiResponse {
    fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn error(&self) -> anyhow::Error {
        anyhow::anyhow!(
            "{} {} returned {}: {}",
            self.method,
            self.path,
            self.status,
            self.body
        )
    }

    fn json<T: DeserializeOwned>(&self) -> Result<T> {
        serde_json::from_str(&self.body).with_context(|| {
            format!(
                "{} {}: parse the response: {}",
                self.method, self.path, self.body
            )
        })
    }
}

#[derive(Deserialize)]
struct GitReference {
    object: GitObject,
}

#[derive(Deserialize)]
struct GitObject {
    sha: String,
}

#[derive(Clone, Debug, Deserialize)]
struct PullRequest {
    number: u64,
    #[serde(default)]
    draft: bool,
    head: PullRequestHead,
    #[serde(default)]
    labels: Vec<Label>,
}

impl PullRequest {
    fn has_label(&self, label: &str) -> bool {
        self.labels.iter().any(|candidate| candidate.name == label)
    }
}

#[derive(Clone, Debug, Deserialize)]
struct PullRequestHead {
    sha: String,
}

#[derive(Clone, Debug, Deserialize)]
struct Label {
    name: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RunStatus {
    Completed,
    Queued,
    InProgress,
    Waiting,
    Requested,
    Pending,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum CheckConclusion {
    Success,
    Neutral,
    Skipped,
    Failure,
    Cancelled,
    TimedOut,
    ActionRequired,
    Stale,
    StartupFailure,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, Deserialize)]
struct CheckRun {
    id: u64,
    name: String,
    status: RunStatus,
    conclusion: Option<CheckConclusion>,
}

#[derive(Clone, Debug, Deserialize)]
struct ChangedFile {
    filename: String,
    previous_filename: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum IssueEventKind {
    Labeled,
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, Deserialize)]
struct IssueEvent {
    event: IssueEventKind,
    label: Option<Label>,
    created_at: String,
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

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
struct IssueComment {
    id: u64,
    body: Option<String>,
}

/// The issues endpoint lists PRs too; they carry `pull_request`.
#[derive(Clone, Debug, Deserialize)]
struct Issue {
    number: u64,
    title: String,
    body: Option<String>,
    pull_request: Option<Value>,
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

#[derive(Deserialize)]
struct PullRequestTitle {
    title: String,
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

/// `None` when every required check has a finished, passing run. The newest
/// run per name counts, so a rerun replaces the run it reran. A failed check
/// outranks one still running: the author has something to fix.
fn required_checks_blocker(check_runs: &[CheckRun], required: &[String]) -> Option<Blocker> {
    let mut blocker = None;
    for name in required {
        let newest = check_runs
            .iter()
            .filter(|run| run.name == *name)
            .max_by_key(|run| run.id);
        match newest {
            Some(run) if run.status == RunStatus::Completed => {
                if !matches!(
                    run.conclusion,
                    Some(
                        CheckConclusion::Success
                            | CheckConclusion::Neutral
                            | CheckConclusion::Skipped
                    )
                ) {
                    return Some(Blocker::ChecksFailed);
                }
            }
            _ => blocker = Some(Blocker::ChecksPending),
        }
    }
    blocker
}

/// The GITHUB_TOKEN cannot push workflow changes, so such PRs merge by hand.
fn changes_workflows(files: &[ChangedFile]) -> bool {
    files.iter().any(|file| {
        file.filename.starts_with(WORKFLOWS_DIRECTORY)
            || file
                .previous_filename
                .as_deref()
                .is_some_and(|previous| previous.starts_with(WORKFLOWS_DIRECTORY))
    })
}

/// When `label` was most recently added.
fn last_labeled_at(events: &[IssueEvent], label: &str) -> Result<Option<Millis>> {
    let mut latest = None;
    for event in events {
        if event.event == IssueEventKind::Labeled
            && event
                .label
                .as_ref()
                .is_some_and(|candidate| candidate.name == label)
        {
            let at = parse_timestamp(&event.created_at)?;
            latest = latest.max(Some(at));
        }
    }
    Ok(latest)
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

fn find_sticky_comment(comments: &[IssueComment]) -> Option<&IssueComment> {
    comments.iter().find(|comment| {
        comment
            .body
            .as_deref()
            .is_some_and(|body| body.starts_with(STICKY_MARKER))
    })
}

/// The oldest issue (not PR) with the status title and marker.
fn find_status_issue(issues: &[Issue]) -> Option<&Issue> {
    issues
        .iter()
        .filter(|issue| {
            issue.pull_request.is_none()
                && issue.title == STATUS_TITLE
                && issue
                    .body
                    .as_deref()
                    .is_some_and(|body| body.starts_with(STATUS_MARKER))
        })
        .min_by_key(|issue| issue.number)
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

fn render_sticky(notice: &Notice) -> String {
    let sentence = match notice {
        Notice::Queued => "Queued for the merge train.".to_owned(),
        Notice::Batched { batch } => format!("Testing in batch {batch}."),
        Notice::Requeued { why, .. } => format!("Back in the queue: {}.", requeue_words(*why)),
        Notice::Merged { batch, dev } => {
            format!("Merged into `dev` in batch {batch} ({}).", short_sha(dev))
        }
        Notice::Deferred { behind, .. } => {
            let names = pr_names(behind);
            format!(
                "Back in the queue: it conflicts with {names}, landing ahead of it. It is \
                 tried again once {names} {} landed.",
                if behind.len() == 1 { "has" } else { "have" }
            )
        }
    };
    format!("{STICKY_MARKER}\n{sentence}")
}

fn render_blocked(settings: &Settings, head: &Sha, blocker: Blocker) -> String {
    let checks = settings
        .required_checks
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let head = short_sha(head);
    let sentence = match blocker {
        Blocker::Draft => {
            "Not queued: this PR is a draft. It queues once it is ready for review.".to_owned()
        }
        Blocker::ChecksPending => {
            format!("Not queued yet: waiting for {checks} to pass on {head}.")
        }
        Blocker::ChecksFailed => format!(
            "Not queued: {checks} did not pass on {head}. It queues once a new commit or a \
             rerun passes."
        ),
        Blocker::ChangesWorkflows => format!(
            "This PR can never ride the merge train: it changes `.github/workflows/`, which \
             the train's token cannot push. Removed the `{}` label; merge it by hand.",
            settings.label
        ),
    };
    format!("{STICKY_MARKER}\n{sentence}")
}

fn requeue_words(why: RequeueReason) -> &'static str {
    match why {
        RequeueReason::BelowFailed => "a batch ahead of it failed CI",
        RequeueReason::Splitting => "its batch failed CI and is being split to find the cause",
        RequeueReason::BatchChanged => {
            "another PR in its batch changed, left the train, or conflicted"
        }
        RequeueReason::DevMoved => "`dev` moved under the train",
    }
}

fn render_eject(repo: &str, label: &str, head: &Sha, reason: &EjectReason) -> String {
    let why = match reason {
        EjectReason::Conflict { base, clashes_with } if clashes_with.is_empty() => format!(
            "Removed from the merge train: {} conflicts with `dev` at {}.",
            short_sha(head),
            short_sha(base)
        ),
        EjectReason::Conflict { clashes_with, .. } => format!(
            "Removed from the merge train: {} conflicts with {} (landing ahead of it).",
            short_sha(head),
            pr_names(clashes_with)
        ),
        EjectReason::FailedCi { tip } => format!(
            "Removed from the merge train: CI failed with this PR alone on a green base \
             (https://github.com/{repo}/commit/{tip})."
        ),
    };
    format!("{why}\n\nFix it and add the `{label}` label again.")
}

/// "#1", "#1 and #2", "#1, #2 and #3".
fn pr_names(prs: &[PrNumber]) -> String {
    let names: Vec<String> = prs.iter().map(PrNumber::to_string).collect();
    match names.split_last() {
        None => String::new(),
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
    }
}

fn short_sha(sha: &Sha) -> &str {
    sha.0.get(..7).unwrap_or(&sha.0)
}

/// Percent-encodes everything outside the URL unreserved set.
fn encode_path_segment(segment: &str) -> String {
    let mut encoded = String::with_capacity(segment.len());
    for byte in segment.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

/// GitHub's REST timestamps: `YYYY-MM-DDTHH:MM:SSZ`, optionally with
/// fractional seconds.
fn parse_timestamp(text: &str) -> Result<Millis> {
    let invalid = || anyhow::anyhow!("not a UTC timestamp: {text:?}");
    let without_zone = text.strip_suffix('Z').ok_or_else(invalid)?;
    let (date, time) = without_zone.split_once('T').ok_or_else(invalid)?;
    let (time, fraction) = match time.split_once('.') {
        Some((time, fraction)) => (time, Some(fraction)),
        None => (time, None),
    };
    let numbers = |part: &str, count: usize| -> Result<Vec<u64>> {
        let fields: Vec<u64> = part
            .split([':', '-'])
            .map(|field| field.parse::<u64>().map_err(|_| invalid()))
            .collect::<Result<_>>()?;
        if fields.len() == count {
            Ok(fields)
        } else {
            Err(invalid())
        }
    };
    let date = numbers(date, 3)?;
    let time = numbers(time, 3)?;
    let (year, month, day) = (date[0], date[1], date[2]);
    if year < 1970
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || time[0] > 23
        || time[1] > 59
        || time[2] > 60
    {
        return Err(invalid());
    }
    let milliseconds = match fraction {
        None => 0,
        Some(digits) if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) => {
            let padded = format!("{digits:0<3}");
            padded[..3].parse::<u64>().map_err(|_| invalid())?
        }
        Some(_) => return Err(invalid()),
    };
    let days = days_since_epoch(year, month, day);
    Ok(((days * 24 + time[0]) * 60 + time[1]) * 60_000 + time[2] * 1000 + milliseconds)
}

/// Howard Hinnant's days-from-civil, for dates on or after 1970-01-01.
fn days_since_epoch(year: u64, month: u64, day: u64) -> u64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year / 400;
    let year_of_era = year - era * 400;
    let shifted_month = (month + 9) % 12;
    let day_of_year = (153 * shifted_month + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse<T: DeserializeOwned>(json: &str) -> T {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn required_checks_use_the_newest_run_per_name() {
        let response: Value = parse(
            r#"{
              "total_count": 4,
              "check_runs": [
                {"id": 11, "name": "check", "head_sha": "abc", "status": "completed", "conclusion": "failure",
                 "started_at": "2026-12-02T10:00:00Z", "completed_at": "2026-12-02T10:05:00Z"},
                {"id": 15, "name": "check", "head_sha": "abc", "status": "completed", "conclusion": "success",
                 "started_at": "2026-12-02T10:10:00Z", "completed_at": "2026-12-02T10:15:00Z"},
                {"id": 12, "name": "lint", "head_sha": "abc", "status": "completed", "conclusion": "skipped",
                 "started_at": "2026-12-02T10:00:00Z", "completed_at": "2026-12-02T10:00:01Z"},
                {"id": 13, "name": "docs", "head_sha": "abc", "status": "in_progress", "conclusion": null,
                 "started_at": "2026-12-02T10:00:00Z", "completed_at": null}
              ]
            }"#,
        );
        let runs: Vec<CheckRun> = serde_json::from_value(response["check_runs"].clone()).unwrap();

        assert_eq!(
            required_checks_blocker(&runs, &["check".to_owned(), "lint".to_owned()]),
            None
        );
        assert_eq!(
            required_checks_blocker(&runs, &["docs".to_owned()]),
            Some(Blocker::ChecksPending)
        );
        assert_eq!(
            required_checks_blocker(&runs, &["missing".to_owned()]),
            Some(Blocker::ChecksPending)
        );
        assert_eq!(required_checks_blocker(&runs, &[]), None);
    }

    #[test]
    fn a_rerun_that_fails_blocks_entry() {
        let runs: Vec<CheckRun> = parse(
            r#"[
              {"id": 20, "name": "check", "status": "completed", "conclusion": "success"},
              {"id": 21, "name": "check", "status": "completed", "conclusion": "timed_out"},
              {"id": 22, "name": "neutral", "status": "completed", "conclusion": "neutral"},
              {"id": 23, "name": "odd", "status": "completed", "conclusion": "some_new_conclusion"}
            ]"#,
        );

        assert_eq!(
            required_checks_blocker(&runs, &["check".to_owned()]),
            Some(Blocker::ChecksFailed)
        );
        assert_eq!(
            required_checks_blocker(&runs, &["neutral".to_owned()]),
            None
        );
        assert_eq!(
            required_checks_blocker(&runs, &["odd".to_owned()]),
            Some(Blocker::ChecksFailed)
        );
    }

    #[test]
    fn a_failed_check_outranks_one_still_running() {
        let runs: Vec<CheckRun> = parse(
            r#"[
              {"id": 1, "name": "slow", "status": "queued", "conclusion": null},
              {"id": 2, "name": "check", "status": "completed", "conclusion": "failure"}
            ]"#,
        );

        assert_eq!(
            required_checks_blocker(&runs, &["slow".to_owned(), "check".to_owned()]),
            Some(Blocker::ChecksFailed)
        );
    }

    #[test]
    fn blocked_prs_are_told_why_they_do_not_queue() {
        let settings = Settings {
            required_checks: vec!["check".to_owned(), "lint".to_owned()],
            ..Settings::default()
        };
        let head = Sha::new("0123456789abcdef");

        assert_eq!(
            render_blocked(&settings, &head, Blocker::Draft),
            "<!-- merge-train -->\nNot queued: this PR is a draft. It queues once it is ready \
             for review."
        );
        assert_eq!(
            render_blocked(&settings, &head, Blocker::ChecksPending),
            "<!-- merge-train -->\nNot queued yet: waiting for `check`, `lint` to pass on 0123456."
        );
        assert_eq!(
            render_blocked(&settings, &head, Blocker::ChecksFailed),
            "<!-- merge-train -->\nNot queued: `check`, `lint` did not pass on 0123456. It \
             queues once a new commit or a rerun passes."
        );
        assert_eq!(
            render_blocked(&settings, &head, Blocker::ChangesWorkflows),
            "<!-- merge-train -->\nThis PR can never ride the merge train: it changes \
             `.github/workflows/`, which the train's token cannot push. Removed the \
             `merge-train` label; merge it by hand."
        );
    }

    #[test]
    fn workflow_changes_include_renames_out_of_the_directory() {
        let plain: Vec<ChangedFile> = parse(
            r#"[
              {"sha": "1", "filename": "src/main.rs", "status": "modified", "additions": 1, "deletions": 0, "changes": 1},
              {"sha": "2", "filename": ".github/dependabot.yml", "status": "modified", "additions": 1, "deletions": 0, "changes": 1}
            ]"#,
        );
        let edited: Vec<ChangedFile> = parse(
            r#"[{"sha": "3", "filename": ".github/workflows/ci.yml", "status": "modified", "additions": 2, "deletions": 1, "changes": 3}]"#,
        );
        let renamed: Vec<ChangedFile> = parse(
            r#"[{"sha": "4", "filename": "old/ci.yml", "previous_filename": ".github/workflows/ci.yml",
                 "status": "renamed", "additions": 0, "deletions": 0, "changes": 0}]"#,
        );

        assert!(!changes_workflows(&plain));
        assert!(changes_workflows(&edited));
        assert!(changes_workflows(&renamed));
    }

    #[test]
    fn labeled_at_is_the_latest_add_of_the_train_label() {
        let events: Vec<IssueEvent> = parse(
            r#"[
              {"id": 1, "event": "labeled", "label": {"name": "merge-train", "color": "ededed"},
               "created_at": "2026-12-01T09:00:00Z", "actor": {"login": "someone"}},
              {"id": 2, "event": "unlabeled", "label": {"name": "merge-train", "color": "ededed"},
               "created_at": "2026-12-01T10:00:00Z"},
              {"id": 3, "event": "labeled", "label": {"name": "merge-train", "color": "ededed"},
               "created_at": "2026-12-02T10:11:12Z"},
              {"id": 4, "event": "labeled", "label": {"name": "bug", "color": "d73a4a"},
               "created_at": "2026-12-03T00:00:00Z"},
              {"id": 5, "event": "head_ref_force_pushed", "created_at": "2026-12-03T01:00:00Z"}
            ]"#,
        );

        assert_eq!(
            last_labeled_at(&events, "merge-train").unwrap(),
            Some(1_796_206_272_000)
        );
        assert_eq!(last_labeled_at(&events, "absent").unwrap(), None);
    }

    #[test]
    fn timestamps_parse_to_unix_milliseconds() {
        assert_eq!(parse_timestamp("1970-01-01T00:00:00Z").unwrap(), 0);
        assert_eq!(
            parse_timestamp("2000-03-01T00:00:00Z").unwrap(),
            951_868_800_000
        );
        assert_eq!(
            parse_timestamp("2024-02-29T23:59:59.5Z").unwrap(),
            1_709_251_199_500
        );
        assert!(parse_timestamp("2024-02-29 23:59:59").is_err());
        assert!(parse_timestamp("2024-13-01T00:00:00Z").is_err());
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
    fn the_sticky_comment_is_found_by_its_marker() {
        let comments: Vec<IssueComment> = parse(
            r#"[
              {"id": 100, "body": "Looks good", "user": {"login": "reviewer", "type": "User"}},
              {"id": 101, "body": "> <!-- merge-train -->\nquoted", "user": {"login": "reviewer", "type": "User"}},
              {"id": 102, "body": "<!-- merge-train -->\nQueued for the merge train.",
               "user": {"login": "github-actions[bot]", "type": "Bot"}},
              {"id": 103, "body": null}
            ]"#,
        );

        assert_eq!(
            find_sticky_comment(&comments).map(|comment| comment.id),
            Some(102)
        );
        assert_eq!(find_sticky_comment(&comments[..2]), None);
    }

    #[test]
    fn sticky_comments_say_what_happened() {
        let dev = Sha::new("0123456789abcdef0123456789abcdef01234567");

        assert_eq!(
            render_sticky(&Notice::Queued),
            "<!-- merge-train -->\nQueued for the merge train."
        );
        assert_eq!(
            render_sticky(&Notice::Batched { batch: BatchId(4) }),
            "<!-- merge-train -->\nTesting in batch 4."
        );
        assert_eq!(
            render_sticky(&Notice::Requeued {
                batch: BatchId(4),
                why: RequeueReason::DevMoved
            }),
            "<!-- merge-train -->\nBack in the queue: `dev` moved under the train."
        );
        assert_eq!(
            render_sticky(&Notice::Deferred {
                batch: BatchId(4),
                behind: vec![PrNumber(12), PrNumber(13)],
            }),
            "<!-- merge-train -->\nBack in the queue: it conflicts with #12 and #13, landing \
             ahead of it. It is tried again once #12 and #13 have landed."
        );
        assert_eq!(
            render_sticky(&Notice::Merged {
                batch: BatchId(4),
                dev
            }),
            "<!-- merge-train -->\nMerged into `dev` in batch 4 (0123456)."
        );
    }

    #[test]
    fn eject_comments_explain_and_say_how_to_requeue() {
        let head = Sha::new("aaaaaaa111");
        let tip = Sha::new("ccccccc333");

        assert_eq!(
            render_eject(
                "acme/app",
                "merge-train",
                &head,
                &EjectReason::Conflict {
                    base: Sha::new("bbbbbbb222"),
                    clashes_with: Vec::new(),
                }
            ),
            "Removed from the merge train: aaaaaaa conflicts with `dev` at bbbbbbb.\n\n\
             Fix it and add the `merge-train` label again."
        );
        assert_eq!(
            render_eject(
                "acme/app",
                "merge-train",
                &head,
                &EjectReason::Conflict {
                    base: Sha::new("bbbbbbb222"),
                    clashes_with: vec![PrNumber(12)],
                }
            ),
            "Removed from the merge train: aaaaaaa conflicts with #12 (landing ahead of it).\n\n\
             Fix it and add the `merge-train` label again."
        );
        assert_eq!(
            render_eject(
                "acme/app",
                "merge-train",
                &head,
                &EjectReason::FailedCi { tip }
            ),
            "Removed from the merge train: CI failed with this PR alone on a green base \
             (https://github.com/acme/app/commit/ccccccc333).\n\n\
             Fix it and add the `merge-train` label again."
        );
    }

    #[test]
    fn the_status_issue_is_the_oldest_marked_issue_that_is_not_a_pr() {
        let issues: Vec<Issue> = parse(
            r#"[
              {"number": 3, "title": "Merge train", "state": "open",
               "body": "<!-- merge-train-status -->\n## Merge train",
               "pull_request": {"url": "https://api.github.com/repos/acme/app/pulls/3"}},
              {"number": 4, "title": "Merge train", "state": "open", "body": "someone else's"},
              {"number": 9, "title": "Merge train", "state": "open",
               "body": "<!-- merge-train-status -->\nnewer"},
              {"number": 6, "title": "Merge train", "state": "closed",
               "body": "<!-- merge-train-status -->\nolder"},
              {"number": 7, "title": "Other", "state": "open",
               "body": "<!-- merge-train-status -->"},
              {"number": 8, "title": "Merge train", "state": "open", "body": null}
            ]"#,
        );

        assert_eq!(
            find_status_issue(&issues).map(|issue| issue.number),
            Some(6)
        );
        assert!(find_status_issue(&issues[..2]).is_none());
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
    fn pull_requests_carry_the_train_label() {
        let pulls: Vec<PullRequest> = parse(
            r#"[
              {"number": 5, "draft": false, "state": "open", "created_at": "2026-12-01T00:00:00Z",
               "head": {"ref": "feature", "sha": "abc"}, "base": {"ref": "dev", "sha": "def"},
               "labels": [{"id": 1, "name": "merge-train"}]},
              {"number": 6, "draft": true, "head": {"ref": "other", "sha": "123"}, "labels": []}
            ]"#,
        );

        assert!(pulls[0].has_label("merge-train"));
        assert!(!pulls[1].has_label("merge-train"));
        assert!(pulls[1].draft);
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

    #[test]
    fn path_segments_are_percent_encoded() {
        assert_eq!(
            encode_path_segment("merge-train/batch-3"),
            "merge-train%2Fbatch-3"
        );
        assert_eq!(encode_path_segment("ready to merge"), "ready%20to%20merge");
        assert_eq!(encode_path_segment("ci.yml"), "ci.yml");
    }

    #[test]
    fn short_shas_are_seven_characters() {
        assert_eq!(short_sha(&Sha::new("0123456789")), "0123456");
        assert_eq!(short_sha(&Sha::new("abc")), "abc");
    }

    #[test]
    fn repositories_must_be_owner_and_name() {
        let settings = Settings::default();

        assert!(GitHub::new("acme/app", "token".to_owned(), &settings).is_ok());
        assert!(GitHub::new("acme", "token".to_owned(), &settings).is_err());
        assert!(GitHub::new("acme/app/extra", "token".to_owned(), &settings).is_err());
        assert!(GitHub::new("acme/app", String::new(), &settings).is_err());
    }
}
