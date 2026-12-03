//! One pass of the engine: load the state, observe the world, feed every
//! event through `transition`, carry out the effects (whose results come
//! back as events), and save. A pass is safe to repeat or to abort halfway:
//! every effect is idempotent or compare-and-swap, and the next pass
//! observes whatever the last one left behind.

use std::collections::VecDeque;

use anyhow::{Context, Result, bail};
use merge_train_core::{Config, Effect, Event, State, TriageVerdict, observe, transition};

use crate::ports::{
    BuildOutcome, ConflictResolver, Forge, JournalEntry, MoveOutcome, StateStore, StoreVersion,
    Triage, Vcs,
};
use crate::status;

pub const DEV: &str = "dev";
pub const MAIN: &str = "main";

/// A runaway loop is a bug; stop rather than spin.
const MAX_EVENTS_PER_PASS: usize = 10_000;

pub struct Ports<'a> {
    pub forge: &'a dyn Forge,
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
}

/// Runs one pass. `commands` (pause, release, ...) go first.
pub fn pass(
    ports: &Ports<'_>,
    config: Config,
    commands: Vec<Event>,
) -> Result<(State, PassReport)> {
    let (mut state, version) = match ports.store.load()? {
        Some(loaded) => loaded,
        None => {
            let dev = ports
                .vcs
                .branch_head(DEV)?
                .context("the repository has no dev branch")?;
            (State::new(dev, config.clone()), StoreVersion(None))
        }
    };
    state.config = config;

    let snapshot = ports.forge.snapshot(&state)?;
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
        for effect in step.effects {
            if let Some(result) = apply(ports, &mut report, effect)? {
                events.push_back(result);
            }
        }
    }

    ports.store.save(&state, &report.journal, &version)?;

    report.view = status::render(&state, (ports.clock)());
    if let Err(error) = ports.forge.publish_status(&report.view) {
        report
            .warnings
            .push(format!("publish the train's status: {error:#}"));
    }
    Ok((state, report))
}

/// Carries out one effect. Returns the event that reports its result, if
/// the effect finishes within the pass. Errors that would leave the train
/// unable to tell what happened abort the pass; the rest become warnings.
fn apply(ports: &Ports<'_>, report: &mut PassReport, effect: Effect) -> Result<Option<Event>> {
    let result = match effect {
        Effect::BuildBatch {
            batch,
            base,
            dev,
            prs,
            resolve_conflicts,
        } => {
            let resolver = if resolve_conflicts {
                ports.resolver
            } else {
                None
            };
            match ports.vcs.build_batch(batch, &base, &dev, &prs, resolver)? {
                BuildOutcome::Built { tip } => Some(Event::BatchBuilt { batch, tip }),
                BuildOutcome::Conflict { pr, cause } => {
                    Some(Event::BatchConflict { batch, pr, cause })
                }
            }
        }
        Effect::StartCi { batch, tip } => {
            ports.forge.start_ci(batch, &tip)?;
            None
        }
        Effect::Discard { batch } => {
            if let Err(error) = ports.forge.cancel_ci(batch) {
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
        Effect::MoveDev { batch, from, to } => match ports.vcs.move_branch(DEV, &from, &to)? {
            MoveOutcome::Moved => Some(Event::Landed { batch }),
            MoveOutcome::Rejected { current } => Some(Event::LandRejected {
                batch,
                dev: current,
            }),
        },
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
            ports.forge.start_release_ci(&sha)?;
            None
        }
        Effect::PromoteMain { sha } => {
            let current = ports
                .vcs
                .branch_head(MAIN)?
                .context("the repository has no main branch")?;
            match ports.vcs.move_branch(MAIN, &current, &sha)? {
                MoveOutcome::Moved => Some(Event::Released { sha }),
                MoveOutcome::Rejected { .. } => Some(Event::ReleaseRejected { sha }),
            }
        }
    };
    Ok(result)
}
