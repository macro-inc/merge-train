//! The runtime against in-memory ports: two passes take two PRs from ready
//! to merged, a landing that loses the race to a foreign push rebuilds, and a
//! lingering run wakes for the engine's own deadlines. The fake host uses
//! branch names other than the defaults, so nothing may assume `dev`.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use anyhow::Result;
use merge_train_core::{
    BatchId, BatchPr, Blocker, CiOutcome, CiReport, Config, EjectReason, Event, Notice, PrFacts,
    PrNumber, Sha, State,
};
use mtctl::ports::{
    BuildOutcome, Ci, CiRun, ConflictResolver, Forge, JournalEntry, MoveOutcome, Sleeper,
    StateStore, StoreVersion, Vcs,
};
use mtctl::runtime::{LINGER_MARGIN_MS, Ports, Progress, pass, pass_and_linger};
use mtctl::settings::Branches;

const TARGET: &str = "trunk";

fn branches() -> Branches {
    Branches {
        target: TARGET.into(),
        release: "stable".into(),
    }
}

#[derive(Default)]
struct FakeHost {
    prs: RefCell<Vec<PrFacts>>,
    ci: RefCell<Vec<CiReport>>,
    started_ci: RefCell<Vec<(BatchId, Sha)>>,
    notices: RefCell<Vec<(PrNumber, Notice)>>,
    explained: RefCell<Vec<(PrNumber, Sha, Blocker)>>,
    published: RefCell<Vec<String>>,
    branches: RefCell<BTreeMap<String, Sha>>,
    saved: RefCell<Option<(State, usize)>>,
}

impl Forge for FakeHost {
    fn queued_prs(&self, _state: &State) -> Result<Vec<PrFacts>> {
        Ok(self.prs.borrow().clone())
    }

    fn title(&self, pr: PrNumber) -> Result<String> {
        Ok(format!("PR {pr}"))
    }

    fn notify(&self, pr: PrNumber, notice: &Notice) -> Result<()> {
        self.notices.borrow_mut().push((pr, notice.clone()));
        Ok(())
    }

    fn explain_blocked(&self, pr: PrNumber, head: &Sha, blocker: Blocker) -> Result<()> {
        self.explained
            .borrow_mut()
            .push((pr, head.clone(), blocker));
        Ok(())
    }

    fn eject(&self, _pr: PrNumber, _head: &Sha, _reason: &EjectReason) -> Result<()> {
        Ok(())
    }

    fn publish_status(&self, view: &str) -> Result<()> {
        self.published.borrow_mut().push(view.to_owned());
        Ok(())
    }
}

impl Ci for FakeHost {
    fn start(&self, run: &CiRun) -> Result<()> {
        if let CiRun::Batch { batch, tip } = run {
            self.started_ci.borrow_mut().push((*batch, tip.clone()));
        }
        Ok(())
    }

    fn outcome(&self, run: &CiRun) -> Result<Option<CiOutcome>> {
        Ok(match run {
            CiRun::Batch { batch, tip } => self
                .ci
                .borrow()
                .iter()
                .find(|report| report.batch == *batch && report.tip == *tip)
                .map(|report| report.outcome),
            CiRun::Release { .. } => None,
        })
    }

    fn cancel_batch(&self, _batch: BatchId) -> Result<()> {
        Ok(())
    }

    fn failure_log(&self, _run: &CiRun, _max_bytes: usize) -> Result<String> {
        Ok(String::new())
    }
}

impl Vcs for FakeHost {
    fn build_batch(
        &self,
        batch: BatchId,
        base: &Sha,
        _target: &Sha,
        prs: &[BatchPr],
        _resolver: Option<&dyn ConflictResolver>,
    ) -> Result<BuildOutcome> {
        let heads: Vec<String> = prs.iter().map(|entry| entry.head.0.clone()).collect();
        let tip = Sha::new(format!("{base}+{}", heads.join("+")));
        self.branches
            .borrow_mut()
            .insert(format!("merge-train/batch-{batch}"), tip.clone());
        Ok(BuildOutcome::Built { tip })
    }

