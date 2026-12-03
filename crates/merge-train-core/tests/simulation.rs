//! A seeded simulation that drives the real `transition` with a fake world:
//! PRs that break CI, PRs that conflict, flaky CI, and a triage helper that
//! is sometimes wrong, and pairs of good PRs that conflict with each other.
//! After every step the invariants must hold; at the end every PR has landed
//! or been ejected, every good PR is in dev at most once, no bad PR ever
//! reached it, no two clashing PRs both did, and no PR was held back for a
//! clash more often than the train allows.

use std::collections::{BTreeMap, BTreeSet};

use merge_train_core::{
    BatchId, CiOutcome, Config, ConflictCause, Effect, Event, Notice, PrNumber, Sha, SplitStrategy,
    State, TriageVerdict, check_invariants, next_deadline, transition,
};

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Good,
    /// Breaks CI in any tree that contains it.
    Bad,
    /// Never merges onto the train.
    Conflicting,
}

struct World {
    rng: Rng,
    kinds: BTreeMap<PrNumber, Kind>,
    /// Pairs of PRs that do not merge together, smaller number first.
    clashes: BTreeSet<(PrNumber, PrNumber)>,
    /// Which PRs each commit contains.
    trees: BTreeMap<Sha, BTreeSet<PrNumber>>,
    /// (due, sequence, event); the sequence keeps the order stable.
    pending: Vec<(u64, u64, Event)>,
    sequence: u64,
    merged: BTreeMap<PrNumber, u32>,
    ejected: BTreeSet<PrNumber>,
    deferred: BTreeMap<PrNumber, u8>,
    flake_percent: u64,
    lying_triage_percent: u64,
    ci_runs: u64,
}

impl World {
    fn schedule(&mut self, due: u64, event: Event) {
        self.sequence += 1;
        self.pending.push((due, self.sequence, event));
    }

    fn clash(&self, one: PrNumber, other: PrNumber) -> bool {
        self.clashes.contains(&(one.min(other), one.max(other)))
    }

    /// What `pr` conflicts with on top of `tree`, if anything.
    fn conflicts_with(&self, pr: PrNumber, tree: &BTreeSet<PrNumber>) -> bool {
        self.kinds[&pr] == Kind::Conflicting || tree.iter().any(|other| self.clash(pr, *other))
    }

    /// The first PR that does not merge onto `base` plus the PRs before it,
    /// and what the git adapter would say it conflicts with.
    fn first_conflict(
        &self,
        base: &Sha,
        dev: &Sha,
        prs: &[PrNumber],
    ) -> Option<(PrNumber, ConflictCause)> {
        let base_tree = &self.trees[base];
        prs.iter().enumerate().find_map(|(position, pr)| {
            let earlier: Vec<PrNumber> = prs[..position]
                .iter()
                .copied()
                .filter(|mate| self.clash(*pr, *mate))
                .collect();
            let onto_base = !self.conflicts_with(*pr, base_tree);
            if onto_base && earlier.is_empty() {
                return None;
            }
            let cause = if onto_base {
                ConflictCause::EarlierInBatch { prs: earlier }
            } else if base != dev && !self.conflicts_with(*pr, &self.trees[dev]) {
                ConflictCause::BatchesBelow
            } else {
                ConflictCause::Dev
            };
            Some((*pr, cause))
        })
    }

    fn cancel_batch(&mut self, batch: BatchId) {
        self.pending.retain(|(_, _, event)| match event {
            Event::BatchBuilt { batch: id, .. }
            | Event::BatchConflict { batch: id, .. }
            | Event::CiFinished { batch: id, .. }
            | Event::TriageAnswered { batch: id, .. } => *id != batch,
            _ => true,
        });
    }

