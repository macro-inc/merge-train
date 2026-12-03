//! The shell's boundary with the outside world. The runtime only talks to
//! these traits. [`Vcs`] and [`StateStore`] need nothing but a git remote;
//! [`Forge`] and [`Ci`] are the only host-specific parts (`github`
//! implements both for GitHub). The runtime tests implement them in memory.

use anyhow::Result;
use merge_train_core::{
    BatchId, BatchPr, Blocker, CiOutcome, ConflictCause, EjectReason, Notice, PrFacts, PrNumber,
    Sha, State, TriageVerdict,
};
use serde::{Deserialize, Serialize};

/// The branch a batch is built on.
pub fn batch_branch(batch: BatchId) -> String {
    format!("merge-train/batch-{batch}")
}

/// Where PRs live and their authors read about them: GitHub, GitLab, Gitea,
/// Gerrit... Says nothing about CI, which is [`Ci`].
pub trait Forge {
    /// Every open PR into the target branch that asked for the train, with
    /// why it does not pass the entry bar at its head, if it does not. A PR
    /// the train already holds at its current head may skip the entry
    /// checks: [`merge_train_core::observe`] ignores them.
    fn queued_prs(&self, state: &State) -> Result<Vec<PrFacts>>;
    /// A PR's title, to tell triage what each PR is.
    fn title(&self, pr: PrNumber) -> Result<String>;
    /// Tell a PR's author what happened. Implementations keep one comment per
    /// PR up to date rather than adding a comment per notice.
    fn notify(&self, pr: PrNumber, notice: &Notice) -> Result<()>;
    /// Tell the author of a PR that asked for the train why it cannot queue
    /// at `head`, in the same comment [`Forge::notify`] keeps. A PR that can
    /// never queue ([`Blocker::Protected`]) is also taken out of the train.
    fn explain_blocked(&self, pr: PrNumber, head: &Sha, blocker: Blocker) -> Result<()>;
    /// Take the PR out of the train (on GitHub, remove the label) and explain
    /// why, also in the comment [`Forge::notify`] keeps.
    fn eject(&self, pr: PrNumber, head: &Sha, reason: &EjectReason) -> Result<()>;
    /// Show `view` (Markdown from [`crate::status::render`]) where people look
    /// for the train's state. Implementations keep one place up to date and
    /// write only when the text changed.
    fn publish_status(&self, view: &str) -> Result<()>;
}

/// A CI run the train asks for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CiRun {
    /// The batch's tests on exactly `tip`, the head of `batch_branch(batch)`.
    Batch { batch: BatchId, tip: Sha },
    /// The full release run on `sha`, a commit of the target branch.
    Release { sha: Sha },
}

/// What tests batches and releases: GitHub Actions, GitLab CI, Buildkite...
/// Independent of the forge, so any pair works.
pub trait Ci {
    fn start(&self, run: &CiRun) -> Result<()>;
    /// How `run` finished, or `None` while it has not.
    fn outcome(&self, run: &CiRun) -> Result<Option<CiOutcome>>;
    /// Cancel CI still running for the batch, if any. Idempotent.
    fn cancel_batch(&self, batch: BatchId) -> Result<()>;
    /// The end of the failed jobs' logs of a red run, at most `max_bytes`,
    /// for triage.
    fn failure_log(&self, run: &CiRun, max_bytes: usize) -> Result<String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BuildOutcome {
    Built {
        tip: Sha,
    },
    /// `pr` does not merge onto what is before it in the batch.
    Conflict {
        pr: PrNumber,
        cause: ConflictCause,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MoveOutcome {
    Moved,
    /// The branch was not at the expected commit; it is at `current`.
    Rejected {
        current: Sha,
    },
}

/// Git operations on the repository.
pub trait Vcs {
    /// Create `batch_branch(batch)` at `base` and merge each PR head into it
    /// in order with `--no-ff`, so every PR head ends up in the target
    /// branch as is. Forges mark a PR merged when its head reaches its base
    /// branch, so the PR shows merged without the forge merging it. On a
    /// conflict, `resolver` (if any) may resolve it; otherwise report the
    /// conflicting PR and what it conflicts with, found by merging it alone
    /// onto `base` and onto `target`. Pushes the branch (forced: a rebuilt
    /// batch replaces an old one). Must not change any other ref.
    fn build_batch(
        &self,
        batch: BatchId,
        base: &Sha,
        target: &Sha,
        prs: &[BatchPr],
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<BuildOutcome>;
    /// Compare-and-swap `branch` from `from` to `to`, fast-forward only.
    fn move_branch(&self, branch: &str, from: &Sha, to: &Sha) -> Result<MoveOutcome>;
    fn delete_batch_branch(&self, batch: BatchId) -> Result<()>;
    /// The commit `branch` points at on the remote.
    fn branch_head(&self, branch: &str) -> Result<Option<Sha>>;
}

/// A conflicted merge handed to a helper, in a work tree that is mid-merge.
pub struct Conflict<'a> {
    pub workdir: &'a std::path::Path,
    pub pr: PrNumber,
    pub files: &'a [String],
}

pub trait ConflictResolver {
    /// Resolve the conflict in place. Returns false to give up. The caller
    /// validates the result (no conflict markers, only conflicted files
    /// changed) before committing it.
    fn resolve(&self, conflict: &Conflict<'_>) -> Result<bool>;
}

/// Reads a red CI run and says whether it was a flake or whose fault it was.
/// The engine never trusts the answer alone: a named culprit is still tested.
pub trait Triage {
    fn triage(&self, batch: BatchId, tip: &Sha, prs: &[BatchPr]) -> Result<TriageVerdict>;
}

/// Waits out real time between passes. The runtime reads the time through
/// its clock; tests advance a fake clock here instead of sleeping.
pub trait Sleeper {
    fn sleep(&self, milliseconds: u64);
}

/// A step's record of what happened, kept for audit and replay.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub now: u64,
    pub event: merge_train_core::Event,
    pub effects: Vec<merge_train_core::Effect>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ignored: Option<String>,
}

/// Opaque version of the stored state, for compare-and-swap saves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreVersion(pub Option<Sha>);

/// Where the engine's state lives between runs.
pub trait StateStore {
    fn load(&self) -> Result<Option<(State, StoreVersion)>>;
    /// Save the state and append the journal, failing if the stored state is
    /// no longer at `expected` (another run saved first).
    fn save(&self, state: &State, journal: &[JournalEntry], expected: &StoreVersion) -> Result<()>;
}