    fn move_branch(&self, branch: &str, from: &Sha, to: &Sha) -> Result<MoveOutcome> {
        let mut branches = self.branches.borrow_mut();
        let current = branches
            .get(branch)
            .cloned()
            .unwrap_or_else(|| Sha::new(""));
        if current != *from {
            return Ok(MoveOutcome::Rejected { current });
        }
        branches.insert(branch.to_owned(), to.clone());
        Ok(MoveOutcome::Moved)
    }

    fn delete_batch_branch(&self, batch: BatchId) -> Result<()> {
        self.branches
            .borrow_mut()
            .remove(&format!("merge-train/batch-{batch}"));
        Ok(())
    }

    fn branch_head(&self, branch: &str) -> Result<Option<Sha>> {
        Ok(self.branches.borrow().get(branch).cloned())
    }
}

impl StateStore for FakeHost {
    fn load(&self) -> Result<Option<(State, StoreVersion)>> {
        Ok(self.saved.borrow().as_ref().map(|(state, version)| {
            (
                state.clone(),
                StoreVersion(Some(Sha::new(version.to_string()))),
            )
        }))
    }

    fn save(
        &self,
        state: &State,
        _journal: &[JournalEntry],
        expected: &StoreVersion,
    ) -> Result<()> {
        let mut saved = self.saved.borrow_mut();
        let current = saved
            .as_ref()
            .map(|(_, version)| Sha::new(version.to_string()));
        anyhow::ensure!(current == expected.0, "state moved");
        let next = saved.as_ref().map_or(1, |(_, version)| version + 1);
        *saved = Some((state.clone(), next));
        Ok(())
    }
}

fn config() -> Config {
    Config {
        batch_window_ms: 60_000,
        triage: false,
        resolve_conflicts: false,
        ..Config::default()
    }
}

fn ready(pr: u64, head: &str) -> PrFacts {
    PrFacts {
        pr: PrNumber(pr),
        head: Sha::new(head),
        requested_at: pr,
        blocked: None,
    }
}

#[test]
fn passes_take_prs_from_ready_to_merged() {
    let github = FakeHost::default();
    github
        .branches
        .borrow_mut()
        .insert(TARGET.into(), Sha::new("trunk0"));
    *github.prs.borrow_mut() = vec![ready(1, "h1"), ready(2, "h2")];
    let time = Cell::new(0);
    let clock = || time.get();
    let ports = Ports {
        forge: &github,
        ci: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };

    // The first pass queues both PRs; the batch waits for its window.
    let (state, _) = pass(&ports, &branches(), config(), Vec::new()).unwrap();
    assert!(github.started_ci.borrow().is_empty());
    assert_eq!(state.queue.len(), 2);

    time.set(60_000);
    let (state, report) = pass(&ports, &branches(), config(), Vec::new()).unwrap();
    let tip = Sha::new("trunk0+h1+h2");
    assert_eq!(
        github.published.borrow().last(),
        Some(&mtctl::status::render(&state, &branches(), 60_000))
    );
    assert_eq!(
        report.view,
        mtctl::status::render(&state, &branches(), 60_000)
    );
    assert!(report.view.contains("| 1 | testing for <1m | #1, #2 |"));
    assert_eq!(*github.started_ci.borrow(), vec![(BatchId(1), tip.clone())]);
    assert_eq!(state.stack.len(), 1);

    *github.ci.borrow_mut() = vec![CiReport {
        batch: BatchId(1),
        tip: tip.clone(),
        outcome: CiOutcome::Green,
    }];
    let (state, _) = pass(&ports, &branches(), config(), Vec::new()).unwrap();
    assert_eq!(github.branches.borrow()[TARGET], tip);
    assert_eq!(state.target, tip);
    assert!(state.stack.is_empty());
    assert!(!github.branches.borrow().contains_key("merge-train/batch-1"));
    let merged: Vec<PrNumber> = github
        .notices
        .borrow()
        .iter()
        .filter(|(_, notice)| matches!(notice, Notice::Merged { .. }))
        .map(|(pr, _)| *pr)
        .collect();
    assert_eq!(merged, vec![PrNumber(1), PrNumber(2)]);

    // The forge sees the PRs merged now, so they no longer ask for the train.
    github.prs.borrow_mut().clear();
    let (state, report) = pass(&ports, &branches(), config(), Vec::new()).unwrap();
    assert!(state.queue.is_empty() && state.stack.is_empty());
    assert!(report.warnings.is_empty());
}

