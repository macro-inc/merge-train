use std::fmt;

use serde::{Deserialize, Serialize};

use crate::io::BatchPr;

/// Milliseconds since the Unix epoch. The core never reads a clock: time
/// arrives with every input.
pub type Millis = u64;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct PrNumber(pub u64);

impl fmt::Display for PrNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "#{}", self.0)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sha(pub String);

impl Sha {
    pub fn new(sha: impl Into<String>) -> Self {
        Self(sha.into())
    }
}

impl fmt::Display for Sha {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

/// Sequential, never reused. The shell names the batch's branch after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct BatchId(pub u64);

impl fmt::Display for BatchId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

/// PRs returned from a red batch that is being split. A group is batched on
/// its own, never with other PRs, so each split tests exactly one part.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SplitGroup(pub u64);

/// How a red batch of several PRs is split when no one knows the cause.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SplitStrategy {
    /// Two halves, each tested.
    Halves,
    /// Mergify's split: every PR but the last goes into `max(2, depth)`
    /// stacked chunks, which run in parallel. The last PR is not tested
    /// again: the red run already tested it on top of the others, so if every
    /// chunk is green it is the culprit.
    #[default]
    Chunks,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// How long the oldest queued PR waits for company before a batch is cut.
    pub batch_window_ms: Millis,
    pub max_batch_size: usize,
    /// Batches allowed in CI at once, each stacked on the one below.
    pub depth: usize,
    /// Batches built ahead of a free CI slot.
    pub prebuild: usize,
    /// A batch whose CI has not finished after this long counts as red.
    pub ci_timeout_ms: Millis,
    /// Reruns allowed when triage says a red run was a flake.
    pub max_flake_reruns: u8,
    /// Ask a helper to resolve merge conflicts before ejecting a PR.
    pub resolve_conflicts: bool,
    /// Ask a helper to triage a red run before splitting the batch.
    pub triage: bool,
    pub split: SplitStrategy,
    /// Times a PR may be held back because it conflicts only with PRs landing
    /// ahead of it before such a conflict ejects it.
    pub max_deferrals: u8,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            batch_window_ms: 90_000,
            max_batch_size: 8,
            depth: 2,
            prebuild: 1,
            ci_timeout_ms: 3 * 60 * 60 * 1000,
            max_flake_reruns: 1,
            resolve_conflicts: true,
            triage: true,
            split: SplitStrategy::default(),
            max_deferrals: 2,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedPr {
    pub pr: PrNumber,
    /// The head the PR was queued at. The train builds exactly this commit.
    pub head: Sha,
    pub queued_at: Millis,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<SplitGroup>,
    /// Back from an abandoned batch. It already waited its window, so it is
    /// batched again at once.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub requeued: bool,
    /// Set on the last PR of a red batch split into chunks. While it is set
    /// the PR is not batched; it waits for the chunks ahead of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_blame: Option<PendingBlame>,
    /// PRs this one conflicted with while they landed ahead of it. It is not
    /// batched while any of them is still in the train.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deferred_behind: Vec<PrNumber>,
    /// Times it was held back for a conflict with PRs ahead of it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub deferrals: u8,
}

fn is_zero(count: &u8) -> bool {
    *count == 0
}

/// A red run that tested a PR on top of `base` plus `below`, in that order.
/// If `base` plus `below` is then tested green, the PR alone turned a green
/// commit red, and it is ejected without a run of its own. When batches from
/// `below` land, they move into `base`, so the evidence keeps matching the target branch.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingBlame {
    /// The red tip.
    pub tip: Sha,
    pub base: Sha,
    pub below: Vec<BatchPr>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "kebab-case")]
pub enum BatchPhase {
    /// The shell is merging the PRs onto the base.
    Building,
    /// Built, waiting for a CI slot.
    Built {
        tip: Sha,
    },
    Testing {
        tip: Sha,
        started_at: Millis,
    },
    /// CI was green; waiting for every batch below it to land.
    Passed {
        tip: Sha,
    },
    /// CI was red. Waits for the batches below it, because a red run above a
    /// batch that has not passed yet may be that batch's fault.
    Failed {
        tip: Sha,
        timed_out: bool,
    },
    /// A helper is reading the red run.
    Triaging {
        tip: Sha,
    },
    /// The shell was asked to fast-forward the target branch to the tip.
    Landing {
        tip: Sha,
    },
}

impl BatchPhase {
    pub fn tip(&self) -> Option<&Sha> {
        match self {
            Self::Building => None,
            Self::Built { tip }
            | Self::Testing { tip, .. }
            | Self::Passed { tip }
            | Self::Failed { tip, .. }
            | Self::Triaging { tip }
            | Self::Landing { tip } => Some(tip),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Batch {
    pub id: BatchId,
    pub prs: Vec<QueuedPr>,
    /// The target branch, or the tip of the batch below.
    pub base: Sha,
    pub phase: BatchPhase,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub split: Option<SplitGroup>,
    /// CI reruns already spent on this batch's current tip.
    #[serde(default)]
    pub reruns: u8,
}

impl Batch {
    pub fn contains(&self, pr: PrNumber) -> bool {
        self.prs.iter().any(|entry| entry.pr == pr)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "phase", rename_all = "kebab-case")]
pub enum ReleasePhase {
    /// Full CI is running on exactly this commit of the target branch.
    Testing { sha: Sha },
    /// The shell was asked to fast-forward the release branch to the commit.
    Promoting { sha: Sha },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// Where the target branch is. Called `dev` in state saved before the
    /// branches became configurable.
    #[serde(alias = "dev")]
    pub target: Sha,
    pub queue: Vec<QueuedPr>,
    /// In-flight batches, bottom (closest to the target branch) first.
    pub stack: Vec<Batch>,
    pub next_batch: BatchId,
    pub next_split: SplitGroup,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release: Option<ReleasePhase>,
    pub config: Config,
}

impl State {
    pub fn new(target: Sha, config: Config) -> Self {
        Self {
            target,
            queue: Vec::new(),
            stack: Vec::new(),
            next_batch: BatchId(1),
            next_split: SplitGroup(1),
            paused: false,
            release: None,
            config,
        }
    }

    /// Every PR the train holds, queued or in a batch, with its head.
    pub fn tracked(&self) -> impl Iterator<Item = &QueuedPr> {
        self.stack
            .iter()
            .flat_map(|batch| batch.prs.iter())
            .chain(self.queue.iter())
    }

    /// Whether `entry` still waits for a PR it conflicted with to leave the
    /// train, by landing or otherwise.
    pub fn is_deferred(&self, entry: &QueuedPr) -> bool {
        entry
            .deferred_behind
            .iter()
            .any(|ahead| self.tracked().any(|tracked| tracked.pr == *ahead))
    }

    /// The first queued PR that is not deferred: the next one to batch.
    pub fn queue_head(&self) -> Option<usize> {
        self.queue.iter().position(|entry| !self.is_deferred(entry))
    }

    pub fn position_of_batch(&self, id: BatchId) -> Option<usize> {
        self.stack.iter().position(|batch| batch.id == id)
    }
}
