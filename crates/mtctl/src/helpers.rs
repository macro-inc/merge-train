//! The AI helpers behind [`ConflictResolver`] and [`Triage`], backed by the
//! Codex CLI (`codex exec`). Neither is trusted: git.rs validates every
//! resolution, and the engine still tests a named culprit alone, so a wrong
//! answer costs at most a CI run.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use merge_train_core::{BatchId, BatchPr, PrNumber, Sha, TriageVerdict};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::ports::{Ci, CiRun, Conflict, ConflictResolver, Forge, Triage};
use crate::settings::HelperSettings;

/// Codex reads either; `CODEX_API_KEY` is its own name for the same thing.
pub const API_KEY_VARIABLES: [&str; 2] = ["OPENAI_API_KEY", "CODEX_API_KEY"];
const PROGRAM: &str = "codex";
const POLL_INTERVAL: Duration = Duration::from_millis(500);
/// How much of the failed CI log triage reads.
const MAX_LOG_BYTES: usize = 60_000;
/// How much of codex's own output an error quotes.
const MAX_DIAGNOSTIC_BYTES: usize = 2_000;

/// `codex exec`, ready to run.
#[derive(Clone, Debug)]
pub struct Codex {
    program: PathBuf,
    model: String,
    timeout: Duration,
}

/// Why the helpers are off, when they are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unavailable {
    NoApiKey,
    NotOnPath,
}

impl std::fmt::Display for Unavailable {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoApiKey => write!(
                formatter,
                "AI helpers off: neither {} is set",
                API_KEY_VARIABLES.join(" nor ")
            ),
            Self::NotOnPath => write!(formatter, "AI helpers off: `{PROGRAM}` is not on PATH"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Sandbox {
    ReadOnly,
    WorkspaceWrite,
}

impl Sandbox {
    fn flag(self) -> &'static str {
        match self {
            Self::ReadOnly => "read-only",
            Self::WorkspaceWrite => "workspace-write",
        }
    }
}

enum CodexOutcome {
    Answered(String),
    TimedOut,
}

impl Codex {
    /// Codex, if an API key is set and the program is on PATH.
    pub fn from_environment(settings: &HelperSettings) -> Result<Self, Unavailable> {
        let has_key = API_KEY_VARIABLES
            .iter()
            .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()));
        if !has_key {
            return Err(Unavailable::NoApiKey);
        }
        let program = std::env::var_os("PATH")
            .and_then(|path| find_on_path(&path, PROGRAM))
            .ok_or(Unavailable::NotOnPath)?;
        Ok(Self {
            program,
            model: settings.model.clone(),
            timeout: Duration::from_secs(settings.timeout_seconds),
        })
    }

    /// Runs one non-interactive codex session in `workdir` and returns its
    /// final message, which `schema` constrains. Kills it at the timeout.
    fn run(
        &self,
        workdir: &Path,
        sandbox: Sandbox,
        extra_args: &[String],
        schema: &Value,
        prompt: &str,
    ) -> Result<CodexOutcome> {
        // Outside `workdir`, so the conflict resolver's work tree only ever
        // holds what codex wrote on purpose.
        let scratch = tempfile::tempdir().context("create a scratch directory for codex")?;
        let schema_path = scratch.path().join("schema.json");
        let answer_path = scratch.path().join("answer.json");
        let log_path = scratch.path().join("codex.log");
        std::fs::write(&schema_path, serde_json::to_vec_pretty(schema)?)?;
        let log = std::fs::File::create(&log_path)?;

        let mut command = Command::new(&self.program);
        command
            .arg("exec")
            .args(["--model", &self.model])
            .args(["--sandbox", sandbox.flag()])
            .args(["--config", "approval_policy=\"never\""])
            .arg("--cd")
            .arg(workdir)
            .args([
                "--skip-git-repo-check",
                "--ephemeral",
                "--ignore-user-config",
            ])
            .args(["--color", "never"])
            .arg("--output-schema")
            .arg(&schema_path)
            .arg("--output-last-message")
            .arg(&answer_path)
            .args(extra_args)
            .arg("-")
            .current_dir(workdir)
            .stdin(Stdio::piped())
            .stdout(log.try_clone()?)
            .stderr(log);
        let mut child = command
            .spawn()
            .with_context(|| format!("run {}", self.program.display()))?;

        // Written from a thread so a codex that stops reading cannot block
        // the timeout below.
        let mut stdin = child.stdin.take().context("codex has no stdin")?;
        let prompt = prompt.to_owned();
        let writer = std::thread::spawn(move || stdin.write_all(prompt.as_bytes()));

        let deadline = Instant::now() + self.timeout;
        let status = loop {
            if let Some(status) = child.try_wait()? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                let _ = writer.join();
                return Ok(CodexOutcome::TimedOut);
            }
            std::thread::sleep(POLL_INTERVAL);
        };
        let _ = writer.join();

        if !status.success() {
            let output = std::fs::read_to_string(&log_path).unwrap_or_default();
            bail!(
                "codex exited with {status}: {}",
                text_tail(&output, MAX_DIAGNOSTIC_BYTES)
            );
        }
        let answer = std::fs::read_to_string(&answer_path)
            .context("codex finished without writing an answer")?;
        Ok(CodexOutcome::Answered(answer))
    }
}

