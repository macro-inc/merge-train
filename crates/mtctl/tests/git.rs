//! `mtctl::git::Git` against a real bare repository standing in for GitHub.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::Result;
use merge_train_core::{BatchId, BatchPr, Config, ConflictCause, Event, PrNumber, Sha, State};
use mtctl::git::Git;
use mtctl::ports::{
    BuildOutcome, Conflict, ConflictResolver, JournalEntry, MoveOutcome, StateStore, StoreVersion,
    Vcs,
};
use mtctl::settings::GitSettings;
use tempfile::TempDir;

fn git(directory: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {} failed: {}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_owned()
}

fn git_succeeds(directory: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(directory)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("run git")
        .status
        .success()
}

struct Fixture {
    _temporary: TempDir,
    origin: PathBuf,
    /// Plays the developers and GitHub: pushes PR heads and racing commits.
    seed: PathBuf,
    work: PathBuf,
    root: Sha,
    base: Sha,
}

impl Fixture {
    fn new() -> Self {
        let temporary = TempDir::new().expect("tempdir");
        let origin = temporary.path().join("origin.git");
        let seed = temporary.path().join("seed");
        let work = temporary.path().join("work");
        git(temporary.path(), &["init", "-q", "--bare", "origin.git"]);
        git(
            &origin,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        let origin_url = format!("file://{}", origin.display());

        git(temporary.path(), &["init", "-q", "-b", "dev", "seed"]);
        git(&seed, &["remote", "add", "origin", &origin_url]);
        std::fs::write(seed.join("a.txt"), "one\ntwo\nthree\n").expect("write");
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "root"]);
        let root = Sha::new(git(&seed, &["rev-parse", "HEAD"]));
        std::fs::write(seed.join("b.txt"), "bee\n").expect("write");
        std::fs::write(seed.join("c.txt"), "sea\n").expect("write");
        git(&seed, &["add", "."]);
        git(&seed, &["commit", "-q", "-m", "base"]);
        let base = Sha::new(git(&seed, &["rev-parse", "HEAD"]));
        git(
            &seed,
            &["push", "-q", "origin", "dev", "dev:refs/heads/main"],
        );

        git(
            temporary.path(),
            &["clone", "-q", "-b", "dev", &origin_url, "work"],
        );
        Self {
            _temporary: temporary,
            origin,
            seed,
            work,
            root,
            base,
        }
    }

    fn git(&self) -> Git {
        Git::new(self.work.clone(), GitSettings::default())
    }

    /// Commits `content` to `file` on top of `parent` and pushes it to
    /// `reference` on origin, so the work clone does not have it yet.
    fn commit(&self, parent: &Sha, file: &str, content: &str, reference: &str) -> Sha {
        git(&self.seed, &["checkout", "-q", "--detach", &parent.0]);
        std::fs::write(self.seed.join(file), content).expect("write");
        git(&self.seed, &["add", "."]);
        git(
            &self.seed,
            &["commit", "-q", "-m", &format!("change {file}")],
        );
        let sha = Sha::new(git(&self.seed, &["rev-parse", "HEAD"]));
        git(
            &self.seed,
            &[
                "push",
                "-q",
                "--force",
                "origin",
                &format!("HEAD:{reference}"),
            ],
        );
        sha
    }

    fn pr(&self, number: u64, file: &str, content: &str) -> BatchPr {
        let head = self.commit(
            &self.base,
            file,
            content,
            &format!("refs/pull/{number}/head"),
        );
        BatchPr {
            pr: PrNumber(number),
            head,
        }
    }

    fn remote_ref(&self, reference: &str) -> Option<Sha> {
        let output = git(
            &self.origin,
            &["for-each-ref", "--format=%(objectname)", reference],
        );
        (!output.is_empty()).then(|| Sha::new(output))
    }

    fn origin_file(&self, revision: &str, file: &str) -> String {
        git(&self.origin, &["show", &format!("{revision}:{file}")])
    }

    fn assert_no_leftover_worktrees(&self) {
        let listing = git(&self.work, &["worktree", "list", "--porcelain"]);
        assert_eq!(listing.matches("worktree ").count(), 1, "{listing}");
    }
}

