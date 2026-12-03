use merge_train_core::{
    BatchId, BatchPhase, BatchPr, Blocker, CiOutcome, Config, ConflictCause, Effect, EjectReason,
    Event, Notice, PrFacts, PrNumber, ReleasePhase, RequeueReason, Sha, Snapshot, SplitStrategy,
    State, TriageVerdict, check_invariants, observe, transition,
};

const MINUTE: u64 = 60_000;

fn sha(name: &str) -> Sha {
    Sha::new(name)
}

fn no_helpers() -> Config {
    Config {
        triage: false,
        resolve_conflicts: false,
        ..Config::default()
    }
}

/// Applies events in order and returns the final state and every effect.
fn run(state: &State, inputs: Vec<(u64, Event)>) -> (State, Vec<Effect>) {
    let mut state = state.clone();
    let mut effects = Vec::new();
    for (now, event) in inputs {
        let next = transition(&state, now, event);
        check_invariants(&next.state).unwrap();
        state = next.state;
        effects.extend(next.effects);
    }
    (state, effects)
}

fn builds(effects: &[Effect]) -> Vec<(BatchId, Sha, Vec<u64>)> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::BuildBatch {
                batch, base, prs, ..
            } => Some((
                *batch,
                base.clone(),
                prs.iter().map(|entry| entry.pr.0).collect(),
            )),
            _ => None,
        })
        .collect()
}

fn ready(pr: u64, head: &str) -> Event {
    Event::PrReady {
        pr: PrNumber(pr),
        head: sha(head),
    }
}

#[test]
fn a_batch_waits_for_the_window_then_takes_everyone_queued() {
    let state = State::new(sha("dev0"), no_helpers());
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (10_000, ready(2, "h2")),
            (89_999, Event::Tick),
        ],
    );
    assert!(builds(&effects).is_empty());

    let next = transition(&state, 90_000, Event::Tick);
    assert_eq!(
        next.effects[0],
        Effect::BuildBatch {
            batch: BatchId(1),
            base: sha("dev0"),
            target: sha("dev0"),
            prs: vec![
                BatchPr {
                    pr: PrNumber(1),
                    head: sha("h1"),
                },
                BatchPr {
                    pr: PrNumber(2),
                    head: sha("h2"),
                },
            ],
            resolve_conflicts: false,
        }
    );
    assert!(next.state.queue.is_empty());
}

#[test]
fn the_engine_says_when_to_wake_it() {
    let config = no_helpers();
    let ci_timeout = config.ci_timeout_ms;
    let state = State::new(sha("dev0"), config);
    assert_eq!(transition(&state, 0, Event::Tick).wake_at, None);

    // A PR opens the batch window.
    let next = transition(&state, 0, ready(1, "h1"));
    assert_eq!(next.wake_at, Some(90_000));

    // Paused, the train cuts no batch, so the window is no deadline.
    let paused = transition(&next.state, 1, Event::Pause);
    assert_eq!(paused.wake_at, None);
    assert_eq!(
        transition(&paused.state, 2, Event::Resume).wake_at,
        Some(90_000)
    );

    // The window closes and the batch starts testing: the CI timeout is next.
    let (state, _) = run(&next.state, vec![(90_000, Event::Tick)]);
    let next = transition(
        &state,
        90_000,
        Event::BatchBuilt {
            batch: BatchId(1),
            tip: sha("t1"),
        },
    );
    assert_eq!(next.wake_at, Some(90_000 + ci_timeout));

    // CI finishes and the batch lands: nothing is left to wait for.
    let (state, _) = run(
        &next.state,
        vec![(
            5 * MINUTE,
            Event::CiFinished {
                batch: BatchId(1),
                tip: sha("t1"),
                outcome: CiOutcome::Green,
            },
        )],
    );
    let next = transition(&state, 5 * MINUTE, Event::Landed { batch: BatchId(1) });
    assert!(next.state.stack.is_empty());
    assert_eq!(next.wake_at, None);
}

#[test]
fn a_window_that_closed_on_a_full_stack_does_not_hide_the_ci_timeout() {
    let config = Config {
        depth: 1,
        prebuild: 0,
        ..no_helpers()
    };
    let ci_timeout = config.ci_timeout_ms;
    let state = State::new(sha("dev0"), config);
    let (state, _) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (90_000, Event::Tick),
            (
                90_000,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
        ],
    );
    let next = transition(&state, 2 * MINUTE, ready(2, "h2"));
    assert_eq!(next.wake_at, Some(210_000));

    // #2's window closes, but batch 1 holds the only CI slot.
    let next = transition(&next.state, 210_000, Event::Tick);
    assert!(builds(&next.effects).is_empty());
    assert_eq!(next.state.queue.len(), 1);
    assert_eq!(
        next.wake_at,
        Some(90_000 + ci_timeout),
        "the closed window is not a deadline any more"
    );
}

#[test]
fn a_full_batch_is_cut_without_waiting() {
    let config = Config {
        max_batch_size: 2,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (1, ready(2, "h2")),
            (2, ready(3, "h3")),
        ],
    );
    assert_eq!(
        builds(&effects),
        vec![(BatchId(1), sha("dev0"), vec![1, 2])]
    );
    assert_eq!(state.queue.len(), 1);
}

