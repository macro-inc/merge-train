//! Turns a snapshot of the outside world into events, so a stateless shell
//! (one that polls a forge) can drive the engine. Pure, like the engine.

use serde::{Deserialize, Serialize};

use crate::io::{CiOutcome, Event};
use crate::model::{BatchId, BatchPhase, Millis, PrNumber, ReleasePhase, Sha, State};

/// Why a PR that asked for the train does not pass the entry bar at its head.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Blocker {
    Draft,
    /// Its required checks have not finished on the head.
    ChecksPending,
    ChecksFailed,
    /// It changes files the train is not allowed to push (on GitHub, workflow
    /// files under its Actions token). It can never queue and must be merged
    /// by hand.
    Protected,
}

/// An open PR into the target branch that asked for the train.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrFacts {
    pub pr: PrNumber,
    pub head: Sha,
    /// When it asked for the train (on GitHub, when the label was added);
    /// earlier PRs queue first.
    pub requested_at: Millis,
    /// Why the PR fails the entry bar at `head`; `None` once it passes: not
    /// a draft, its own CI green.
    pub blocked: Option<Blocker>,
}

impl PrFacts {
    pub fn ready(&self) -> bool {
        self.blocked.is_none()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiReport {
    pub batch: BatchId,
    pub tip: Sha,
    pub outcome: CiOutcome,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub target: Option<Sha>,
    pub prs: Vec<PrFacts>,
    /// Finished CI runs on batch tips.
    pub ci: Vec<CiReport>,
    /// A finished release run, by the commit it tested.
    pub release_ci: Option<(Sha, CiOutcome)>,
}

/// The events that bring `state` in line with `snapshot`, followed by a tick.
/// Events may go stale as earlier ones apply; the engine ignores those.
pub fn observe(state: &State, snapshot: &Snapshot) -> Vec<Event> {
    let mut events = Vec::new();
    if let Some(target) = &snapshot.target
        && *target != state.target
    {
        events.push(Event::TargetMoved {
            target: target.clone(),
        });
    }

    for tracked in state.tracked() {
        match snapshot.prs.iter().find(|facts| facts.pr == tracked.pr) {
            None => events.push(Event::PrLeft { pr: tracked.pr }),
            Some(facts) if facts.head != tracked.head => events.push(Event::PrChanged {
                pr: tracked.pr,
                head: facts.head.clone(),
            }),
            Some(_) => {}
        }
    }

    let mut ready: Vec<&PrFacts> = snapshot
        .prs
        .iter()
        .filter(|facts| facts.ready())
        .filter(|facts| {
            !state
                .tracked()
                .any(|tracked| tracked.pr == facts.pr && tracked.head == facts.head)
        })
        .collect();
    ready.sort_by_key(|facts| (facts.requested_at, facts.pr));
    events.extend(ready.into_iter().map(|facts| Event::PrReady {
        pr: facts.pr,
        head: facts.head.clone(),
    }));

    for report in &snapshot.ci {
        let testing = state.stack.iter().any(|batch| {
            batch.id == report.batch
                && matches!(&batch.phase, BatchPhase::Testing { tip, .. } if *tip == report.tip)
        });
        if testing {
            events.push(Event::CiFinished {
                batch: report.batch,
                tip: report.tip.clone(),
                outcome: report.outcome,
            });
        }
    }

    if let (Some(ReleasePhase::Testing { sha }), Some((tested, outcome))) =
        (&state.release, &snapshot.release_ci)
        && sha == tested
    {
        events.push(Event::ReleaseCiFinished {
            sha: sha.clone(),
            outcome: *outcome,
        });
    }

    events.push(Event::Tick);
    events
}