struct FnResolver<Resolve>(Resolve);

impl<Resolve: Fn(&Conflict<'_>) -> Result<bool>> ConflictResolver for FnResolver<Resolve> {
    fn resolve(&self, conflict: &Conflict<'_>) -> Result<bool> {
        (self.0)(conflict)
    }
}

/// Two PRs that both rewrite the first line of a.txt.
fn conflicting_prs(fixture: &Fixture) -> Vec<BatchPr> {
    vec![
        fixture.pr(1, "a.txt", "ONE\ntwo\nthree\n"),
        fixture.pr(2, "a.txt", "uno\ntwo\nthree\n"),
    ]
}

#[test]
fn builds_a_clean_two_pr_batch() {
    let fixture = Fixture::new();
    let prs = vec![
        fixture.pr(1, "a.txt", "one\ntwo\nTHREE\n"),
        fixture.pr(2, "b.txt", "buzz\n"),
    ];

    let outcome = fixture
        .git()
        .build_batch(BatchId(7), &fixture.base, &fixture.base, &prs, None)
        .expect("build");

    let BuildOutcome::Built { tip } = outcome else {
        panic!("expected Built, got {outcome:?}");
    };
    assert_eq!(
        fixture.remote_ref("refs/heads/merge-train/batch-7"),
        Some(tip.clone())
    );
    for batch_pr in &prs {
        assert!(git_succeeds(
            &fixture.origin,
            &["merge-base", "--is-ancestor", &batch_pr.head.0, &tip.0]
        ));
    }
    let merges = git(
        &fixture.origin,
        &[
            "log",
            "--merges",
            "--format=%s|%an|%ce",
            &format!("{}..{}", fixture.base, tip),
        ],
    );
    assert_eq!(
        merges,
        "Merge #2 into merge train batch 7|merge-train|merge-train@users.noreply.github.com\n\
         Merge #1 into merge train batch 7|merge-train|merge-train@users.noreply.github.com"
    );
    assert_eq!(
        git(&fixture.origin, &["rev-parse", &format!("{tip}^1^1")]),
        fixture.base.0
    );
    assert_eq!(fixture.origin_file(&tip.0, "b.txt"), "buzz");
    fixture.assert_no_leftover_worktrees();
    assert_eq!(git(&fixture.work, &["status", "--porcelain"]), "");
}

#[test]
fn reports_a_conflict_without_a_resolver_and_leaves_the_batch_branch_alone() {
    let fixture = Fixture::new();
    git(
        &fixture.seed,
        &[
            "push",
            "-q",
            "origin",
            &format!("{}:refs/heads/merge-train/batch-3", fixture.root),
        ],
    );
    let prs = conflicting_prs(&fixture);

    let outcome = fixture
        .git()
        .build_batch(BatchId(3), &fixture.base, &fixture.base, &prs, None)
        .expect("build");

    assert_eq!(
        outcome,
        BuildOutcome::Conflict {
            pr: PrNumber(2),
            cause: ConflictCause::EarlierInBatch {
                prs: vec![PrNumber(1)]
            }
        }
    );
    assert_eq!(
        fixture.remote_ref("refs/heads/merge-train/batch-3"),
        Some(fixture.root.clone())
    );
    fixture.assert_no_leftover_worktrees();
}

#[test]
fn names_only_the_earlier_prs_that_touch_a_conflicted_file() {
    let fixture = Fixture::new();
    let prs = vec![
        fixture.pr(1, "a.txt", "ONE\ntwo\nthree\n"),
        fixture.pr(2, "b.txt", "buzz\n"),
        fixture.pr(3, "a.txt", "uno\ntwo\nthree\n"),
    ];

    let outcome = fixture
        .git()
        .build_batch(BatchId(9), &fixture.base, &fixture.base, &prs, None)
        .expect("build");

    assert_eq!(
        outcome,
        BuildOutcome::Conflict {
            pr: PrNumber(3),
            cause: ConflictCause::EarlierInBatch {
                prs: vec![PrNumber(1)]
            }
        }
    );
    fixture.assert_no_leftover_worktrees();
}