#[test]
fn overlapping_batches_land_in_order_without_a_rerun() {
    let config = Config {
        max_batch_size: 2,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (0, ready(3, "h3")),
            (0, ready(4, "h4")),
            (0, ready(5, "h5")),
            (0, ready(6, "h6")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (
                2,
                Event::BatchBuilt {
                    batch: BatchId(2),
                    tip: sha("t2"),
                },
            ),
            (
                3,
                Event::BatchBuilt {
                    batch: BatchId(3),
                    tip: sha("t3"),
                },
            ),
        ],
    );
    // Batch 2 is built on batch 1, batch 3 on batch 2; only two run CI.
    assert_eq!(
        builds(&effects),
        vec![
            (BatchId(1), sha("dev0"), vec![1, 2]),
            (BatchId(2), sha("t1"), vec![3, 4]),
            (BatchId(3), sha("t2"), vec![5, 6]),
        ]
    );
    let started: Vec<BatchId> = effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::StartCi { batch, .. } => Some(*batch),
            _ => None,
        })
        .collect();
    assert_eq!(started, vec![BatchId(1), BatchId(2)]);
    assert_eq!(state.stack[2].phase, BatchPhase::Built { tip: sha("t3") });

    // Batch 2 finishes first. It waits for batch 1 to land, and its CI slot
    // goes to the prebuilt batch 3.
    let next = transition(
        &state,
        60 * MINUTE,
        Event::CiFinished {
            batch: BatchId(2),
            tip: sha("t2"),
            outcome: CiOutcome::Green,
        },
    );
    assert_eq!(
        next.effects,
        vec![Effect::StartCi {
            batch: BatchId(3),
            tip: sha("t3"),
        }]
    );
    let next = transition(
        &next.state,
        61 * MINUTE,
        Event::CiFinished {
            batch: BatchId(1),
            tip: sha("t1"),
            outcome: CiOutcome::Green,
        },
    );
    assert_eq!(
        next.effects,
        vec![Effect::MoveTarget {
            batch: BatchId(1),
            from: sha("dev0"),
            to: sha("t1"),
        }]
    );

    let next = transition(
        &next.state,
        61 * MINUTE,
        Event::Landed { batch: BatchId(1) },
    );
    assert_eq!(
        next.effects,
        vec![
            Effect::Discard { batch: BatchId(1) },
            Effect::Notify {
                pr: PrNumber(1),
                notice: Notice::Merged {
                    batch: BatchId(1),
                    target: sha("t1"),
                },
            },
            Effect::Notify {
                pr: PrNumber(2),
                notice: Notice::Merged {
                    batch: BatchId(1),
                    target: sha("t1"),
                },
            },
            Effect::MoveTarget {
                batch: BatchId(2),
                from: sha("t1"),
                to: sha("t2"),
            },
        ]
    );
    assert_eq!(next.state.target, sha("t1"));
}

#[test]
fn a_red_batch_is_split_and_the_batch_above_it_requeued_behind_the_halves() {
    let config = Config {
        max_batch_size: 4,
        split: SplitStrategy::Halves,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let mut inputs: Vec<(u64, Event)> = (1..=6)
        .map(|pr| (0, ready(pr, &format!("h{pr}"))))
        .collect();
    inputs.push((
        1,
        Event::BatchBuilt {
            batch: BatchId(1),
            tip: sha("t1"),
        },
    ));
    inputs.push((2, Event::Tick));
    let (state, _) = run(&state, inputs);
    // Batch 2 (PRs 5 and 6) waits for the window, then stacks on batch 1.
    let (state, _) = run(
        &state,
        vec![
            (2 * MINUTE, Event::Tick),
            (
                2 * MINUTE,
                Event::BatchBuilt {
                    batch: BatchId(2),
                    tip: sha("t2"),
                },
            ),
        ],
    );
    assert_eq!(state.stack.len(), 2);

    let next = transition(
        &state,
        50 * MINUTE,
        Event::CiFinished {
            batch: BatchId(1),
            tip: sha("t1"),
            outcome: CiOutcome::Red,
        },
    );
    check_invariants(&next.state).unwrap();
    assert!(
        next.effects
            .contains(&Effect::Discard { batch: BatchId(2) })
    );
    assert!(
        next.effects
            .contains(&Effect::Discard { batch: BatchId(1) })
    );
    assert!(next.effects.contains(&Effect::Notify {
        pr: PrNumber(5),
        notice: Notice::Requeued {
            batch: BatchId(2),
            why: RequeueReason::BelowFailed,
        },
    }));
    // The first half is rebuilt on the target branch at once; the second half waits for it.
    assert_eq!(
        builds(&next.effects),
        vec![(BatchId(3), sha("dev0"), vec![1, 2])]
    );
    let waiting: Vec<u64> = next.state.queue.iter().map(|entry| entry.pr.0).collect();
    assert_eq!(waiting, vec![3, 4, 5, 6]);
}

#[test]
fn a_red_batch_above_a_running_one_waits_before_blaming_anyone() {
    let config = Config {
        max_batch_size: 1,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, _) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(2),
                    tip: sha("t2"),
                },
            ),
        ],
    );
    let next = transition(
        &state,
        10 * MINUTE,
        Event::CiFinished {
            batch: BatchId(2),
            tip: sha("t2"),
            outcome: CiOutcome::Red,
        },
    );
    assert!(next.effects.is_empty());
    assert!(matches!(
        next.state.stack[1].phase,
        BatchPhase::Failed { .. }
    ));

    // Batch 1 is red too: it was the cause, and PR 2 gets another chance.
    let next = transition(
        &next.state,
        11 * MINUTE,
        Event::CiFinished {
            batch: BatchId(1),
            tip: sha("t1"),
            outcome: CiOutcome::Red,
        },
    );
    check_invariants(&next.state).unwrap();
    assert!(next.effects.contains(&Effect::Eject {
        pr: PrNumber(1),
        head: sha("h1"),
        reason: EjectReason::FailedCi { tip: sha("t1") },
    }));
    assert!(!next.effects.iter().any(|effect| matches!(
        effect,
        Effect::Eject {
            pr: PrNumber(2),
            ..
        }
    )));
    assert_eq!(
        builds(&next.effects),
        vec![(BatchId(3), sha("dev0"), vec![2])]
    );
}

