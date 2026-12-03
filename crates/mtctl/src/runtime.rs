//! One pass of the engine: load the state, observe the world, feed every
//! event through `transition`, carry out the effects (whose results come
//! back as events), and save. A pass is safe to repeat or to abort halfway:
//! every effect is idempotent or compare-and-swap, and the next pass
//! observes whatever the last one left behind.

use std::collections::VecDeque;

use anyhow::{Context, Result, bail};
use merge_train_core::{
    BatchPhase, CiReport, Config, Effect, Event, Millis, ReleasePhase, Snapshot, State,
    TriageVerdict, observe, transition,
};

use crate::ports::{
    BuildOutcome, Ci, CiRun, ConflictResolver, Forge, JournalEntry, MoveOutcome, Sleeper,
    StateStore, StoreVersion, Triage, Vcs,
};
use crate::settings::Branches;
use crate::status;

/// A runaway loop is a bug; stop rather than spin.
const MAX_EVENTS_PER_PASS: usize = 10_000;

pub struct Ports<'a> {
    pub forge: &'a dyn Forge,
    pub ci: &'a dyn Ci,
    pub vcs: &'a dyn Vcs,
    pub store: &'a dyn StateStore,
    pub resolver: Option<&'a dyn ConflictResolver>,
    pub triage: Option<&'a dyn Triage>,
    pub clock: &'a dyn Fn() -> u64,
}

#[derive(Debug, Default)]
pub struct PassReport {
    pub journal: Vec<JournalEntry>,
    /// Effects that failed without stopping the pass (comments, cleanup).
    pub warnings: Vec<String>,
    /// The saved state as Markdown, also published through the forge.
    pub view: String,
    /// When the engine wants a [`Event::Tick`]: the last transition's
    /// [`merge_train_core::Transition::wake_at`], which is the saved state's.
    pub wake_at: Option<Millis>,
}

/// Runs one pass. `commands` (pause, release, ...) go first.
pub fn pass(
    ports: &Ports<'_>,
    branches: &Branches,
    config: Config,
    commands: Vec<Event>,
) -> Result<(State, PassReport)> {
    let (mut state, version) = match ports.store.load()? {
        Some(loaded) => loaded,
        None => {
            let target = ports
                .vcs
                .branch_head(&branches.target)?
                .with_context(|| format!("the repository has no {} branch", branches.target))?;
            (State::new(target, config.clone()), StoreVersion(None))
        }
    };
    state.config = config;

    let snapshot = snapshot(ports, branches, &state)?;
    let mut events: VecDeque<Event> = commands.into_iter().collect();
    events.extend(observe(&state, &snapshot));

    let mut report = PassReport::default();
    for facts in &snapshot.prs {
        if let Some(blocker) = facts.blocked
            && let Err(error) = ports.forge.explain_blocked(facts.pr, &facts.head, blocker)
        {
            report
                .warnings
                .push(format!("explain why {} is blocked: {error:#}", facts.pr));
        }
    }
    while let Some(event) = events.pop_front() {
        if report.journal.len() >= MAX_EVENTS_PER_PASS {
            bail!("more than {MAX_EVENTS_PER_PASS} events in one pass");
        }
        let now = (ports.clock)();
        let step = transition(&state, now, event.clone());
        report.journal.push(JournalEntry {
            now,
            event,
            effects: step.effects.clone(),
            ignored: step.ignored.map(|ignored| ignored.why.to_owned()),
        });
        state = step.state;
        report.wake_at = step.wake_at;
        for effect in step.effects {
            if let Some(result) = apply(ports, branches, &mut report, effect)? {
                events.push_back(result);
            }
        }
    }

    ports.store.save(&state, &report.journal, &version)?;

    report.view = status::render(&state, branches, (ports.clock)());
    if let Err(error) = ports.forge.publish_status(&report.view) {
        report
            .warnings
            .push(format!("publish the train's status: {error:#}"));
    }
    Ok((state, report))
}

/// How long past a deadline a lingering run wakes, so the pass that follows
/// sees it as passed.
pub const LINGER_MARGIN_MS: u64 = 2_000;

/// What a lingering run is doing, for the caller to print.
pub enum Progress<'a> {
    Passed {
        state: &'a State,
        report: &'a PassReport,
    },
    /// About to sleep `wait_ms` for the engine's deadline at `deadline`.
    Waiting { deadline: u64, wait_ms: u64 },
}

