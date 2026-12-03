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
    /// Only advances time: batch windows and CI timeouts.
    Tick,
    /// A labeled PR passed the entry bar at this head.
    PrReady {
        pr: PrNumber,
        head: Sha,
    },
    /// A tracked PR got a new head. It leaves the train until it is ready again.
    PrChanged {
        pr: PrNumber,
        head: Sha,
    },
    /// Unlabeled, closed, or removed by command.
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
    /// The shell fast-forwarded dev to the batch tip.
    Landed {
        batch: BatchId,
    },
    /// dev was not at the expected commit when the shell tried to land.
    LandRejected {
        batch: BatchId,
        dev: Sha,
    },
    /// The shell saw dev somewhere the engine did not put it.
    DevMoved {
        dev: Sha,
    },
    Pause,
    Resume,
    /// Promote the current dev commit to main after a full CI run on it.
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

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPr {
    pub pr: PrNumber,
    pub head: Sha,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum EjectReason {
    /// The PR does not merge onto the train.
    Conflict { base: Sha },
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
        dev: Sha,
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
    /// dev moved under the train.
    DevMoved,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Effect {
    /// Merge each PR head onto `base` with a merge commit, in order, and
    /// report [`Event::BatchBuilt`] or [`Event::BatchConflict`].
    BuildBatch {
        batch: BatchId,
        base: Sha,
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
    /// Compare-and-swap dev from `from` to `to`; report [`Event::Landed`] or
    /// [`Event::LandRejected`].
    MoveDev {
        batch: BatchId,
        from: Sha,
        to: Sha,
    },
    /// Remove the train label and tell the author why.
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
    /// Fast-forward main to `sha`; report [`Event::Released`] or
    /// [`Event::ReleaseRejected`].
    PromoteMain {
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