#[test]
fn a_lone_pr_is_ejected_only_after_the_batch_below_passes() {
    let config = Config {
        max_batch_size: 1,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(2),
                    tip: sha("t2"),
                },
            ),
            (
                2,
                Event::CiFinished {
                    batch: BatchId(2),
                    tip: sha("t2"),
                    outcome: CiOutcome::Red,
                },
            ),
            (
                3,
                Event::CiFinished {
                    batch: BatchId(1),
                    tip: sha("t1"),
                    outcome: CiOutcome::Green,
                },
            ),
        ],
    );
    assert!(effects.contains(&Effect::Eject {
        pr: PrNumber(2),
        head: sha("h2"),
        reason: EjectReason::FailedCi { tip: sha("t2") },
    }));
    assert_eq!(state.stack.len(), 1);
    assert!(matches!(state.stack[0].phase, BatchPhase::Landing { .. }));
}

#[test]
fn triage_flake_reruns_once_then_splits() {
    let config = Config {
        triage: true,
        resolve_conflicts: false,
        max_batch_size: 2,
        ..Config::default()
    };
    let state = State::new(sha("dev0"), config);
    let red = || Event::CiFinished {
        batch: BatchId(1),
        tip: sha("t1"),
        outcome: CiOutcome::Red,
    };
    let flake = || Event::TriageAnswered {
        batch: BatchId(1),
        tip: sha("t1"),
        verdict: TriageVerdict::Flake,
    };
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (2, red()),
            (3, flake()),
        ],
    );
    assert!(effects.contains(&Effect::RequestTriage {
        batch: BatchId(1),
        tip: sha("t1"),
        prs: vec![
            BatchPr {
                pr: PrNumber(1),
                head: sha("h1"),
            },
            BatchPr {
                pr: PrNumber(2),
                head: sha("h2"),
            },
        ],
    }));
    assert_eq!(
        effects.last(),
        Some(&Effect::StartCi {
            batch: BatchId(1),
            tip: sha("t1"),
        })
    );

    let (state, effects) = run(&state, vec![(4, red()), (5, flake())]);
    assert_eq!(builds(&effects), vec![(BatchId(2), sha("dev0"), vec![1])]);
    assert_eq!(state.queue.len(), 1);
}

#[test]
fn a_named_culprit_is_tested_alone_before_it_is_ejected() {
    let config = Config {
        triage: true,
        resolve_conflicts: false,
        max_batch_size: 3,
        ..Config::default()
    };
    let state = State::new(sha("dev0"), config);
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (0, ready(3, "h3")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (
                2,
                Event::CiFinished {
                    batch: BatchId(1),
                    tip: sha("t1"),
                    outcome: CiOutcome::Red,
                },
            ),
            (
                3,
                Event::TriageAnswered {
                    batch: BatchId(1),
                    tip: sha("t1"),
                    verdict: TriageVerdict::Culprit { pr: PrNumber(2) },
                },
            ),
            (
                4,
                Event::BatchBuilt {
                    batch: BatchId(2),
                    tip: sha("t2"),
                },
            ),
            (
                4,
                Event::BatchBuilt {
                    batch: BatchId(3),
                    tip: sha("t3"),
                },
            ),
        ],
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::Eject { .. }))
    );
    assert_eq!(
        builds(&effects)[1..],
        [
            (BatchId(2), sha("dev0"), vec![1, 3]),
            (BatchId(3), sha("t2"), vec![2])
        ]
    );

    let (_, effects) = run(
        &state,
        vec![
            (
                5,
                Event::CiFinished {
                    batch: BatchId(2),
                    tip: sha("t2"),
                    outcome: CiOutcome::Green,
                },
            ),
            (
                6,
                Event::CiFinished {
                    batch: BatchId(3),
                    tip: sha("t3"),
                    outcome: CiOutcome::Red,
                },
            ),
            (
                7,
                Event::TriageAnswered {
                    batch: BatchId(3),
                    tip: sha("t3"),
                    verdict: TriageVerdict::Culprit { pr: PrNumber(2) },
                },
            ),
        ],
    );
    assert!(effects.contains(&Effect::Eject {
        pr: PrNumber(2),
        head: sha("h2"),
        reason: EjectReason::FailedCi { tip: sha("t3") },
    }));
}

