use merge_train_core::{
    BatchId, BatchPhase, BatchPr, Blocker, CiOutcome, Config, Effect, EjectReason, Event, Notice,
    PrFacts, PrNumber, ReleasePhase, RequeueReason, Sha, Snapshot, State, TriageVerdict,
    check_invariants, observe, transition,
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
        vec![Effect::MoveDev {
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
                    dev: sha("t1"),
                },
            },
            Effect::Notify {
                pr: PrNumber(2),
                notice: Notice::Merged {
                    batch: BatchId(1),
                    dev: sha("t1"),
                },
            },
            Effect::MoveDev {
                batch: BatchId(2),
                from: sha("t1"),
                to: sha("t2"),
            },
        ]
    );
    assert_eq!(next.state.dev, sha("t1"));
}

#[test]
fn a_red_batch_is_split_and_the_batch_above_it_requeued_behind_the_halves() {
    let config = Config {
        max_batch_size: 4,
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
    // The first half is rebuilt on dev at once; the second half waits for it.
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
                },
            ),
        ],
    );
    assert!(effects.contains(&Effect::Eject {
        pr: PrNumber(2),
        head: sha("h2"),
        reason: EjectReason::Conflict { base: sha("dev0") },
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
    let next = transition(&state, 2, Event::DevMoved { dev: sha("hotfix") });
    check_invariants(&next.state).unwrap();
    assert_eq!(next.state.dev, sha("hotfix"));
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
    // The shell pushed dev but crashed before reporting Landed.
    let next = transition(&state, 3, Event::DevMoved { dev: sha("t1") });
    assert!(next.state.stack.is_empty());
    assert_eq!(next.state.dev, sha("t1"));
    assert!(next.effects.contains(&Effect::Notify {
        pr: PrNumber(1),
        notice: Notice::Merged {
            batch: BatchId(1),
            dev: sha("t1"),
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
            .any(|effect| matches!(effect, Effect::MoveDev { .. }))
    );
    let next = transition(&state, 4, Event::Resume);
    assert_eq!(
        next.effects,
        vec![Effect::MoveDev {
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
    assert_eq!(effects, vec![Effect::PromoteMain { sha: sha("dev0") }]);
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

#[test]
fn only_prs_past_the_entry_bar_queue_and_a_blocked_new_head_leaves() {
    let facts = |pr: u64, head: &str, blocked: Option<Blocker>| PrFacts {
        pr: PrNumber(pr),
        head: sha(head),
        labeled_at: pr,
        blocked,
    };
    let state = State::new(sha("dev0"), no_helpers());
    let snapshot = Snapshot {
        dev: Some(sha("dev0")),
        prs: vec![
            facts(1, "h1", Some(Blocker::Draft)),
            facts(2, "h2", Some(Blocker::ChecksPending)),
            facts(3, "h3", Some(Blocker::ChecksFailed)),
            facts(4, "h4", Some(Blocker::ChangesWorkflows)),
            facts(5, "h5", None),
        ],
        ..Snapshot::default()
    };

    let events = observe(&state, &snapshot);
    assert_eq!(events, vec![ready(5, "h5"), Event::Tick]);

    let (state, _) = run(&state, events.into_iter().map(|event| (0, event)).collect());
    let snapshot = Snapshot {
        dev: Some(sha("dev0")),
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