#[test]
fn a_landing_beaten_by_a_foreign_push_rebuilds_on_the_new_target() {
    let github = FakeHost::default();
    github
        .branches
        .borrow_mut()
        .insert(TARGET.into(), Sha::new("trunk0"));
    *github.prs.borrow_mut() = vec![ready(1, "h1")];
    let time = Cell::new(0);
    let clock = || time.get();
    let ports = Ports {
        forge: &github,
        ci: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };
    pass(&ports, &branches(), config(), Vec::new()).unwrap();
    time.set(60_000);
    pass(&ports, &branches(), config(), Vec::new()).unwrap();

    // CI goes green, but someone pushes a hotfix to the target branch in the same moment.
    *github.ci.borrow_mut() = vec![CiReport {
        batch: BatchId(1),
        tip: Sha::new("trunk0+h1"),
        outcome: CiOutcome::Green,
    }];
    let (state, _) = {
        // The snapshot still shows trunk0; the move then loses the race.
        let racing = RacingVcs { inner: &github };
        let ports = Ports {
            vcs: &racing,
            ..ports
        };
        pass(&ports, &branches(), config(), Vec::new()).unwrap()
    };
    assert_eq!(state.target, Sha::new("hotfix"));
    assert_eq!(github.branches.borrow()[TARGET], Sha::new("hotfix"));
    assert_eq!(state.stack.len(), 1);
    assert_eq!(state.stack[0].base, Sha::new("hotfix"));
}

/// Moves the target branch to `hotfix` just before the engine's landing push.
struct RacingVcs<'a> {
    inner: &'a FakeHost,
}

impl Vcs for RacingVcs<'_> {
    fn build_batch(
        &self,
        batch: BatchId,
        base: &Sha,
        target: &Sha,
        prs: &[BatchPr],
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<BuildOutcome> {
        self.inner.build_batch(batch, base, target, prs, resolver)
    }

    fn move_branch(&self, branch: &str, from: &Sha, to: &Sha) -> Result<MoveOutcome> {
        self.inner
            .branches
            .borrow_mut()
            .insert(TARGET.into(), Sha::new("hotfix"));
        self.inner.move_branch(branch, from, to)
    }

    fn delete_batch_branch(&self, batch: BatchId) -> Result<()> {
        self.inner.delete_batch_branch(batch)
    }

    fn branch_head(&self, branch: &str) -> Result<Option<Sha>> {
        self.inner.branch_head(branch)
    }
}

#[test]
fn blocked_prs_are_explained_and_never_queued() {
    let github = FakeHost::default();
    github
        .branches
        .borrow_mut()
        .insert(TARGET.into(), Sha::new("trunk0"));
    *github.prs.borrow_mut() = vec![
        PrFacts {
            blocked: Some(Blocker::Protected),
            ..ready(1, "h1")
        },
        PrFacts {
            blocked: Some(Blocker::ChecksPending),
            ..ready(2, "h2")
        },
    ];
    let clock = || 0;
    let ports = Ports {
        forge: &github,
        ci: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };

    let (state, report) = pass(&ports, &branches(), config(), Vec::new()).unwrap();

    assert!(state.queue.is_empty());
    assert!(report.warnings.is_empty());
    assert!(github.notices.borrow().is_empty());
    assert_eq!(
        *github.explained.borrow(),
        vec![
            (PrNumber(1), Sha::new("h1"), Blocker::Protected),
            (PrNumber(2), Sha::new("h2"), Blocker::ChecksPending),
        ]
    );
}

/// Sleeps by moving the fake clock forward.
struct FakeSleeper<'a> {
    time: &'a Cell<u64>,
    slept: RefCell<Vec<u64>>,
}

impl Sleeper for FakeSleeper<'_> {
    fn sleep(&self, milliseconds: u64) {
        self.slept.borrow_mut().push(milliseconds);
        self.time.set(self.time.get() + milliseconds);
    }
}