#[test]
fn a_conflict_ejects_only_that_pr() {
    let config = Config {
        max_batch_size: 3,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (0, ready(3, "h3")),
            (
                1,
                Event::BatchConflict {
                    batch: BatchId(1),
                    pr: PrNumber(2),
                    cause: ConflictCause::Target,
                },
            ),
        ],
    );
    assert!(effects.contains(&Effect::Eject {
        pr: PrNumber(2),
        head: sha("h2"),
        reason: EjectReason::Conflict {
            base: sha("dev0"),
            clashes_with: Vec::new(),
        },
    }));
    assert_eq!(builds(&effects)[1], (BatchId(2), sha("dev0"), vec![1, 3]));
    assert!(state.queue.is_empty());
}

#[test]
fn a_new_push_takes_the_pr_out_and_rebuilds_its_batch() {
    let config = Config {
        max_batch_size: 2,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (
                2,
                Event::PrChanged {
                    pr: PrNumber(1),
                    head: sha("h1b"),
                },
            ),
        ],
    );
    assert!(effects.contains(&Effect::Discard { batch: BatchId(1) }));
    // PR 2 already waited its window, so it is rebuilt alone at once.
    assert_eq!(builds(&effects)[1], (BatchId(2), sha("dev0"), vec![2]));
    assert!(state.queue.is_empty());

    // PR 1 waits until its new head is ready, then queues like a new PR.
    let next = transition(&state, 3, ready(1, "h1b"));
    assert_eq!(next.state.queue.len(), 1);
    assert_eq!(next.state.queue[0].head, sha("h1b"));
}

#[test]
fn dev_moved_by_someone_else_requeues_everything() {
    let config = Config {
        max_batch_size: 1,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, _) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
        ],
    );
    let next = transition(
        &state,
        2,
        Event::TargetMoved {
            target: sha("hotfix"),
        },
    );
    check_invariants(&next.state).unwrap();
    assert_eq!(next.state.target, sha("hotfix"));
    assert_eq!(
        builds(&next.effects),
        vec![(BatchId(3), sha("hotfix"), vec![1])]
    );
}

#[test]
fn dev_at_a_green_tip_counts_as_landed_after_a_crash() {
    let config = Config {
        max_batch_size: 1,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, _) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (
                2,
                Event::CiFinished {
                    batch: BatchId(1),
                    tip: sha("t1"),
                    outcome: CiOutcome::Green,
                },
            ),
        ],
    );
    // The shell pushed the target branch but crashed before reporting Landed.
    let next = transition(&state, 3, Event::TargetMoved { target: sha("t1") });
    assert!(next.state.stack.is_empty());
    assert_eq!(next.state.target, sha("t1"));
    assert!(next.effects.contains(&Effect::Notify {
        pr: PrNumber(1),
        notice: Notice::Merged {
            batch: BatchId(1),
            target: sha("t1"),
        },
    }));
}

#[test]
fn ci_that_never_finishes_times_out_as_red() {
    let config = Config {
        max_batch_size: 1,
        ci_timeout_ms: 30 * MINUTE,
        triage: true,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (30 * MINUTE, Event::Tick),
        ],
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::StartCi { .. }))
    );
    let effects = transition(&state, 30 * MINUTE + 1, Event::Tick).effects;
    assert!(effects.contains(&Effect::Eject {
        pr: PrNumber(1),
        head: sha("h1"),
        reason: EjectReason::FailedCi { tip: sha("t1") },
    }));
}

#[test]
fn stale_ci_results_are_ignored() {
    let state = State::new(sha("dev0"), no_helpers());
    let next = transition(
        &state,
        0,
        Event::CiFinished {
            batch: BatchId(9),
            tip: sha("t9"),
            outcome: CiOutcome::Green,
        },
    );
    assert_eq!(next.state, state);
    assert!(next.effects.is_empty());
    assert_eq!(
        next.ignored.map(|ignored| ignored.why),
        Some("unknown batch")
    );
}

#[test]
fn pause_stops_landing_and_resume_lands() {
    let config = Config {
        max_batch_size: 1,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
            (2, Event::Pause),
            (
                3,
                Event::CiFinished {
                    batch: BatchId(1),
                    tip: sha("t1"),
                    outcome: CiOutcome::Green,
                },
            ),
        ],
    );
    assert!(
        !effects
            .iter()
            .any(|effect| matches!(effect, Effect::MoveTarget { .. }))
    );
    let next = transition(&state, 4, Event::Resume);
    assert_eq!(
        next.effects,
        vec![Effect::MoveTarget {
            batch: BatchId(1),
            from: sha("dev0"),
            to: sha("t1"),
        }]
    );
}

#[test]
fn release_runs_full_ci_on_the_dev_commit_then_promotes_it() {
    let state = State::new(sha("dev0"), no_helpers());
    let (state, effects) = run(&state, vec![(0, Event::ReleaseRequested)]);
    assert_eq!(effects, vec![Effect::StartReleaseCi { sha: sha("dev0") }]);
    let (state, effects) = run(
        &state,
        vec![(
            1,
            Event::ReleaseCiFinished {
                sha: sha("dev0"),
                outcome: CiOutcome::Green,
            },
        )],
    );
    assert_eq!(effects, vec![Effect::Promote { sha: sha("dev0") }]);
    assert_eq!(
        state.release,
        Some(ReleasePhase::Promoting { sha: sha("dev0") })
    );
    let (state, _) = run(&state, vec![(2, Event::Released { sha: sha("dev0") })]);
    assert_eq!(state.release, None);
}