fn find_on_path(path: &std::ffi::OsStr, program: &str) -> Option<PathBuf> {
    std::env::split_paths(path)
        .map(|directory| directory.join(program))
        .find(|candidate| candidate.is_file())
}

/// Resolves merge conflicts the D6 way: lockfiles, generated files, docs and
/// clearly separate edits; anything that needs a judgement about logic goes
/// back to the author.
pub struct CodexResolver {
    codex: Codex,
}

impl CodexResolver {
    pub fn new(codex: Codex) -> Self {
        Self { codex }
    }
}

impl ConflictResolver for CodexResolver {
    fn resolve(&self, conflict: &Conflict<'_>) -> Result<bool> {
        let prompt = resolver_prompt(conflict.pr, conflict.files);
        let outcome = self.codex.run(
            conflict.workdir,
            Sandbox::WorkspaceWrite,
            &resolver_args(),
            &resolver_schema(),
            &prompt,
        )?;
        let answer = match outcome {
            CodexOutcome::Answered(answer) => answer,
            CodexOutcome::TimedOut => {
                eprintln!(
                    "warning: conflict resolver on {} timed out after {}s",
                    conflict.pr,
                    self.codex.timeout.as_secs()
                );
                return Ok(false);
            }
        };
        let answer = parse_resolver_answer(&answer)?;
        eprintln!(
            "conflict resolver on {}: {} ({})",
            conflict.pr,
            if answer.resolved {
                "resolved"
            } else {
                "gave up"
            },
            answer.summary
        );
        Ok(answer.resolved)
    }
}

/// Network for fetching crates when regenerating `Cargo.lock`, and write
/// access to Cargo's cache for the same reason.
fn resolver_args() -> Vec<String> {
    let mut args = vec![
        "--config".to_owned(),
        "sandbox_workspace_write.network_access=true".to_owned(),
    ];
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".cargo")));
    if let Some(cargo_home) = cargo_home.filter(|directory| directory.is_dir()) {
        args.push("--add-dir".to_owned());
        args.push(cargo_home.to_string_lossy().into_owned());
    }
    args
}

