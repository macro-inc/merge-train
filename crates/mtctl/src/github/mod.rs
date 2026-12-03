//! GitHub: [`GitHub`] is the [`Forge`] (pull requests, a label that asks for
//! the train, sticky comments, a status issue) and [`actions::GitHubActions`]
//! the [`crate::ports::Ci`]. Both use the REST API as the GITHUB_TOKEN of an
//! Actions run, or any token with the same permissions.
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
    Blocker, EjectReason, Millis, Notice, PrFacts, PrNumber, RequeueReason, Sha, State,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::ports::Forge;
use crate::settings::GitHubSettings;

pub mod actions;

pub use actions::GitHubActions;

pub const DEFAULT_API_URL: &str = "https://api.github.com";
pub const DEFAULT_SERVER_URL: &str = "https://github.com";
const PAGE_SIZE: usize = 100;
/// Stops a runaway listing; long lists are truncated, as Mergify does.
const MAX_PAGES: usize = 10;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Marks the one comment per PR that the train keeps up to date.
const STICKY_MARKER: &str = "<!-- merge-train -->";
/// The tracking issue whose body is the train's status view. It carries the
/// train label and starts with its own marker.
const STATUS_TITLE: &str = "Merge train";
const STATUS_MARKER: &str = "<!-- merge-train-status -->";

/// The REST API for one repository, shared by [`GitHub`] and
/// [`GitHubActions`].
#[derive(Clone)]
pub struct Client {
    agent: ureq::Agent,
    /// `https://api.github.com`, or a GitHub Enterprise Server's API.
    api_url: String,
    /// `https://github.com`, or the Enterprise server, for links people open.
    server_url: String,
    repo: String,
    token: String,
}

impl Client {
    pub fn new(api_url: &str, server_url: &str, repo: &str, token: String) -> Result<Self> {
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
            api_url: api_url.trim_end_matches('/').to_owned(),
            server_url: server_url.trim_end_matches('/').to_owned(),
            repo: repo.to_owned(),
            token,
        })
    }

    fn repo_path(&self, rest: &str) -> String {
        format!("/repos/{}{rest}", self.repo)
    }

    fn send(&self, method: Method, path: &str, payload: Option<&Value>) -> Result<ApiResponse> {
        let url = format!("{}{path}", self.api_url);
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
}

pub struct GitHub {
    client: Client,
    settings: GitHubSettings,
    /// The target branch: PRs into it are the train's.
    target: String,
    /// Sticky comments seen or written this pass, so each notice costs at most
    /// one listing per PR.
    sticky_comments: RefCell<HashMap<PrNumber, IssueComment>>,
}