#[test]
fn state_round_trips_through_json() {
    let config = Config {
        max_batch_size: 1,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (state, _) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (
                1,
                Event::BatchBuilt {
                    batch: BatchId(1),
                    tip: sha("t1"),
                },
            ),
        ],
    );
    let json = serde_json::to_string(&state).unwrap();
    let back: State = serde_json::from_str(&json).unwrap();
    assert_eq!(back, state);
}

fn built(batch: u64) -> Event {
    Event::BatchBuilt {
        batch: BatchId(batch),
        tip: sha(&format!("t{batch}")),
    }
}

fn ci(batch: u64, outcome: CiOutcome) -> Event {
    Event::CiFinished {
        batch: BatchId(batch),
        tip: sha(&format!("t{batch}")),
        outcome,
    }
}

fn landed(batch: u64) -> Event {
    Event::Landed {
        batch: BatchId(batch),
    }
}

fn ci_started(effects: &[Effect]) -> Vec<u64> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::StartCi { batch, .. } => Some(batch.0),
            _ => None,
        })
        .collect()
}

fn ejected(effects: &[Effect]) -> Vec<(u64, Sha)> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Eject {
                pr,
                reason: EjectReason::FailedCi { tip },
                ..
            } => Some((pr.0, tip.clone())),
            _ => None,
        })
        .collect()
}

fn merged(effects: &[Effect]) -> Vec<u64> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Notify {
                pr,
                notice: Notice::Merged { .. },
            } => Some(pr.0),
            _ => None,
        })
        .collect()
}

/// PRs `1..=count` in one full batch, built as `t1` and red.
fn red_batch(config: Config, count: u64) -> State {
    let config = Config {
        max_batch_size: count as usize,
        ..config
    };
    let mut inputs: Vec<(u64, Event)> = (1..=count)
        .map(|pr| (0, ready(pr, &format!("h{pr}"))))
        .collect();
    inputs.push((1, built(1)));
    inputs.push((2, ci(1, CiOutcome::Red)));
    run(&State::new(sha("dev0"), config), inputs).0
}

#[test]
fn the_last_pr_of_a_red_batch_is_blamed_with_no_run_of_its_own() {
    let state = red_batch(no_helpers(), 4);
    // PRs 1 to 3 go into two stacked chunks; PR 4 waits on the red run.
    let (state, effects) = run(
        &state,
        vec![(3, built(2)), (3, built(3)), (10, ci(2, CiOutcome::Green))],
    );
    assert_eq!(builds(&effects), vec![(BatchId(3), sha("t2"), vec![3]),]);
    assert_eq!(ci_started(&effects), vec![2, 3]);
    assert_eq!(state.queue.len(), 1);
    assert!(state.queue[0].pending_blame.is_some());
    assert!(ejected(&effects).is_empty());

    let (state, effects) = run(
        &state,
        vec![
            (11, ci(3, CiOutcome::Green)),
            (12, landed(2)),
            (13, landed(3)),
        ],
    );
    assert_eq!(ejected(&effects), vec![(4, sha("t1"))]);
    assert!(builds(&effects).is_empty());
    assert!(ci_started(&effects).is_empty());
    assert_eq!(merged(&effects), vec![1, 2, 3]);
    assert!(state.stack.is_empty() && state.queue.is_empty());
}

#[test]
fn a_culprit_in_a_middle_chunk_is_found_and_the_last_pr_is_tested_after_all() {
    let config = Config {
        depth: 3,
        ..no_helpers()
    };
    let state = red_batch(config, 6);
    // Chunks [1, 2], [3, 4] and [5] run at once; PR 6 waits.
    let (state, effects) = run(&state, vec![(3, built(2)), (3, built(3)), (3, built(4))]);
    assert_eq!(
        builds(&effects),
        vec![
            (BatchId(3), sha("t2"), vec![3, 4]),
            (BatchId(4), sha("t3"), vec![5])
        ]
    );
    assert_eq!(ci_started(&effects), vec![2, 3, 4]);

    // PR 3 is bad. [3, 4] is split the same way: PR 4 now waits on [3].
    let (state, effects) = run(
        &state,
        vec![
            (10, ci(2, CiOutcome::Green)),
            (11, ci(3, CiOutcome::Red)),
            (12, landed(2)),
            (13, built(5)),
            (20, ci(5, CiOutcome::Red)),
        ],
    );
    assert!(effects.contains(&Effect::Discard { batch: BatchId(4) }));
    assert_eq!(builds(&effects)[0], (BatchId(5), sha("t2"), vec![3]));
    // [3] failed alone, so PR 4's evidence is gone and it is tested.
    assert_eq!(ejected(&effects), vec![(3, sha("t5"))]);
    assert_eq!(builds(&effects)[1], (BatchId(6), sha("t2"), vec![4]));

    let (state, effects) = run(
        &state,
        vec![
            (21, built(6)),
            (22, built(7)),
            (30, ci(6, CiOutcome::Green)),
            (31, ci(7, CiOutcome::Green)),
            (32, landed(6)),
            (33, landed(7)),
            (34, built(8)),
            (40, ci(8, CiOutcome::Green)),
            (41, landed(8)),
        ],
    );
    assert_eq!(
        builds(&effects),
        vec![
            (BatchId(7), sha("t6"), vec![5]),
            (BatchId(8), sha("t7"), vec![6]),
        ]
    );
    assert!(ejected(&effects).is_empty());
    assert_eq!(merged(&effects), vec![4, 5, 6]);
    assert!(state.stack.is_empty() && state.queue.is_empty());
}