fn resolver_prompt(pr: PrNumber, files: &[String]) -> String {
    let file_list: String = files.iter().map(|file| format!("- {file}\n")).collect();
    format!(
        "You are the conflict resolver of a merge train. This git work tree is in the middle \
of merging pull request {pr} onto the commits ahead of it, and the merge stopped on conflicts \
in these files:\n\n{file_list}\n\
Resolve the conflict so that the result keeps the intent of both sides, or give up.\n\n\
Rules:\n\
- Edit only the files listed above. Do not create, delete or touch any other file.\n\
- Do not run `git add`, `git commit`, `git merge`, `git checkout` or anything else that \
changes git state; the train validates and commits your result.\n\
- Remove every conflict marker (<<<<<<<, =======, >>>>>>>) from the listed files.\n\
- Lockfiles and generated files: regenerate rather than merge them by hand. For `Cargo.lock` \
you may run `cargo generate-lockfile` or `cargo update --workspace`; run no other \
regeneration commands and change no other file doing so. For any other lockfile or generated \
file you cannot regenerate within these rules, give up.\n\
- Documentation and AGENTS.md: keep both sides' additions.\n\
- Code: resolve only when the two sides are clearly separate edits (different functions, \
independent additions to a list) that compose without any judgement about behaviour.\n\
- Give up on logic conflicts: both sides changing the same behaviour, database migration \
clashes, or anything where you are unsure what the author meant. Giving up is cheap; a wrong \
merge is not.\n\
- If you give up, leave the files as they are.\n\n\
Answer with JSON: `resolved` is true only if every listed file is fully resolved under these \
rules; `summary` says in one or two sentences what you did or why you gave up.\n"
    )
}

fn resolver_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "resolved": {"type": "boolean"},
            "summary": {"type": "string"}
        },
        "required": ["resolved", "summary"],
        "additionalProperties": false
    })
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResolverAnswer {
    resolved: bool,
    summary: String,
}

fn parse_resolver_answer(answer: &str) -> Result<ResolverAnswer> {
    serde_json::from_str(answer.trim())
        .with_context(|| format!("conflict resolver answered something else: {answer}"))
}

/// Reads the failed CI log of a batch and names a flake, a culprit, or
/// neither.
pub struct CodexTriage<'a> {
    codex: Codex,
    forge: &'a dyn Forge,
    ci: &'a dyn Ci,
    /// The repository checkout, so codex can look at the PRs' commits.
    workdir: PathBuf,
}

impl<'a> CodexTriage<'a> {
    pub fn new(codex: Codex, forge: &'a dyn Forge, ci: &'a dyn Ci, workdir: PathBuf) -> Self {
        Self {
            codex,
            forge,
            ci,
            workdir,
        }
    }
}

impl Triage for CodexTriage<'_> {
    fn triage(&self, batch: BatchId, tip: &Sha, prs: &[BatchPr]) -> Result<TriageVerdict> {
        let run = CiRun::Batch {
            batch,
            tip: tip.clone(),
        };
        let log = self.ci.failure_log(&run, MAX_LOG_BYTES)?;
        let mut entries = Vec::with_capacity(prs.len());
        for batch_pr in prs {
            let title = self.forge.title(batch_pr.pr)?;
            entries.push(TriagePr {
                pr: batch_pr.pr,
                head: batch_pr.head.clone(),
                title,
            });
        }
        let prompt = triage_prompt(batch, tip, &entries, &log);
        let outcome = self.codex.run(
            &self.workdir,
            Sandbox::ReadOnly,
            &[],
            &triage_schema(),
            &prompt,
        )?;
        match outcome {
            CodexOutcome::Answered(answer) => {
                let (verdict, evidence) = verdict_from_answer(&answer, prs)?;
                eprintln!("triage of batch {batch}: {verdict:?} ({evidence})");
                Ok(verdict)
            }
            CodexOutcome::TimedOut => {
                bail!("triage timed out after {}s", self.codex.timeout.as_secs())
            }
        }
    }
}

struct TriagePr {
    pr: PrNumber,
    head: Sha,
    title: String,
}