    fn apply(&mut self, now: u64, effect: Effect) {
        match effect {
            Effect::BuildBatch {
                batch,
                base,
                dev,
                prs,
                ..
            } => {
                self.cancel_batch(batch);
                let numbers: Vec<PrNumber> = prs.iter().map(|entry| entry.pr).collect();
                if let Some((pr, cause)) = self.first_conflict(&base, &dev, &numbers) {
                    self.schedule(now + 60_000, Event::BatchConflict { batch, pr, cause });
                    return;
                }
                let tip = Sha::new(format!("tip-{batch}"));
                let mut tree = self.trees[&base].clone();
                tree.extend(prs.iter().map(|entry| entry.pr));
                self.trees.insert(tip.clone(), tree);
                self.schedule(now + 60_000, Event::BatchBuilt { batch, tip });
            }
            Effect::StartCi { batch, tip } => {
                self.ci_runs += 1;
                let broken = self.trees[&tip]
                    .iter()
                    .any(|pr| self.kinds[pr] == Kind::Bad);
                let outcome = if broken || self.rng.chance(self.flake_percent) {
                    CiOutcome::Red
                } else {
                    CiOutcome::Green
                };
                let duration = 20 * 60_000 + self.rng.below(40 * 60_000);
                self.schedule(
                    now + duration,
                    Event::CiFinished {
                        batch,
                        tip,
                        outcome,
                    },
                );
            }
            Effect::Discard { batch } => self.cancel_batch(batch),
            Effect::RequestTriage { batch, tip, prs } => {
                let bad: Vec<PrNumber> = prs
                    .iter()
                    .map(|entry| entry.pr)
                    .filter(|pr| self.kinds[pr] == Kind::Bad)
                    .collect();
                let verdict = if self.rng.chance(self.lying_triage_percent) {
                    let pick = prs[self.rng.below(prs.len() as u64) as usize].pr;
                    match self.rng.below(3) {
                        0 => TriageVerdict::Flake,
                        1 => TriageVerdict::Culprit { pr: pick },
                        _ => TriageVerdict::Unknown,
                    }
                } else {
                    match bad.as_slice() {
                        [] => TriageVerdict::Flake,
                        [only] => TriageVerdict::Culprit { pr: *only },
                        _ => TriageVerdict::Unknown,
                    }
                };
                self.schedule(
                    now + 5 * 60_000,
                    Event::TriageAnswered {
                        batch,
                        tip,
                        verdict,
                    },
                );
            }
            Effect::MoveDev { batch, .. } => self.schedule(now + 1_000, Event::Landed { batch }),
            Effect::Eject { pr, .. } => {
                self.ejected.insert(pr);
            }
            Effect::Notify {
                pr,
                notice: Notice::Merged { .. },
            } => *self.merged.entry(pr).or_default() += 1,
            Effect::Notify {
                pr,
                notice: Notice::Deferred { .. },
            } => *self.deferred.entry(pr).or_default() += 1,
            Effect::Notify { .. } | Effect::StartReleaseCi { .. } | Effect::PromoteMain { .. } => {}
        }
    }
}

struct Outcome {
    /// A digest of every step, for replay checks.
    trace: String,
    ci_runs: u64,
    landed: u64,
    /// Good PRs a flake got ejected.
    good_ejected: u64,
    /// Times a PR was held back for PRs ahead of it.
    deferrals: u64,
}

/// Runs one seeded world to quiescence, checking every guarantee on the way.
fn simulate(seed: u64, config: Config, flake_percent: u64, lying_triage_percent: u64) -> Outcome {
    simulate_with_clashes(seed, config, flake_percent, lying_triage_percent, 0)
}