#[test]
fn two_culprits_are_both_found() {
    let state = red_batch(no_helpers(), 4);
    // PRs 2 and 4 are bad. Chunks [1, 2] and [3]; PR 4 waits.
    let (state, effects) = run(
        &state,
        vec![
            (3, built(2)),
            (3, built(3)),
            (10, ci(2, CiOutcome::Red)),
            (11, built(4)),
            (20, ci(4, CiOutcome::Green)),
        ],
    );
    assert!(effects.contains(&Effect::Discard { batch: BatchId(3) }));
    // [1, 2] was split into [1], with PR 2 waiting on it: [1] green blames 2.
    assert_eq!(
        builds(&effects)[1..],
        [
            (BatchId(4), sha("dev0"), vec![1]),
            (BatchId(5), sha("t4"), vec![3]),
        ]
    );
    assert_eq!(ejected(&effects), vec![(2, sha("t2"))]);

    let (state, effects) = run(
        &state,
        vec![
            (21, landed(4)),
            (21, built(5)),
            (30, ci(5, CiOutcome::Green)),
            (31, landed(5)),
            (32, built(6)),
            (40, ci(6, CiOutcome::Red)),
        ],
    );
    // PR 4's red run had PR 2 under it, so it gets a run of its own.
    assert_eq!(builds(&effects), vec![(BatchId(6), sha("t5"), vec![4])]);
    assert_eq!(merged(&effects), vec![1, 3]);
    assert_eq!(ejected(&effects), vec![(4, sha("t6"))]);
    assert!(state.stack.is_empty() && state.queue.is_empty());
}

#[test]
fn dev_moving_mid_split_drops_the_blame_and_tests_the_last_pr() {
    let state = red_batch(no_helpers(), 3);
    let (state, _) = run(&state, vec![(3, built(2)), (3, built(3))]);
    // A hotfix lands under the chunks: the red run no longer describes the target branch.
    let (state, effects) = run(
        &state,
        vec![
            (
                4,
                Event::TargetMoved {
                    target: sha("hotfix"),
                },
            ),
            (5, built(4)),
            (5, built(5)),
            (10, ci(4, CiOutcome::Green)),
            (11, ci(5, CiOutcome::Green)),
            (12, landed(4)),
            (13, landed(5)),
            (14, built(6)),
            (20, ci(6, CiOutcome::Green)),
            (21, landed(6)),
        ],
    );
    assert_eq!(
        builds(&effects),
        vec![
            (BatchId(4), sha("hotfix"), vec![1]),
            (BatchId(5), sha("t4"), vec![2]),
            (BatchId(6), sha("t5"), vec![3]),
        ]
    );
    assert!(ejected(&effects).is_empty());
    assert_eq!(merged(&effects), vec![1, 2, 3]);
    assert!(state.stack.is_empty() && state.queue.is_empty());
}

#[test]
fn a_pr_leaving_a_chunk_drops_the_blame() {
    let state = red_batch(no_helpers(), 3);
    let (state, effects) = run(
        &state,
        vec![
            (3, built(2)),
            (3, built(3)),
            (4, Event::PrLeft { pr: PrNumber(1) }),
            (5, built(4)),
            (10, ci(4, CiOutcome::Green)),
            (11, landed(4)),
        ],
    );
    // Without PR 1 the chunks no longer match the red run, so PR 3 is tested.
    assert_eq!(
        builds(&effects),
        vec![
            (BatchId(3), sha("t2"), vec![2]),
            (BatchId(4), sha("dev0"), vec![2]),
            (BatchId(5), sha("t4"), vec![3]),
        ]
    );
    assert!(ejected(&effects).is_empty());
    assert!(state.queue.is_empty());
}

#[test]
fn a_timed_out_batch_blames_no_one_without_a_run() {
    let config = Config {
        max_batch_size: 2,
        ci_timeout_ms: 30 * MINUTE,
        ..no_helpers()
    };
    let state = State::new(sha("dev0"), config);
    let (_, effects) = run(
        &state,
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (1, built(1)),
            (31 * MINUTE, Event::Tick),
            (31 * MINUTE, built(2)),
            (32 * MINUTE, built(3)),
        ],
    );
    assert_eq!(
        builds(&effects)[1..],
        [
            (BatchId(2), sha("dev0"), vec![1]),
            (BatchId(3), sha("t2"), vec![2])
        ]
    );
    assert_eq!(ci_started(&effects), vec![1, 2, 3]);
}