#[test]
fn a_pr_that_does_not_merge_onto_dev_conflicts_with_dev() {
    let fixture = Fixture::new();
    let dev = fixture.commit(
        &fixture.base,
        "a.txt",
        "EINS\ntwo\nthree\n",
        "refs/heads/dev",
    );
    let prs = vec![
        fixture.pr(1, "b.txt", "buzz\n"),
        fixture.pr(2, "a.txt", "uno\ntwo\nthree\n"),
    ];

    let outcome = fixture
        .git()
        .build_batch(BatchId(10), &dev, &dev, &prs, None)
        .expect("build");

    assert_eq!(
        outcome,
        BuildOutcome::Conflict {
            pr: PrNumber(2),
            cause: ConflictCause::Target
        }
    );
}

#[test]
fn a_pr_that_merges_onto_dev_but_not_onto_the_batch_below_blames_that_batch() {
    let fixture = Fixture::new();
    let below = fixture.commit(
        &fixture.base,
        "a.txt",
        "EINS\ntwo\nthree\n",
        "refs/heads/merge-train/batch-10",
    );
    let prs = vec![fixture.pr(2, "a.txt", "uno\ntwo\nthree\n")];

    let outcome = fixture
        .git()
        .build_batch(BatchId(11), &below, &fixture.base, &prs, None)
        .expect("build");

    assert_eq!(
        outcome,
        BuildOutcome::Conflict {
            pr: PrNumber(2),
            cause: ConflictCause::BatchesBelow
        }
    );
}

#[test]
fn commits_a_valid_resolution() {
    let fixture = Fixture::new();
    let prs = conflicting_prs(&fixture);
    let resolver = FnResolver(|conflict: &Conflict<'_>| {
        assert_eq!(conflict.pr, PrNumber(2));
        assert_eq!(conflict.files, ["a.txt".to_owned()]);
        std::fs::write(conflict.workdir.join("a.txt"), "ONE uno\ntwo\nthree\n")?;
        Ok(true)
    });

    let outcome = fixture
        .git()
        .build_batch(
            BatchId(4),
            &fixture.base,
            &fixture.base,
            &prs,
            Some(&resolver),
        )
        .expect("build");

    let BuildOutcome::Built { tip } = outcome else {
        panic!("expected Built, got {outcome:?}");
    };
    assert_eq!(fixture.origin_file(&tip.0, "a.txt"), "ONE uno\ntwo\nthree");
    assert_eq!(
        git(&fixture.origin, &["log", "-1", "--format=%s|%P", &tip.0])
            .split('|')
            .next(),
        Some("Merge #2 into merge train batch 4")
    );
    assert!(git_succeeds(
        &fixture.origin,
        &["merge-base", "--is-ancestor", &prs[1].head.0, &tip.0]
    ));
    fixture.assert_no_leftover_worktrees();
}

#[test]
fn refuses_a_resolution_that_leaves_conflict_markers() {
    let fixture = Fixture::new();
    let prs = conflicting_prs(&fixture);
    let resolver = FnResolver(|_: &Conflict<'_>| Ok(true));

    let outcome = fixture
        .git()
        .build_batch(
            BatchId(5),
            &fixture.base,
            &fixture.base,
            &prs,
            Some(&resolver),
        )
        .expect("build");

    assert_eq!(
        outcome,
        BuildOutcome::Conflict {
            pr: PrNumber(2),
            cause: ConflictCause::EarlierInBatch {
                prs: vec![PrNumber(1)]
            }
        }
    );
    assert_eq!(fixture.remote_ref("refs/heads/merge-train/batch-5"), None);
    fixture.assert_no_leftover_worktrees();
}

#[test]
fn refuses_a_resolution_that_edits_other_files() {
    let fixture = Fixture::new();
    let prs = conflicting_prs(&fixture);
    let resolver = FnResolver(|conflict: &Conflict<'_>| {
        std::fs::write(conflict.workdir.join("a.txt"), "ONE uno\ntwo\nthree\n")?;
        std::fs::write(conflict.workdir.join("c.txt"), "sneaky\n")?;
        Ok(true)
    });

    let outcome = fixture
        .git()
        .build_batch(
            BatchId(6),
            &fixture.base,
            &fixture.base,
            &prs,
            Some(&resolver),
        )
        .expect("build");

    assert_eq!(
        outcome,
        BuildOutcome::Conflict {
            pr: PrNumber(2),
            cause: ConflictCause::EarlierInBatch {
                prs: vec![PrNumber(1)]
            }
        }
    );
    assert_eq!(fixture.remote_ref("refs/heads/merge-train/batch-6"), None);
    fixture.assert_no_leftover_worktrees();
}