/// As [`simulate`], with about `clash_percent` of the good PRs clashing with
/// another good PR.
fn simulate_with_clashes(
    seed: u64,
    config: Config,
    flake_percent: u64,
    lying_triage_percent: u64,
    clash_percent: u64,
) -> Outcome {
    let max_deferrals = config.max_deferrals;
    let mut world = World {
        rng: Rng(seed | 1),
        kinds: BTreeMap::new(),
        clashes: BTreeSet::new(),
        trees: BTreeMap::from([(Sha::new("dev0"), BTreeSet::new())]),
        pending: Vec::new(),
        sequence: 0,
        merged: BTreeMap::new(),
        ejected: BTreeSet::new(),
        deferred: BTreeMap::new(),
        flake_percent,
        lying_triage_percent,
        ci_runs: 0,
    };
    let prs = 40 + world.rng.below(40);
    for number in 1..=prs {
        let kind = match world.rng.below(100) {
            0..=7 => Kind::Bad,
            8..=11 => Kind::Conflicting,
            _ => Kind::Good,
        };
        world.kinds.insert(PrNumber(number), kind);
        let arrives = world.rng.below(8 * 60 * 60_000);
        world.schedule(
            arrives,
            Event::PrReady {
                pr: PrNumber(number),
                head: Sha::new(format!("head-{number}")),
            },
        );
    }
    // A separate generator, so worlds without clashes stay as they were.
    let mut clash_rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
    let good: Vec<PrNumber> = world
        .kinds
        .iter()
        .filter(|(_, kind)| **kind == Kind::Good)
        .map(|(pr, _)| *pr)
        .collect();
    for pr in &good {
        if clash_rng.chance(clash_percent) {
            let other = good[clash_rng.below(good.len() as u64) as usize];
            if other != *pr {
                world.clashes.insert(((*pr).min(other), (*pr).max(other)));
            }
        }
    }

    let mut state = State::new(Sha::new("dev0"), config);
    let mut trace = Vec::new();
    let mut steps = 0;
    let mut clock = 0;
    loop {
        steps += 1;
        assert!(steps < 100_000, "seed {seed}: no quiescence");
        // A deadline already passed changes nothing until something else does.
        let deadline = next_deadline(&state).filter(|deadline| *deadline > clock);
        world
            .pending
            .sort_by_key(|(due, sequence, _)| (*due, *sequence));
        let next_pending = world.pending.first().map(|(due, _, _)| *due);
        let (now, event) = match (next_pending, deadline) {
            (None, None) => break,
            (Some(due), Some(deadline)) if deadline < due => (deadline, Event::Tick),
            (None, Some(deadline)) => (deadline, Event::Tick),
            (Some(_), _) => {
                let (due, _, event) = world.pending.remove(0);
                (due, event)
            }
        };
        clock = now;
        let step = transition(&state, now, event.clone());
        if let Err(broken) = check_invariants(&step.state) {
            panic!("seed {seed}: {broken} after {event:?}");
        }
        trace.push(format!("{now} {event:?} -> {}", step.effects.len()));
        state = step.state;
        for effect in step.effects {
            world.apply(now, effect);
        }
    }

    assert!(
        state.stack.is_empty() && state.queue.is_empty(),
        "seed {seed}: train not empty"
    );
    let dev_tree = &world.trees[&state.dev];
    for (one, other) in &world.clashes {
        assert!(
            !(dev_tree.contains(one) && dev_tree.contains(other)),
            "seed {seed}: clashing {one} and {other} both in dev"
        );
    }
    for (pr, count) in &world.deferred {
        assert!(
            *count <= max_deferrals,
            "seed {seed}: {pr} deferred {count} times"
        );
    }
    for (pr, kind) in &world.kinds {
        let merged = world.merged.get(pr).copied().unwrap_or(0);
        assert!(
            merged > 0 || world.ejected.contains(pr),
            "seed {seed}: {pr} neither landed nor was ejected"
        );
        let clashes = world
            .clashes
            .iter()
            .any(|(one, other)| one == pr || other == pr);
        match kind {
            Kind::Bad | Kind::Conflicting => {
                assert_eq!(merged, 0, "seed {seed}: bad {pr} merged");
                assert!(!dev_tree.contains(pr), "seed {seed}: bad {pr} in dev");
                assert!(
                    world.ejected.contains(pr),
                    "seed {seed}: bad {pr} never ejected"
                );
            }
            Kind::Good => {
                // Flakes can eject a good PR that ends up alone; it never merges twice.
                assert!(merged <= 1, "seed {seed}: {pr} merged {merged} times");
                assert_eq!(
                    merged == 1,
                    dev_tree.contains(pr),
                    "seed {seed}: {pr} merge record disagrees with dev"
                );
                if flake_percent == 0 && !clashes {
                    assert_eq!(merged, 1, "seed {seed}: good {pr} never merged");
                }
            }
        }
    }
    Outcome {
        trace: trace.join("\n"),
        ci_runs: world.ci_runs,
        landed: world.merged.values().map(|count| u64::from(*count)).sum(),
        good_ejected: world
            .ejected
            .iter()
            .filter(|pr| world.kinds[pr] == Kind::Good)
            .count() as u64,
        deferrals: world.deferred.values().map(|count| u64::from(*count)).sum(),
    }
}