#[test]
fn at_depth_one_the_chunks_run_one_after_another() {
    let config = Config {
        depth: 1,
        ..no_helpers()
    };
    let state = red_batch(config, 4);
    let (state, effects) = run(&state, vec![(3, built(2)), (3, built(3))]);
    // Both chunks are built, but only the bottom one runs.
    assert_eq!(builds(&effects), vec![(BatchId(3), sha("t2"), vec![3])]);
    assert_eq!(ci_started(&effects), vec![2]);
    let (state, effects) = run(
        &state,
        vec![
            (10, ci(2, CiOutcome::Green)),
            (11, landed(2)),
            (20, ci(3, CiOutcome::Green)),
            (21, landed(3)),
        ],
    );
    assert_eq!(ci_started(&effects), vec![3]);
    assert_eq!(ejected(&effects), vec![(4, sha("t1"))]);
    assert_eq!(merged(&effects), vec![1, 2, 3]);
    assert!(state.stack.is_empty() && state.queue.is_empty());
}
#[test]
fn only_prs_past_the_entry_bar_queue_and_a_blocked_new_head_leaves() {
    let facts = |pr: u64, head: &str, blocked: Option<Blocker>| PrFacts {
        pr: PrNumber(pr),
        head: sha(head),
        requested_at: pr,
        blocked,
    };
    let state = State::new(sha("dev0"), no_helpers());
    let snapshot = Snapshot {
        target: Some(sha("dev0")),
        prs: vec![
            facts(1, "h1", Some(Blocker::Draft)),
            facts(2, "h2", Some(Blocker::ChecksPending)),
            facts(3, "h3", Some(Blocker::ChecksFailed)),
            facts(4, "h4", Some(Blocker::Protected)),
            facts(5, "h5", None),
        ],
        ..Snapshot::default()
    };

    let events = observe(&state, &snapshot);
    assert_eq!(events, vec![ready(5, "h5"), Event::Tick]);

    let (state, _) = run(&state, events.into_iter().map(|event| (0, event)).collect());
    let snapshot = Snapshot {
        target: Some(sha("dev0")),
        prs: vec![facts(5, "h5b", Some(Blocker::ChecksPending))],
        ..Snapshot::default()
    };

    let events = observe(&state, &snapshot);
    assert_eq!(
        events,
        vec![
            Event::PrChanged {
                pr: PrNumber(5),
                head: sha("h5b")
            },
            Event::Tick
        ]
    );
    let (state, _) = run(&state, events.into_iter().map(|event| (1, event)).collect());
    assert!(state.queue.is_empty());
}

fn conflict(batch: u64, pr: u64, cause: ConflictCause) -> Event {
    Event::BatchConflict {
        batch: BatchId(batch),
        pr: PrNumber(pr),
        cause,
    }
}

fn earlier_in_batch(prs: &[u64]) -> ConflictCause {
    ConflictCause::EarlierInBatch {
        prs: prs.iter().copied().map(PrNumber).collect(),
    }
}

fn conflict_ejections(effects: &[Effect]) -> Vec<(u64, Sha, Vec<u64>)> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Eject {
                pr,
                reason: EjectReason::Conflict { base, clashes_with },
                ..
            } => Some((
                pr.0,
                base.clone(),
                clashes_with.iter().map(|pr| pr.0).collect(),
            )),
            _ => None,
        })
        .collect()
}

fn deferrals(effects: &[Effect]) -> Vec<(u64, Vec<u64>)> {
    effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Notify {
                pr,
                notice: Notice::Deferred { behind, .. },
            } => Some((pr.0, behind.iter().map(|pr| pr.0).collect())),
            _ => None,
        })
        .collect()
}

/// PRs 1 to 3 in batch 1 on dev0, where PR 3 clashes with PR 1 only.
fn batch_mate_conflict(config: Config) -> (State, Vec<Effect>) {
    let config = Config {
        max_batch_size: 3,
        ..config
    };
    run(
        &State::new(sha("dev0"), config),
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (0, ready(3, "h3")),
            (1, conflict(1, 3, earlier_in_batch(&[1]))),
        ],
    )
}

#[test]
fn a_pr_that_clashes_with_a_batch_mate_waits_for_it_and_lands_in_the_next_batch() {
    let (state, effects) = batch_mate_conflict(no_helpers());
    assert!(conflict_ejections(&effects).is_empty());
    assert_eq!(deferrals(&effects), vec![(3, vec![1])]);
    assert_eq!(builds(&effects)[1], (BatchId(2), sha("dev0"), vec![1, 2]));
    assert_eq!(state.queue.len(), 1);
    assert_eq!(state.queue[0].deferred_behind, vec![PrNumber(1)]);

    // A PR that arrives meanwhile is batched on top; PR 3 still waits, since
    // PR 1 has not landed yet.
    let (state, effects) = run(
        &state,
        vec![
            (2, built(2)),
            (3, ready(4, "h4")),
            (3 + 2 * MINUTE, Event::Tick),
        ],
    );
    assert_eq!(builds(&effects), vec![(BatchId(3), sha("t2"), vec![4])]);
    assert_eq!(state.queue.len(), 1);

    let (state, effects) = run(
        &state,
        vec![
            (4 * MINUTE, built(3)),
            (10 * MINUTE, ci(2, CiOutcome::Green)),
            (10 * MINUTE, landed(2)),
        ],
    );
    assert_eq!(merged(&effects), vec![1, 2]);
    assert_eq!(builds(&effects), vec![(BatchId(4), sha("t3"), vec![3])]);
    assert!(state.queue.is_empty());
    assert!(state.stack[1].prs[0].deferred_behind.is_empty());

    let (state, effects) = run(
        &state,
        vec![
            (11 * MINUTE, built(4)),
            (12 * MINUTE, ci(3, CiOutcome::Green)),
            (12 * MINUTE, landed(3)),
            (13 * MINUTE, ci(4, CiOutcome::Green)),
            (13 * MINUTE, landed(4)),
        ],
    );
    assert_eq!(merged(&effects), vec![4, 3]);
    assert!(state.stack.is_empty() && state.queue.is_empty());
}