fn triage_prompt(batch: BatchId, tip: &Sha, prs: &[TriagePr], log: &str) -> String {
    let pr_list: String = prs
        .iter()
        .map(|entry| format!("- {} at {}: {}\n", entry.pr, entry.head, entry.title))
        .collect();
    format!(
        "You are the triage helper of a merge train. Batch {batch} merged these pull requests \
onto the base branch, in order, and CI failed on the merged commit {tip}:\n\n{pr_list}\n\
The tail of each failed CI job's log is below. You may read this repository with git (for \
example `git show --stat <head>` or `git diff {tip}^1 {tip}`) if the commits are present; \
change nothing.\n\n\
Decide one of:\n\
- `flake`: the failure has nothing to do with the code: a network error, a runner or \
infrastructure problem, a timeout in setup, a test known to be nondeterministic.\n\
- `culprit`: the log points at one pull request above, for example a failing test or a \
compile error in code that only that pull request changed. Set `pr` to its number.\n\
- `unknown`: anything else, including a failure two pull requests cause together. Prefer \
`unknown` to a guess.\n\n\
Set `pr` to null unless the verdict is `culprit`. `evidence` quotes or summarises the log \
lines that decided it, in at most three sentences.\n\n\
<ci-log>\n{log}\n</ci-log>\n"
    )
}

