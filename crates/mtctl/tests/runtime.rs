//! The runtime against in-memory ports: two passes take two PRs from ready
//! to merged, and a landing that loses the race to a foreign push rebuilds.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use anyhow::Result;
use merge_train_core::{
    BatchId, BatchPr, Blocker, CiOutcome, CiReport, Config, EjectReason, Notice, PrFacts, PrNumber,
    Sha, Snapshot, State,
};
use mtctl::ports::{
    BuildOutcome, ConflictResolver, Forge, JournalEntry, MoveOutcome, StateStore, StoreVersion, Vcs,
};
use mtctl::runtime::{Ports, pass};

#[derive(Default)]
struct FakeGitHub {
    prs: RefCell<Vec<PrFacts>>,
    ci: RefCell<Vec<CiReport>>,
    started_ci: RefCell<Vec<(BatchId, Sha)>>,
    notices: RefCell<Vec<(PrNumber, Notice)>>,
    explained: RefCell<Vec<(PrNumber, Sha, Blocker)>>,
    published: RefCell<Vec<String>>,
    branches: RefCell<BTreeMap<String, Sha>>,
    saved: RefCell<Option<(State, usize)>>,
}

impl Forge for FakeGitHub {
    fn snapshot(&self, _state: &State) -> Result<Snapshot> {
        Ok(Snapshot {
            dev: self.branches.borrow().get("dev").cloned(),
            prs: self.prs.borrow().clone(),
            ci: self.ci.borrow().clone(),
            release_ci: None,
        })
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

    fn start_ci(&self, batch: BatchId, tip: &Sha) -> Result<()> {
        self.started_ci.borrow_mut().push((batch, tip.clone()));
        Ok(())
    }

    fn cancel_ci(&self, _batch: BatchId) -> Result<()> {
        Ok(())
    }

    fn start_release_ci(&self, _sha: &Sha) -> Result<()> {
        Ok(())
    }

    fn publish_status(&self, view: &str) -> Result<()> {
        self.published.borrow_mut().push(view.to_owned());
        Ok(())
    }
}

impl Vcs for FakeGitHub {
    fn build_batch(
        &self,
        batch: BatchId,
        base: &Sha,
        _dev: &Sha,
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

impl StateStore for FakeGitHub {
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
        labeled_at: pr,
        blocked: None,
    }
}

#[test]
fn passes_take_prs_from_ready_to_merged() {
    let github = FakeGitHub::default();
    github
        .branches
        .borrow_mut()
        .insert("dev".into(), Sha::new("dev0"));
    *github.prs.borrow_mut() = vec![ready(1, "h1"), ready(2, "h2")];
    let time = Cell::new(0);
    let clock = || time.get();
    let ports = Ports {
        forge: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };

    // The first pass queues both PRs; the batch waits for its window.
    let (state, _) = pass(&ports, config(), Vec::new()).unwrap();
    assert!(github.started_ci.borrow().is_empty());
    assert_eq!(state.queue.len(), 2);

    time.set(60_000);
    let (state, report) = pass(&ports, config(), Vec::new()).unwrap();
    let tip = Sha::new("dev0+h1+h2");
    assert_eq!(
        github.published.borrow().last(),
        Some(&mtctl::status::render(&state, 60_000))
    );
    assert_eq!(report.view, mtctl::status::render(&state, 60_000));
    assert!(report.view.contains("| 1 | testing for <1m | #1, #2 |"));
    assert_eq!(*github.started_ci.borrow(), vec![(BatchId(1), tip.clone())]);
    assert_eq!(state.stack.len(), 1);

    *github.ci.borrow_mut() = vec![CiReport {
        batch: BatchId(1),
        tip: tip.clone(),
        outcome: CiOutcome::Green,
    }];
    let (state, _) = pass(&ports, config(), Vec::new()).unwrap();
    assert_eq!(github.branches.borrow()["dev"], tip);
    assert_eq!(state.dev, tip);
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

    // The PRs are merged on GitHub now, so they no longer carry the label.
    github.prs.borrow_mut().clear();
    let (state, report) = pass(&ports, config(), Vec::new()).unwrap();
    assert!(state.queue.is_empty() && state.stack.is_empty());
    assert!(report.warnings.is_empty());
}

#[test]
fn a_landing_beaten_by_a_foreign_push_rebuilds_on_the_new_dev() {
    let github = FakeGitHub::default();
    github
        .branches
        .borrow_mut()
        .insert("dev".into(), Sha::new("dev0"));
    *github.prs.borrow_mut() = vec![ready(1, "h1")];
    let time = Cell::new(0);
    let clock = || time.get();
    let ports = Ports {
        forge: &github,
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };
    pass(&ports, config(), Vec::new()).unwrap();
    time.set(60_000);
    pass(&ports, config(), Vec::new()).unwrap();

    // CI goes green, but someone pushes a hotfix to dev in the same moment.
    *github.ci.borrow_mut() = vec![CiReport {
        batch: BatchId(1),
        tip: Sha::new("dev0+h1"),
        outcome: CiOutcome::Green,
    }];
    let (state, _) = {
        // The snapshot still shows dev0; the move then loses the race.
        let racing = RacingVcs { inner: &github };
        let ports = Ports {
            vcs: &racing,
            ..ports
        };
        pass(&ports, config(), Vec::new()).unwrap()
    };
    assert_eq!(state.dev, Sha::new("hotfix"));
    assert_eq!(github.branches.borrow()["dev"], Sha::new("hotfix"));
    assert_eq!(state.stack.len(), 1);
    assert_eq!(state.stack[0].base, Sha::new("hotfix"));
}

/// Moves dev to `hotfix` just before the engine's landing push.
struct RacingVcs<'a> {
    inner: &'a FakeGitHub,
}

impl Vcs for RacingVcs<'_> {
    fn build_batch(
        &self,
        batch: BatchId,
        base: &Sha,
        dev: &Sha,
        prs: &[BatchPr],
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<BuildOutcome> {
        self.inner.build_batch(batch, base, dev, prs, resolver)
    }

    fn move_branch(&self, branch: &str, from: &Sha, to: &Sha) -> Result<MoveOutcome> {
        self.inner
            .branches
            .borrow_mut()
            .insert("dev".into(), Sha::new("hotfix"));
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
    let github = FakeGitHub::default();
    github
        .branches
        .borrow_mut()
        .insert("dev".to_owned(), Sha::new("dev0"));
    *github.prs.borrow_mut() = vec![
        PrFacts {
            blocked: Some(Blocker::ChangesWorkflows),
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
        vcs: &github,
        store: &github,
        resolver: None,
        triage: None,
        clock: &clock,
    };

    let (state, report) = pass(&ports, config(), Vec::new()).unwrap();

    assert!(state.queue.is_empty());
    assert!(report.warnings.is_empty());
    assert!(github.notices.borrow().is_empty());
    assert_eq!(
        *github.explained.borrow(),
        vec![
            (PrNumber(1), Sha::new("h1"), Blocker::ChangesWorkflows),
            (PrNumber(2), Sha::new("h2"), Blocker::ChecksPending),
        ]
    );
}