impl GitHub {
    pub fn new(client: Client, settings: GitHubSettings, target: String) -> Self {
        Self {
            client,
            settings,
            target,
            sticky_comments: RefCell::new(HashMap::new()),
        }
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
                requested_at: tracked.queued_at,
                blocked: None,
            });
        }
        let blocked = self.entry_blocker(pull_request, &head)?;
        // Label time only orders ready PRs, so it is not fetched for the rest.
        let requested_at = match blocked {
            None => self.requested_at(pr)?,
            Some(_) => 0,
        };
        Ok(PrFacts {
            pr,
            head,
            requested_at,
            blocked,
        })
    }

    /// Checked cheapest first, and the permanent blocker before the checks so
    /// the author hears that waiting will not help.
    fn entry_blocker(&self, pull_request: &PullRequest, head: &Sha) -> Result<Option<Blocker>> {
        if pull_request.draft {
            return Ok(Some(Blocker::Draft));
        }
        if self.touches_protected_paths(PrNumber(pull_request.number))? {
            return Ok(Some(Blocker::Protected));
        }
        self.checks_blocker(head)
    }

    fn checks_blocker(&self, head: &Sha) -> Result<Option<Blocker>> {
        if self.settings.required_checks.is_empty() {
            return Ok(None);
        }
        let path = self.client.repo_path(&format!(
            "/commits/{}/check-runs",
            encode_path_segment(&head.0)
        ));
        let check_runs: Vec<CheckRun> = self
            .client
            .get_list(&path, ListShape::Field("check_runs"))?;
        Ok(required_checks_blocker(
            &check_runs,
            &self.settings.required_checks,
        ))
    }

    fn touches_protected_paths(&self, pr: PrNumber) -> Result<bool> {
        if self.settings.protected_paths.is_empty() {
            return Ok(false);
        }
        let files: Vec<ChangedFile> = self.client.get_list(
            &self.client.repo_path(&format!("/pulls/{}/files", pr.0)),
            ListShape::Array,
        )?;
        Ok(touches_any(&files, &self.settings.protected_paths))
    }

    fn requested_at(&self, pr: PrNumber) -> Result<Millis> {
        let events: Vec<IssueEvent> = self.client.get_list(
            &self.client.repo_path(&format!("/issues/{}/events", pr.0)),
            ListShape::Array,
        )?;
        match last_labeled_at(&events, &self.settings.label)? {
            Some(requested_at) => Ok(requested_at),
            // The labeled event fell past the page cap; queue it last.
            None => Ok(Millis::MAX),
        }
    }

    fn sticky_comment(&self, pr: PrNumber) -> Result<Option<IssueComment>> {
        if let Some(comment) = self.sticky_comments.borrow().get(&pr) {
            return Ok(Some(comment.clone()));
        }
        let comments: Vec<IssueComment> = self.client.get_list(
            &self.client.repo_path(&format!("/issues/{}/comments", pr.0)),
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

    /// Creates or edits the PR's one train comment; no call if it already says
    /// `body`.
    fn write_sticky(&self, pr: PrNumber, body: String) -> Result<()> {
        let comment = match self.sticky_comment(pr)? {
            Some(existing) if existing.body.as_deref() == Some(body.as_str()) => return Ok(()),
            Some(existing) => {
                let path = self
                    .client
                    .repo_path(&format!("/issues/comments/{}", existing.id));
                self.client
                    .call(
                        Method::Patch,
                        &path,
                        Some(&serde_json::json!({ "body": body })),
                        &[],
                    )?
                    .json::<IssueComment>()?
            }
            None => {
                let path = self.client.repo_path(&format!("/issues/{}/comments", pr.0));
                self.client
                    .call(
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
        let path = self.client.repo_path(&format!(
            "/issues/{}/labels/{}",
            pr.0,
            encode_path_segment(&self.settings.label)
        ));
        // 404: the label is already gone.
        self.client.call(Method::Delete, &path, None, &[404])?;
        Ok(())
    }
}

impl Forge for GitHub {
    fn queued_prs(&self, state: &State) -> Result<Vec<PrFacts>> {
        let path = self.client.repo_path(&format!(
            "/pulls?state=open&base={}",
            encode_path_segment(&self.target)
        ));
        let pull_requests: Vec<PullRequest> = self.client.get_list(&path, ListShape::Array)?;
        pull_requests
            .iter()
            .filter(|pull_request| pull_request.has_label(&self.settings.label))
            .map(|pull_request| {
                self.pull_request_facts(state, pull_request)
                    .with_context(|| format!("facts for PR #{}", pull_request.number))
            })
            .collect()
    }

    fn title(&self, pr: PrNumber) -> Result<String> {
        let response = self.client.call(
            Method::Get,
            &self.client.repo_path(&format!("/pulls/{}", pr.0)),
            None,
            &[],
        )?;
        let pull_request: PullRequestTitle = response.json()?;
        Ok(pull_request.title)
    }

    fn notify(&self, pr: PrNumber, notice: &Notice) -> Result<()> {
        self.write_sticky(pr, render_sticky(notice, &self.target))
    }

    fn explain_blocked(&self, pr: PrNumber, head: &Sha, blocker: Blocker) -> Result<()> {
        if blocker == Blocker::Protected {
            // Otherwise every pass pays to find out again.
            self.remove_label(pr)?;
        }
        self.write_sticky(pr, render_blocked(&self.settings, head, blocker))
    }

    fn eject(&self, pr: PrNumber, head: &Sha, reason: &EjectReason) -> Result<()> {
        self.remove_label(pr)?;
        let commits = format!("{}/{}/commit", self.client.server_url, self.client.repo);
        let body = render_eject(&commits, &self.settings.label, &self.target, head, reason);
        // A new comment notifies the author; the sticky one stops showing
        // where the PR was in the train.
        let comments_path = self.client.repo_path(&format!("/issues/{}/comments", pr.0));
        self.client.call(
            Method::Post,
            &comments_path,
            Some(&serde_json::json!({ "body": body })),
            &[],
        )?;
        self.write_sticky(pr, format!("{STICKY_MARKER}\n{body}"))
    }

    fn publish_status(&self, view: &str) -> Result<()> {
        let body = format!("{STATUS_MARKER}\n{view}");
        // Closed issues count too, so closing it does not spawn a new one.
        let path = self.client.repo_path(&format!(
            "/issues?state=all&sort=created&direction=asc&labels={}",
            encode_path_segment(&self.settings.label)
        ));
        let issues: Vec<Issue> = self.client.get_list(&path, ListShape::Array)?;
        match find_status_issue(&issues) {
            Some(issue) if issue.body.as_deref() == Some(body.as_str()) => {}
            Some(issue) => {
                self.client.call(
                    Method::Patch,
                    &self.client.repo_path(&format!("/issues/{}", issue.number)),
                    Some(&serde_json::json!({ "body": body })),
                    &[],
                )?;
            }
            None => {
                self.client.call(
                    Method::Post,
                    &self.client.repo_path("/issues"),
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

#[derive(Deserialize)]
struct PullRequestTitle {
    title: String,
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

/// Whether a file, or where it was renamed from, is under one of `prefixes`.
fn touches_any(files: &[ChangedFile], prefixes: &[String]) -> bool {
    let protected = |path: &str| {
        prefixes
            .iter()
            .any(|prefix| path.starts_with(prefix.as_str()))
    };
    files.iter().any(|file| {
        protected(&file.filename) || file.previous_filename.as_deref().is_some_and(protected)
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

fn render_sticky(notice: &Notice, target: &str) -> String {
    let sentence = match notice {
        Notice::Queued => "Queued for the merge train.".to_owned(),
        Notice::Batched { batch } => format!("Testing in batch {batch}."),
        Notice::Requeued { why, .. } => {
            format!("Back in the queue: {}.", requeue_words(*why, target))
        }
        Notice::Merged {
            batch,
            target: commit,
        } => {
            format!(
                "Merged into `{target}` in batch {batch} ({}).",
                short_sha(commit)
            )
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

fn render_blocked(settings: &GitHubSettings, head: &Sha, blocker: Blocker) -> String {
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
        Blocker::Protected => format!(
            "This PR can never ride the merge train: it changes {}, which the train's token \
             cannot push. Removed the `{}` label; merge it by hand.",
            settings
                .protected_paths
                .iter()
                .map(|path| format!("`{path}`"))
                .collect::<Vec<_>>()
                .join(" or "),
            settings.label
        ),
    };
    format!("{STICKY_MARKER}\n{sentence}")
}

fn requeue_words(why: RequeueReason, target: &str) -> String {
    match why {
        RequeueReason::BelowFailed => "a batch ahead of it failed CI".to_owned(),
        RequeueReason::Splitting => {
            "its batch failed CI and is being split to find the cause".to_owned()
        }
        RequeueReason::BatchChanged => {
            "another PR in its batch changed, left the train, or conflicted".to_owned()
        }
        RequeueReason::TargetMoved => format!("`{target}` moved under the train"),
    }
}

/// `commits` is the web URL that a commit SHA appended to opens.
fn render_eject(
    commits: &str,
    label: &str,
    target: &str,
    head: &Sha,
    reason: &EjectReason,
) -> String {
    let why = match reason {
        EjectReason::Conflict { base, clashes_with } if clashes_with.is_empty() => format!(
            "Removed from the merge train: {} conflicts with `{target}` at {}.",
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
             ({commits}/{tip})."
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
    use merge_train_core::BatchId;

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
        let settings = GitHubSettings {
            required_checks: vec!["check".to_owned(), "lint".to_owned()],
            ..GitHubSettings::default()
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
            render_blocked(&settings, &head, Blocker::Protected),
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

        let protected = GitHubSettings::default().protected_paths;
        assert!(!touches_any(&plain, &protected));
        assert!(touches_any(&edited, &protected));
        assert!(touches_any(&renamed, &protected));
        assert!(!touches_any(&edited, &[]));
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
            render_sticky(&Notice::Queued, "dev"),
            "<!-- merge-train -->\nQueued for the merge train."
        );
        assert_eq!(
            render_sticky(&Notice::Batched { batch: BatchId(4) }, "dev"),
            "<!-- merge-train -->\nTesting in batch 4."
        );
        assert_eq!(
            render_sticky(
                &Notice::Requeued {
                    batch: BatchId(4),
                    why: RequeueReason::TargetMoved
                },
                "dev"
            ),
            "<!-- merge-train -->\nBack in the queue: `dev` moved under the train."
        );
        assert_eq!(
            render_sticky(
                &Notice::Deferred {
                    batch: BatchId(4),
                    behind: vec![PrNumber(12), PrNumber(13)],
                },
                "dev"
            ),
            "<!-- merge-train -->\nBack in the queue: it conflicts with #12 and #13, landing \
             ahead of it. It is tried again once #12 and #13 have landed."
        );
        assert_eq!(
            render_sticky(
                &Notice::Merged {
                    batch: BatchId(4),
                    target: dev
                },
                "dev"
            ),
            "<!-- merge-train -->\nMerged into `dev` in batch 4 (0123456)."
        );
    }

    #[test]
    fn eject_comments_explain_and_say_how_to_requeue() {
        let head = Sha::new("aaaaaaa111");
        let tip = Sha::new("ccccccc333");

        assert_eq!(
            render_eject(
                "https://github.com/acme/app/commit",
                "merge-train",
                "dev",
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
                "https://github.com/acme/app/commit",
                "merge-train",
                "dev",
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
                "https://github.com/acme/app/commit",
                "merge-train",
                "dev",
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
        let client = |repo: &str, token: &str| {
            Client::new(DEFAULT_API_URL, DEFAULT_SERVER_URL, repo, token.to_owned())
        };

        assert!(client("acme/app", "token").is_ok());
        assert!(client("acme", "token").is_err());
        assert!(client("acme/app/extra", "token").is_err());
        assert!(client("acme/app", "").is_err());
    }
}