fn triage_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "verdict": {"type": "string", "enum": ["flake", "culprit", "unknown"]},
            "pr": {"type": ["integer", "null"]},
            "evidence": {"type": "string"}
        },
        "required": ["verdict", "pr", "evidence"],
        "additionalProperties": false
    })
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum VerdictKind {
    Flake,
    Culprit,
    Unknown,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TriageAnswer {
    verdict: VerdictKind,
    pr: Option<u64>,
    evidence: String,
}

/// A culprit must be a PR in the batch; any other named culprit, or a
/// culprit without a PR, is no answer at all. Returns the evidence too.
fn verdict_from_answer(answer: &str, prs: &[BatchPr]) -> Result<(TriageVerdict, String)> {
    let answer: TriageAnswer = serde_json::from_str(answer.trim())
        .with_context(|| format!("triage answered something else: {answer}"))?;
    let verdict = match answer.verdict {
        VerdictKind::Flake => TriageVerdict::Flake,
        VerdictKind::Unknown => TriageVerdict::Unknown,
        VerdictKind::Culprit => match answer.pr.map(PrNumber) {
            Some(pr) if prs.iter().any(|batch_pr| batch_pr.pr == pr) => {
                TriageVerdict::Culprit { pr }
            }
            _ => TriageVerdict::Unknown,
        },
    };
    Ok((verdict, answer.evidence))
}

/// The end of `text`, at most `max_bytes` long, cut on a character boundary.
fn text_tail(text: &str, max_bytes: usize) -> &str {
    let mut start = text.len().saturating_sub(max_bytes);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn batch_prs() -> Vec<BatchPr> {
        vec![
            BatchPr {
                pr: PrNumber(12),
                head: Sha::new("aaa"),
            },
            BatchPr {
                pr: PrNumber(15),
                head: Sha::new("bbb"),
            },
        ]
    }

    #[test]
    fn the_resolver_prompt_names_the_pr_the_files_and_the_rules() {
        let prompt = resolver_prompt(
            PrNumber(12),
            &["Cargo.lock".to_owned(), "src/lib.rs".to_owned()],
        );

        assert!(prompt.contains("pull request #12"));
        assert!(prompt.contains("- Cargo.lock\n- src/lib.rs\n"));
        assert!(prompt.contains("Edit only the files listed above"));
        assert!(prompt.contains("cargo generate-lockfile"));
        assert!(prompt.contains("Give up on logic conflicts"));
    }

    #[test]
    fn resolver_answers_parse_strictly() {
        assert_eq!(
            parse_resolver_answer(r#" {"resolved": true, "summary": "regenerated Cargo.lock"} "#)
                .unwrap(),
            ResolverAnswer {
                resolved: true,
                summary: "regenerated Cargo.lock".to_owned()
            }
        );
        assert!(
            !parse_resolver_answer(r#"{"resolved": false, "summary": "logic conflict"}"#)
                .unwrap()
                .resolved
        );
        assert!(parse_resolver_answer("I resolved it").is_err());
        assert!(parse_resolver_answer(r#"{"resolved": "yes", "summary": ""}"#).is_err());
        assert!(parse_resolver_answer(r#"{"resolved": true, "summary": "", "extra": 1}"#).is_err());
    }

    #[test]
    fn the_triage_prompt_lists_the_batch_and_carries_the_log() {
        let prs = [
            TriagePr {
                pr: PrNumber(12),
                head: Sha::new("aaa"),
                title: "feat(engine): split red batches".to_owned(),
            },
            TriagePr {
                pr: PrNumber(15),
                head: Sha::new("bbb"),
                title: "docs: say where state lives".to_owned(),
            },
        ];
        let prompt = triage_prompt(BatchId(3), &Sha::new("tip"), &prs, "test splits ... FAILED");

        assert!(prompt.contains("Batch 3"));
        assert!(prompt.contains("merged commit tip"));
        assert!(prompt.contains("- #12 at aaa: feat(engine): split red batches\n"));
        assert!(prompt.contains("- #15 at bbb: docs: say where state lives\n"));
        assert!(prompt.contains("<ci-log>\ntest splits ... FAILED\n</ci-log>"));
    }

    #[test]
    fn triage_answers_map_to_verdicts() {
        let prs = batch_prs();
        let verdict = |answer: &str| verdict_from_answer(answer, &prs).unwrap().0;

        assert_eq!(
            verdict(r#"{"verdict": "flake", "pr": null, "evidence": "connection reset"}"#),
            TriageVerdict::Flake
        );
        assert_eq!(
            verdict(r#"{"verdict": "culprit", "pr": 15, "evidence": "test added in #15"}"#),
            TriageVerdict::Culprit { pr: PrNumber(15) }
        );
        assert_eq!(
            verdict(r#"{"verdict": "unknown", "pr": null, "evidence": "unclear"}"#),
            TriageVerdict::Unknown
        );
        // A flake keeps no PR even if one is named.
        assert_eq!(
            verdict(r#"{"verdict": "flake", "pr": 12, "evidence": "timeout"}"#),
            TriageVerdict::Flake
        );
    }

    #[test]
    fn a_culprit_outside_the_batch_is_no_answer() {
        let prs = batch_prs();
        let verdict = |answer: &str| verdict_from_answer(answer, &prs).unwrap().0;

        assert_eq!(
            verdict(r#"{"verdict": "culprit", "pr": 99, "evidence": "?"}"#),
            TriageVerdict::Unknown
        );
        assert_eq!(
            verdict(r#"{"verdict": "culprit", "pr": null, "evidence": "?"}"#),
            TriageVerdict::Unknown
        );
    }

    #[test]
    fn malformed_triage_answers_are_errors() {
        let prs = batch_prs();

        assert!(verdict_from_answer("flake", &prs).is_err());
        assert!(
            verdict_from_answer(r#"{"verdict": "maybe", "pr": null, "evidence": ""}"#, &prs)
                .is_err()
        );
        assert!(verdict_from_answer(r#"{"verdict": "flake"}"#, &prs).is_err());
    }

    #[test]
    fn schemas_are_strict() {
        for schema in [resolver_schema(), triage_schema()] {
            assert_eq!(schema["additionalProperties"], json!(false));
            let properties: Vec<&String> =
                schema["properties"].as_object().unwrap().keys().collect();
            let required: Vec<&str> = schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|name| name.as_str().unwrap())
                .collect();
            assert_eq!(properties.len(), required.len());
            for property in properties {
                assert!(required.contains(&property.as_str()));
            }
        }
    }

    #[test]
    fn codex_is_found_on_path() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("codex"), "").unwrap();
        let path = std::env::join_paths([Path::new("/nonexistent"), directory.path()]).unwrap();

        assert_eq!(
            find_on_path(&path, "codex"),
            Some(directory.path().join("codex"))
        );
        assert_eq!(find_on_path(&path, "missing"), None);
    }

    #[test]
    fn text_tails_cut_on_character_boundaries() {
        assert_eq!(text_tail("abcdef", 3), "def");
        assert_eq!(text_tail("abc", 10), "abc");
        assert_eq!(text_tail("aé", 1), "");
    }

    /// A stand-in for `codex` that runs `body` as a shell script with
    /// `$answer` set to the `--output-last-message` path and the prompt saved
    /// next to it, so the wrapper is tested end to end without a model.
    fn fake_codex(body: &str, timeout: Duration) -> (tempfile::TempDir, Codex) {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let program = directory.path().join("codex");
        let prompt = directory.path().join("prompt.txt");
        let script = format!(
            "#!/bin/sh\n\
             answer=\n\
             while [ $# -gt 0 ]; do\n\
               if [ \"$1\" = --output-last-message ]; then answer=$2; fi\n\
               shift\n\
             done\n\
             cat > '{}'\n\
             {body}\n",
            prompt.display()
        );
        std::fs::write(&program, script).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let codex = Codex {
            program,
            model: "test-model".to_owned(),
            timeout,
        };
        (directory, codex)
    }

    #[test]
    fn codex_answers_through_the_last_message_file() {
        let (directory, codex) = fake_codex(
            r#"printf '{"resolved": true, "summary": "took both"}' > "$answer""#,
            Duration::from_secs(30),
        );
        let resolver = CodexResolver::new(codex);
        let conflict = Conflict {
            workdir: directory.path(),
            pr: PrNumber(7),
            files: &["Cargo.lock".to_owned()],
        };

        assert!(resolver.resolve(&conflict).unwrap());
        let prompt = std::fs::read_to_string(directory.path().join("prompt.txt")).unwrap();
        assert!(prompt.contains("pull request #7"));
        assert!(prompt.contains("- Cargo.lock"));
    }

    #[test]
    fn a_resolver_that_gives_up_is_no_resolution() {
        let (directory, codex) = fake_codex(
            r#"printf '{"resolved": false, "summary": "logic clash"}' > "$answer""#,
            Duration::from_secs(30),
        );
        let conflict = Conflict {
            workdir: directory.path(),
            pr: PrNumber(7),
            files: &[],
        };

        assert!(!CodexResolver::new(codex).resolve(&conflict).unwrap());
    }

    #[test]
    fn codex_is_killed_at_the_timeout() {
        let (directory, codex) = fake_codex("sleep 30", Duration::from_millis(200));
        let started = Instant::now();

        let outcome = codex
            .run(
                directory.path(),
                Sandbox::ReadOnly,
                &[],
                &triage_schema(),
                "prompt",
            )
            .unwrap();

        assert!(matches!(outcome, CodexOutcome::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn a_failing_codex_is_an_error_that_quotes_its_output() {
        let (directory, codex) = fake_codex(
            "echo 'model not found' >&2; exit 3",
            Duration::from_secs(30),
        );

        let error = codex
            .run(
                directory.path(),
                Sandbox::ReadOnly,
                &[],
                &triage_schema(),
                "prompt",
            )
            .err()
            .unwrap();

        assert!(
            format!("{error:#}").contains("model not found"),
            "{error:#}"
        );
    }

    #[test]
    fn a_codex_that_writes_no_answer_is_an_error() {
        let (directory, codex) = fake_codex("true", Duration::from_secs(30));

        let result = codex.run(
            directory.path(),
            Sandbox::ReadOnly,
            &[],
            &triage_schema(),
            "prompt",
        );

        assert!(result.is_err());
    }
}