#[test]
fn refuses_a_resolver_that_gives_up_or_fails() {
    let fixture = Fixture::new();
    let prs = conflicting_prs(&fixture);
    let gives_up = FnResolver(|_: &Conflict<'_>| Ok(false));
    let fails = FnResolver(|_: &Conflict<'_>| anyhow::bail!("model unavailable"));

    for resolver in [&gives_up as &dyn ConflictResolver, &fails] {
        let outcome = fixture
            .git()
            .build_batch(
                BatchId(8),
                &fixture.base,
                &fixture.base,
                &prs,
                Some(resolver),
            )
            .expect("build");
        assert_eq!(
            outcome,
            BuildOutcome::Conflict {
                pr: PrNumber(2),
                cause: ConflictCause::EarlierInBatch {
                    prs: vec![PrNumber(1)]
                }
            }
        );
    }
    fixture.assert_no_leftover_worktrees();
}

#[test]
fn moves_a_branch_forward_and_repeats_idempotently() {
    let fixture = Fixture::new();
    let tip = fixture.commit(
        &fixture.base,
        "b.txt",
        "landed\n",
        "refs/heads/merge-train/batch-1",
    );
    let vcs = fixture.git();

    assert_eq!(
        vcs.move_branch("dev", &fixture.base, &tip).expect("move"),
        MoveOutcome::Moved
    );
    assert_eq!(fixture.remote_ref("refs/heads/dev"), Some(tip.clone()));
    assert_eq!(
        vcs.move_branch("dev", &fixture.base, &tip).expect("move"),
        MoveOutcome::Moved
    );
    assert_eq!(vcs.branch_head("dev").expect("head"), Some(tip));
}

#[test]
fn rejects_a_move_when_someone_else_moved_the_branch() {
    let fixture = Fixture::new();
    let tip = fixture.commit(
        &fixture.base,
        "b.txt",
        "landed\n",
        "refs/heads/merge-train/batch-1",
    );
    let racing = fixture.commit(&fixture.base, "c.txt", "pushed by hand\n", "refs/heads/dev");

    let outcome = fixture
        .git()
        .move_branch("dev", &fixture.base, &tip)
        .expect("move");

    assert_eq!(
        outcome,
        MoveOutcome::Rejected {
            current: racing.clone()
        }
    );
    assert_eq!(fixture.remote_ref("refs/heads/dev"), Some(racing));
}

#[test]
fn rejects_a_move_that_is_not_a_fast_forward() {
    let fixture = Fixture::new();
    let sideways = fixture.commit(
        &fixture.root,
        "b.txt",
        "elsewhere\n",
        "refs/heads/merge-train/batch-1",
    );

    let outcome = fixture
        .git()
        .move_branch("dev", &fixture.base, &sideways)
        .expect("move");

    assert_eq!(
        outcome,
        MoveOutcome::Rejected {
            current: fixture.base.clone()
        }
    );
    assert_eq!(
        fixture.remote_ref("refs/heads/dev"),
        Some(fixture.base.clone())
    );
}

#[test]
fn deletes_batch_branches_and_tolerates_missing_ones() {
    let fixture = Fixture::new();
    git(
        &fixture.seed,
        &[
            "push",
            "-q",
            "origin",
            &format!("{}:refs/heads/merge-train/batch-2", fixture.base),
        ],
    );
    let vcs = fixture.git();

    vcs.delete_batch_branch(BatchId(2)).expect("delete");
    assert_eq!(fixture.remote_ref("refs/heads/merge-train/batch-2"), None);
    vcs.delete_batch_branch(BatchId(2)).expect("delete again");
    vcs.delete_batch_branch(BatchId(99))
        .expect("delete never created");
}

#[test]
fn reads_branch_heads() {
    let fixture = Fixture::new();
    let vcs = fixture.git();
    assert_eq!(
        vcs.branch_head("dev").expect("head"),
        Some(fixture.base.clone())
    );
    assert_eq!(vcs.branch_head("missing").expect("head"), None);
}

fn journal_entry(now: u64) -> JournalEntry {
    JournalEntry {
        now,
        event: Event::Tick,
        effects: Vec::new(),
        ignored: None,
    }
}

#[test]
fn stores_state_and_appends_the_journal() {
    let fixture = Fixture::new();
    let store = fixture.git();
    assert!(store.load().expect("load").is_none());

    let mut state = State::new(fixture.base.clone(), Config::default());
    store
        .save(&state, &[journal_entry(1)], &StoreVersion(None))
        .expect("first save");
    let (loaded, first_version) = store.load().expect("load").expect("state");
    assert_eq!(loaded, state);
    assert_eq!(
        first_version.0,
        fixture.remote_ref("refs/heads/merge-train/state")
    );

    state.paused = true;
    store
        .save(
            &state,
            &[journal_entry(2), journal_entry(3)],
            &first_version,
        )
        .expect("second save");
    let (loaded, second_version) = store.load().expect("load").expect("state");
    assert_eq!(loaded, state);
    assert_ne!(second_version, first_version);

    let journal = fixture.origin_file("merge-train/state", "journal.jsonl");
    let times: Vec<u64> = journal
        .lines()
        .map(|line| {
            serde_json::from_str::<JournalEntry>(line)
                .expect("entry")
                .now
        })
        .collect();
    assert_eq!(times, [1, 2, 3]);
    let parent = git(&fixture.origin, &["rev-parse", "merge-train/state^"]);
    assert_eq!(Some(Sha::new(parent)), first_version.0);
    assert_eq!(
        git(
            &fixture.origin,
            &["ls-tree", "--name-only", "merge-train/state"]
        ),
        "journal.jsonl\nstate.json"
    );
    // The store never touches the working checkout.
    assert_eq!(git(&fixture.work, &["status", "--porcelain"]), "");
}

#[test]
fn refuses_a_save_from_a_stale_version() {
    let fixture = Fixture::new();
    let store = fixture.git();
    let state = State::new(fixture.base.clone(), Config::default());
    store
        .save(&state, &[], &StoreVersion(None))
        .expect("first save");
    let (_, first_version) = store.load().expect("load").expect("state");
    store
        .save(&state, &[journal_entry(1)], &first_version)
        .expect("second save");
    let winner = fixture.remote_ref("refs/heads/merge-train/state");

    let error = store
        .save(&state, &[journal_entry(2)], &first_version)
        .expect_err("stale save must fail");
    assert!(format!("{error:#}").contains("git push"), "{error:#}");
    store
        .save(&state, &[], &StoreVersion(None))
        .expect_err("creating over existing state must fail");
    assert_eq!(fixture.remote_ref("refs/heads/merge-train/state"), winner);
}

#[test]
fn keeps_only_the_newest_journal_lines() {
    let fixture = Fixture::new();
    let store = fixture.git();
    let state = State::new(fixture.base.clone(), Config::default());
    let entries: Vec<JournalEntry> = (0..5003).map(journal_entry).collect();
    store
        .save(&state, &entries, &StoreVersion(None))
        .expect("save");

    let journal = fixture.origin_file("merge-train/state", "journal.jsonl");
    let lines: Vec<&str> = journal.lines().collect();
    assert_eq!(lines.len(), 5000);
    assert_eq!(
        serde_json::from_str::<JournalEntry>(lines[0])
            .expect("entry")
            .now,
        3
    );
}