/// Lingers for `budget_ms` and returns the final state and how many passes
/// ran.
fn linger(
    ports: &Ports<'_>,
    sleeper: &FakeSleeper<'_>,
    config: Config,
    commands: Vec<Event>,
    budget_ms: u64,
) -> (State, usize) {
    let mut passes = 0;
    let state = pass_and_linger(
        ports,
        sleeper,
        &branches(),
        config,
        commands,
        budget_ms,
        &mut |progress| {
            if let Progress::Passed { .. } = progress {
                passes += 1;
            }
            Ok(())
        },
    )
    .unwrap();
    (state, passes)
}

fn one_ready_pr() -> FakeHost {
    let github = FakeHost::default();
    github
        .branches
        .borrow_mut()
        .insert(TARGET.into(), Sha::new("trunk0"));
    *github.prs.borrow_mut() = vec![ready(1, "h1")];
    github
}

#[test]
fn a_lingering_run_wakes_to_close_the_batch_window() {
    let github = one_ready_pr();
    let time = Cell::new(0);
    let clock = || time.get();
    let ports = Ports {
        forge: &github,
        ci: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };
    let sleeper = FakeSleeper {
        time: &time,
        slept: RefCell::default(),
    };

    let (state, passes) = linger(&ports, &sleeper, config(), Vec::new(), 10 * 60_000);

    // One wait for the window; the CI timeout is hours away.
    assert_eq!(*sleeper.slept.borrow(), vec![60_000 + LINGER_MARGIN_MS]);
    assert_eq!(passes, 2);
    assert_eq!(
        *github.started_ci.borrow(),
        vec![(BatchId(1), Sha::new("trunk0+h1"))]
    );
    assert!(state.queue.is_empty());
}

#[test]
fn a_deadline_beyond_the_budget_is_left_to_the_next_run() {
    let github = one_ready_pr();
    let time = Cell::new(0);
    let clock = || time.get();
    let ports = Ports {
        forge: &github,
        ci: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };
    let sleeper = FakeSleeper {
        time: &time,
        slept: RefCell::default(),
    };

    let (state, passes) = linger(&ports, &sleeper, config(), Vec::new(), 60_000);

    assert!(sleeper.slept.borrow().is_empty());
    assert_eq!(passes, 1);
    assert_eq!(state.queue.len(), 1);
    assert!(github.started_ci.borrow().is_empty());
}

#[test]
fn lingering_stops_when_the_budget_is_spent() {
    let github = one_ready_pr();
    let time = Cell::new(0);
    let clock = || time.get();
    let ports = Ports {
        forge: &github,
        ci: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };
    let sleeper = FakeSleeper {
        time: &time,
        slept: RefCell::default(),
    };
    // The batch starts CI at 62s and times out at 182s: two minutes after
    // the second pass, but past three minutes from the start.
    let config = Config {
        ci_timeout_ms: 2 * 60_000,
        ..config()
    };

    let (state, passes) = linger(&ports, &sleeper, config, Vec::new(), 3 * 60_000);

    assert_eq!(*sleeper.slept.borrow(), vec![60_000 + LINGER_MARGIN_MS]);
    assert_eq!(passes, 2);
    assert_eq!(state.stack.len(), 1);
}

#[test]
fn a_deadline_that_changes_nothing_is_not_waited_for_again() {
    let github = one_ready_pr();
    let time = Cell::new(0);
    let clock = || time.get();
    let ports = Ports {
        forge: &github,
        ci: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };
    let sleeper = FakeSleeper {
        time: &time,
        slept: RefCell::default(),
    };

    // Paused, the window closes without cutting a batch and stays closed.
    let (state, passes) = linger(&ports, &sleeper, config(), vec![Event::Pause], 10 * 60_000);

    assert_eq!(*sleeper.slept.borrow(), vec![60_000 + LINGER_MARGIN_MS]);
    assert_eq!(passes, 2);
    assert_eq!(state.queue.len(), 1);
    assert!(github.started_ci.borrow().is_empty());
}
