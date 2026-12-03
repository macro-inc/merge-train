//! The core's boundary: what it is told ([`Event`]) and what it asks the shell
//! to do ([`Effect`]). Results of effects come back as events.

use serde::{Deserialize, Serialize};

use crate::model::{BatchId, PrNumber, Sha};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CiOutcome {
    Green,
    Red,
    /// Cancelled by someone other than the engine. Rerun without blame.
    Cancelled,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "kebab-case")]
pub enum TriageVerdict {
    Flake,
    Culprit { pr: PrNumber },
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Event {
    /// Only advances time: batch windows and CI timeouts. Due at the last
    /// [`crate::Transition::wake_at`]; sending it early or late is harmless.
    Tick,
    /// A PR that asked for the train passed the entry bar at this head.
    PrReady {
        pr: PrNumber,
        head: Sha,
    },
    /// A tracked PR got a new head. It leaves the train until it is ready again.
    PrChanged {
        pr: PrNumber,
        head: Sha,
    },
    /// Withdrawn from the train (on GitHub, unlabeled), closed, or removed by
    /// command.
    PrLeft {
        pr: PrNumber,
    },
    /// Move a queued PR to the front of the waiting PRs.
    Prioritize {
        pr: PrNumber,
    },
    BatchBuilt {
        batch: BatchId,
        tip: Sha,
    },
    /// `pr` could not be merged onto the batch, even with a helper.
    BatchConflict {
        batch: BatchId,
        pr: PrNumber,
        #[serde(default)]
        cause: ConflictCause,
    },
    CiFinished {
        batch: BatchId,
        tip: Sha,
        outcome: CiOutcome,
    },
    TriageAnswered {
        batch: BatchId,
        tip: Sha,
        verdict: TriageVerdict,
    },
    /// The shell fast-forwarded the target branch to the batch tip.
    Landed {
        batch: BatchId,
    },
    /// The target branch was not at the expected commit when the shell tried to land.
    LandRejected {
        batch: BatchId,
        target: Sha,
    },
    /// The shell saw the target branch somewhere the engine did not put it.
    TargetMoved {
        target: Sha,
    },
    Pause,
    Resume,
    /// Promote the current commit of the target branch to the release branch after a full CI run on it.
    ReleaseRequested,
    ReleaseCiFinished {
        sha: Sha,
        outcome: CiOutcome,
    },
    Released {
        sha: Sha,
    },
    ReleaseRejected {
        sha: Sha,
    },
}

/// What a PR that would not merge onto its batch conflicts with, found by
/// merging it alone onto the batch's base and onto the target branch.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "with", rename_all = "kebab-case")]
pub enum ConflictCause {
    /// It does not merge onto the target branch by itself.
    #[default]
    Target,
    /// It merges onto the target branch by itself but not onto the batch's base: the
    /// batches below its own are in the way.
    BatchesBelow,
    /// It merges onto the batch's base by itself: PRs merged before it in
    /// the batch are in the way. `prs` are those whose own changes touch a
    /// conflicted file; empty when none visibly does.
    EarlierInBatch { prs: Vec<PrNumber> },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPr {
    pub pr: PrNumber,
    pub head: Sha,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum EjectReason {
    /// The PR does not merge onto the train. With `clashes_with` empty,
    /// `base` is the target branch and the PR does not merge onto it by itself. Otherwise
    /// it conflicts with those PRs, landing ahead of it in the batch built
    /// on `base`, and was already held back for such conflicts as often as
    /// the train allows. When the clash is with batches below its own, the
    /// train cannot tell which of their PRs it is, and names them all.
    Conflict {
        base: Sha,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        clashes_with: Vec<PrNumber>,
    },
    /// The PR was alone in a red batch with everything below it green.
    FailedCi { tip: Sha },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Notice {
    Queued,
    Batched {
        batch: BatchId,
    },
    /// Back in the queue because a batch it was in was abandoned.
    Requeued {
        batch: BatchId,
        why: RequeueReason,
    },
    Merged {
        batch: BatchId,
        target: Sha,
    },
    /// Taken out of a batch because it conflicts with `behind`, which land
    /// ahead of it. It is tried again once they have left the train.
    Deferred {
        batch: BatchId,
        behind: Vec<PrNumber>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RequeueReason {
    /// A batch below failed, so this one was built on a broken base.
    BelowFailed,
    /// The batch was red and is being split to find the cause.
    Splitting,
    /// Another PR in the batch changed, left, or conflicted.
    BatchChanged,
    /// The target branch moved under the train.
    TargetMoved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Effect {
    /// Merge each PR head onto `base` with a merge commit, in order, and
    /// report [`Event::BatchBuilt`] or [`Event::BatchConflict`].
    ///
    /// On a conflict, `target` tells a PR that does not merge onto the target branch at all
    /// from one that clashes only with PRs ahead of it.
    BuildBatch {
        batch: BatchId,
        base: Sha,
        target: Sha,
        prs: Vec<BatchPr>,
        resolve_conflicts: bool,
    },
    /// Run CI on exactly `tip`; report [`Event::CiFinished`] for that tip.
    StartCi {
        batch: BatchId,
        tip: Sha,
    },
    /// Cancel any CI and delete the batch's branch. Idempotent.
    Discard {
        batch: BatchId,
    },
    RequestTriage {
        batch: BatchId,
        tip: Sha,
        prs: Vec<BatchPr>,
    },
    /// Compare-and-swap the target branch from `from` to `to`; report [`Event::Landed`] or
    /// [`Event::LandRejected`].
    MoveTarget {
        batch: BatchId,
        from: Sha,
        to: Sha,
    },
    /// Take the PR out of the train (on GitHub, remove the label) and tell the
    /// author why.
    Eject {
        pr: PrNumber,
        head: Sha,
        reason: EjectReason,
    },
    Notify {
        pr: PrNumber,
        notice: Notice,
    },
    StartReleaseCi {
        sha: Sha,
    },
    /// Fast-forward the release branch to `sha`; report [`Event::Released`] or
    /// [`Event::ReleaseRejected`].
    Promote {
        sha: Sha,
    },
}

/// An input the core ignored, and why. Stale results are expected (a CI run
/// for a batch that was already cancelled) and are not errors.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Ignored {
    pub event: Event,
    pub why: &'static str,
}