#[test]
fn good_prs_land_and_bad_prs_never_do_without_flakes() {
    for seed in 1..=200 {
        simulate(seed, Config::default(), 0, 0);
    }
}

#[test]
fn flaky_ci_and_a_lying_helper_never_land_a_bad_pr() {
    for seed in 1..=200 {
        simulate(seed, Config::default(), 10, 30);
    }
}

#[test]
fn deeper_trains_and_no_helpers_hold_the_same_guarantees() {
    for seed in 1..=100 {
        let config = Config {
            depth: 4,
            prebuild: 2,
            triage: false,
            ..Config::default()
        };
        simulate(seed, config, 5, 0);
    }
}

#[test]
fn pairwise_clashing_prs_land_or_are_ejected_and_are_never_deferred_forever() {
    let mut deferrals = 0;
    for seed in 1..=200 {
        deferrals += simulate_with_clashes(seed, Config::default(), 0, 0, 20).deferrals;
    }
    println!("deferrals: {deferrals}");
    assert!(deferrals > 0, "no world exercised a deferral");
}

#[test]
fn clashes_hold_with_flakes_a_lying_helper_and_deeper_trains() {
    for seed in 1..=150 {
        simulate_with_clashes(seed, Config::default(), 10, 30, 20);
        let config = Config {
            depth: 4,
            prebuild: 2,
            triage: false,
            ..Config::default()
        };
        simulate_with_clashes(seed, config, 5, 0, 30);
        let config = Config {
            max_deferrals: 0,
            max_batch_size: 3,
            ..Config::default()
        };
        simulate_with_clashes(seed, config, 0, 0, 30);
    }
}

#[test]
fn a_seed_replays_identically() {
    assert_eq!(
        simulate(42, Config::default(), 10, 30).trace,
        simulate(42, Config::default(), 10, 30).trace
    );
}

/// CI runs spent per landed PR over many seeds, splitting red batches with
/// `split`, and the good PRs flakes got ejected. Every guarantee is checked
/// on every seed.
fn runs_per_landed_pr(
    config: Config,
    split: SplitStrategy,
    flake_percent: u64,
    lying_triage_percent: u64,
) -> (f64, u64) {
    let (mut ci_runs, mut landed, mut good_ejected) = (0, 0, 0);
    for seed in 1..=300 {
        let config = Config {
            split,
            ..config.clone()
        };
        let outcome = simulate(seed, config, flake_percent, lying_triage_percent);
        ci_runs += outcome.ci_runs;
        landed += outcome.landed;
        good_ejected += outcome.good_ejected;
    }
    (ci_runs as f64 / landed as f64, good_ejected)
}

#[test]
fn chunked_splits_spend_no_more_ci_runs_than_halves() {
    let worlds = [
        ("defaults, no flakes", Config::default(), 0, 0),
        (
            "defaults, flakes and a lying helper",
            Config::default(),
            10,
            30,
        ),
        (
            "no helpers",
            Config {
                triage: false,
                resolve_conflicts: false,
                ..Config::default()
            },
            0,
            0,
        ),
        (
            "depth 1",
            Config {
                depth: 1,
                triage: false,
                ..Config::default()
            },
            0,
            0,
        ),
        (
            "depth 4",
            Config {
                depth: 4,
                prebuild: 2,
                triage: false,
                ..Config::default()
            },
            5,
            0,
        ),
    ];
    for (name, config, flake_percent, lying_triage_percent) in worlds {
        let (halves, halves_ejected) = runs_per_landed_pr(
            config.clone(),
            SplitStrategy::Halves,
            flake_percent,
            lying_triage_percent,
        );
        let (chunks, chunks_ejected) = runs_per_landed_pr(
            config,
            SplitStrategy::Chunks,
            flake_percent,
            lying_triage_percent,
        );
        println!(
            "{name}: CI runs per landed PR: halves {halves:.3}, chunks {chunks:.3}; \
             good PRs ejected: halves {halves_ejected}, chunks {chunks_ejected}"
        );
        assert!(
            chunks <= halves,
            "{name}: chunks spend {chunks:.3} runs per landed PR, halves {halves:.3}"
        );
    }
}