/// Runs a pass, then keeps the run alive for the engine's own deadlines
/// (a batch window closing, a CI run timing out) that fall within
/// `budget_ms` of the start: it sleeps until just past the wake time the
/// last pass reported and runs another full pass, whose observation ends in
/// the [`Event::Tick`] that acts on it, until no wake time is left inside the
/// budget. Each pass loads, observes and saves on its own, so lingering
/// changes nothing about compare-and-swap or crash safety. `commands` go
/// into the first pass only.
pub fn pass_and_linger(
    ports: &Ports<'_>,
    sleeper: &dyn Sleeper,
    branches: &Branches,
    config: Config,
    commands: Vec<Event>,
    budget_ms: u64,
    on_progress: &mut dyn FnMut(Progress<'_>) -> Result<()>,
) -> Result<State> {
    let give_up_at = (ports.clock)().saturating_add(budget_ms);
    let (mut state, mut report) = pass(ports, branches, config.clone(), commands)?;
    on_progress(Progress::Passed {
        state: &state,
        report: &report,
    })?;
    while let Some(deadline) = report.wake_at {
        let wake_at = deadline + LINGER_MARGIN_MS;
        if wake_at > give_up_at {
            break;
        }
        // A deadline that passed during the pass needs no wait.
        let wait_ms = wake_at.saturating_sub((ports.clock)());
        on_progress(Progress::Waiting { deadline, wait_ms })?;
        sleeper.sleep(wait_ms);
        (state, report) = pass(ports, branches, config.clone(), Vec::new())?;
        on_progress(Progress::Passed {
            state: &state,
            report: &report,
        })?;
    }
    Ok(state)
}

/// What [`observe`] needs: the target branch from git, PRs from the forge,
/// and finished CI from the CI system, asked only about runs the engine is
/// waiting on.
fn snapshot(ports: &Ports<'_>, branches: &Branches, state: &State) -> Result<Snapshot> {
    let target = ports.vcs.branch_head(&branches.target)?;
    let prs = ports.forge.queued_prs(state)?;
    let mut ci = Vec::new();
    for batch in &state.stack {
        if let BatchPhase::Testing { tip, .. } = &batch.phase {
            let run = CiRun::Batch {
                batch: batch.id,
                tip: tip.clone(),
            };
            if let Some(outcome) = ports.ci.outcome(&run)? {
                ci.push(CiReport {
                    batch: batch.id,
                    tip: tip.clone(),
                    outcome,
                });
            }
        }
    }
    let release_ci = match &state.release {
        Some(ReleasePhase::Testing { sha }) => ports
            .ci
            .outcome(&CiRun::Release { sha: sha.clone() })?
            .map(|outcome| (sha.clone(), outcome)),
        _ => None,
    };
    Ok(Snapshot {
        target,
        prs,
        ci,
        release_ci,
    })
}

/// Carries out one effect. Returns the event that reports its result, if
/// the effect finishes within the pass. Errors that would leave the train
/// unable to tell what happened abort the pass; the rest become warnings.
fn apply(
    ports: &Ports<'_>,
    branches: &Branches,
    report: &mut PassReport,
    effect: Effect,
) -> Result<Option<Event>> {
    let result = match effect {
        Effect::BuildBatch {
            batch,
            base,
            target,
            prs,
            resolve_conflicts,
        } => {
            let resolver = if resolve_conflicts {
                ports.resolver
            } else {
                None
            };
            match ports
                .vcs
                .build_batch(batch, &base, &target, &prs, resolver)?
            {
                BuildOutcome::Built { tip } => Some(Event::BatchBuilt { batch, tip }),
                BuildOutcome::Conflict { pr, cause } => {
                    Some(Event::BatchConflict { batch, pr, cause })
                }
            }
        }
        Effect::StartCi { batch, tip } => {
            ports.ci.start(&CiRun::Batch { batch, tip })?;
            None
        }
        Effect::Discard { batch } => {
            if let Err(error) = ports.ci.cancel_batch(batch) {
                report
                    .warnings
                    .push(format!("cancel CI for batch {batch}: {error:#}"));
            }
            if let Err(error) = ports.vcs.delete_batch_branch(batch) {
                report
                    .warnings
                    .push(format!("delete batch {batch} branch: {error:#}"));
            }
            None
        }
        Effect::RequestTriage { batch, tip, prs } => {
            let verdict = match ports.triage {
                None => TriageVerdict::Unknown,
                Some(triage) => triage.triage(batch, &tip, &prs).unwrap_or_else(|error| {
                    report
                        .warnings
                        .push(format!("triage batch {batch}: {error:#}"));
                    TriageVerdict::Unknown
                }),
            };
            Some(Event::TriageAnswered {
                batch,
                tip,
                verdict,
            })
        }
        Effect::MoveTarget { batch, from, to } => {
            match ports.vcs.move_branch(&branches.target, &from, &to)? {
                MoveOutcome::Moved => Some(Event::Landed { batch }),
                MoveOutcome::Rejected { current } => Some(Event::LandRejected {
                    batch,
                    target: current,
                }),
            }
        }
        Effect::Eject { pr, head, reason } => {
            ports.forge.eject(pr, &head, &reason)?;
            None
        }
        Effect::Notify { pr, notice } => {
            if let Err(error) = ports.forge.notify(pr, &notice) {
                report.warnings.push(format!("notify {pr}: {error:#}"));
            }
            None
        }
        Effect::StartReleaseCi { sha } => {
            ports.ci.start(&CiRun::Release { sha })?;
            None
        }
        Effect::Promote { sha } => {
            let current = ports
                .vcs
                .branch_head(&branches.release)?
                .with_context(|| format!("the repository has no {} branch", branches.release))?;
            match ports.vcs.move_branch(&branches.release, &current, &sha)? {
                MoveOutcome::Moved => Some(Event::Released { sha }),
                MoveOutcome::Rejected { .. } => Some(Event::ReleaseRejected { sha }),
            }
        }
    };
    Ok(result)
}