#[test]
fn a_pr_that_does_not_merge_onto_dev_is_ejected_naming_dev() {
    let config = Config {
        max_batch_size: 2,
        ..no_helpers()
    };
    let (state, effects) = run(
        &State::new(sha("dev0"), config),
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (1, conflict(1, 2, ConflictCause::Target)),
        ],
    );
    assert_eq!(conflict_ejections(&effects), vec![(2, sha("dev0"), vec![])]);
    assert!(deferrals(&effects).is_empty());
    assert!(state.queue.is_empty());
}

#[test]
fn a_deferred_pr_that_then_conflicts_with_dev_is_ejected() {
    let (state, _) = batch_mate_conflict(no_helpers());
    let (state, effects) = run(
        &state,
        vec![(2, built(2)), (3, ci(2, CiOutcome::Green)), (3, landed(2))],
    );
    assert_eq!(builds(&effects), vec![(BatchId(3), sha("t2"), vec![3])]);

    // PR 1 is in the target branch now, and PR 3 alone does not merge onto it.
    let (state, effects) = run(&state, vec![(4, conflict(3, 3, ConflictCause::Target))]);
    assert_eq!(conflict_ejections(&effects), vec![(3, sha("t2"), vec![])]);
    assert!(state.stack.is_empty() && state.queue.is_empty());
}

#[test]
fn a_pr_is_deferred_at_most_max_deferrals_times() {
    let config = Config {
        max_deferrals: 1,
        ..no_helpers()
    };
    let (state, _) = batch_mate_conflict(config);
    // PR 4 queues while PR 3 waits and is put first; once PR 1 lands they
    // are batched together and PR 3 clashes with PR 4 too. It already used
    // its one deferral.
    let (state, effects) = run(
        &state,
        vec![
            (2, ready(4, "h4")),
            (2, Event::Prioritize { pr: PrNumber(4) }),
            (3, built(2)),
            (4, ci(2, CiOutcome::Green)),
            (4, landed(2)),
            (2 * MINUTE, Event::Tick),
            (2 * MINUTE, conflict(3, 3, earlier_in_batch(&[4]))),
        ],
    );
    assert_eq!(builds(&effects)[0], (BatchId(3), sha("t2"), vec![4, 3]));
    assert_eq!(conflict_ejections(&effects), vec![(3, sha("t2"), vec![4])]);
    assert!(deferrals(&effects).is_empty());
    assert_eq!(builds(&effects)[1], (BatchId(4), sha("t2"), vec![4]));
    assert!(state.queue.is_empty());
}

#[test]
fn a_pr_that_clashes_with_the_batch_below_waits_for_it_to_land() {
    let config = Config {
        max_batch_size: 1,
        ..no_helpers()
    };
    let (state, effects) = run(
        &State::new(sha("dev0"), config),
        vec![
            (0, ready(1, "h1")),
            (0, ready(2, "h2")),
            (1, built(1)),
            (2, conflict(2, 2, ConflictCause::BatchesBelow)),
        ],
    );
    assert_eq!(deferrals(&effects), vec![(2, vec![1])]);
    assert!(conflict_ejections(&effects).is_empty());
    assert_eq!(state.stack.len(), 1);
    assert_eq!(state.queue[0].deferred_behind, vec![PrNumber(1)]);

    let (state, effects) = run(&state, vec![(3, ci(1, CiOutcome::Green)), (3, landed(1))]);
    assert_eq!(builds(&effects), vec![(BatchId(3), sha("t1"), vec![2])]);
    assert!(state.queue.is_empty());
}

#[test]
fn a_deferred_pr_moves_on_when_the_pr_it_waits_for_leaves() {
    let (state, _) = batch_mate_conflict(no_helpers());
    let (state, effects) = run(&state, vec![(2, Event::PrLeft { pr: PrNumber(1) })]);
    assert_eq!(
        builds(&effects),
        vec![(BatchId(3), sha("dev0"), vec![2, 3])]
    );
    assert!(state.queue.is_empty());
}

#[test]
fn state_saved_when_the_target_branch_was_called_dev_still_loads() {
    let state = State::new(sha("t1"), Config::default());
    let mut saved = serde_json::to_value(&state).unwrap();
    let target = saved.as_object_mut().unwrap().remove("target").unwrap();
    saved["dev"] = target;

    let loaded: State = serde_json::from_value(saved).unwrap();

    assert_eq!(loaded, state);
}
