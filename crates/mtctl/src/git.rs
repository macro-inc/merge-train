//! [`Vcs`] and [`StateStore`] by shelling out to `git` against one remote.
//! Plain git only, so they work with any host.
//!
//! Batches are built in a temporary detached worktree, so the main checkout
//! is never disturbed. The engine's state lives on the orphan branch
//! `merge-train/state`, written with plumbing and pushed with a lease.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use merge_train_core::{BatchId, BatchPr, ConflictCause, PrNumber, Sha, State};

use crate::ports::{
    BuildOutcome, Conflict, ConflictResolver, JournalEntry, MoveOutcome, StateStore, StoreVersion,
    Vcs, batch_branch,
};
use crate::settings::GitSettings;

const STATE_BRANCH: &str = "merge-train/state";
const STATE_FILE: &str = "state.json";
const JOURNAL_FILE: &str = "journal.jsonl";
const JOURNAL_MAX_LINES: usize = 5000;

/// Settings that keep user or repository config from changing what we
/// build: no hooks, signing, rerere or diff3 markers.
const CONFIG_OVERRIDES: &[&str] = &[
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "commit.gpgSign=false",
    "-c",
    "rerere.enabled=false",
    "-c",
    "merge.conflictStyle=merge",
];

pub struct Git {
    workdir: PathBuf,
    settings: GitSettings,
}

impl Git {
    pub fn new(workdir: PathBuf, settings: GitSettings) -> Self {
        Self { workdir, settings }
    }

    fn exec(&self, directory: &Path, args: &[&str], stdin: Option<&[u8]>) -> Result<Output> {
        let name = &self.settings.user_name;
        let email = &self.settings.user_email;
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(directory)
            .args(CONFIG_OVERRIDES)
            .arg("-c")
            .arg(format!("user.name={name}"))
            .arg("-c")
            .arg(format!("user.email={email}"))
            .args(args)
            .env("GIT_AUTHOR_NAME", name)
            .env("GIT_AUTHOR_EMAIL", email)
            .env("GIT_COMMITTER_NAME", name)
            .env("GIT_COMMITTER_EMAIL", email)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("LC_ALL", "C")
            .stdin(if stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command
            .spawn()
            .with_context(|| format!("run git {}", args.join(" ")))?;
        if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
            pipe.write_all(input)
                .with_context(|| format!("write stdin of git {}", args.join(" ")))?;
        }
        child
            .wait_with_output()
            .with_context(|| format!("wait for git {}", args.join(" ")))
    }

    fn exec_checked(
        &self,
        directory: &Path,
        args: &[&str],
        stdin: Option<&[u8]>,
    ) -> Result<String> {
        let output = self.exec(directory, args, stdin)?;
        if !output.status.success() {
            bail!(describe_failure(args, &output));
        }
        String::from_utf8(output.stdout)
            .with_context(|| format!("git {} printed non-UTF-8", args.join(" ")))
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        self.exec_checked(&self.workdir, args, None)
    }

    /// Makes `sha` available locally: fetched by exact SHA, or, for a PR
    /// head, through the host's PR ref (`pr_ref`) as long as it still points
    /// there.
    fn ensure_commit(&self, sha: &Sha, pr: Option<PrNumber>) -> Result<()> {
        if self.has_commit(sha)? {
            return Ok(());
        }
        let by_sha = self.exec(
            &self.workdir,
            &["fetch", "--no-tags", &self.settings.remote, &sha.0],
            None,
        )?;
        if by_sha.status.success() && self.has_commit(sha)? {
            return Ok(());
        }
        let Some(pr) = pr else {
            bail!(describe_failure(
                &["fetch", "--no-tags", &self.settings.remote, &sha.0],
                &by_sha
            ));
        };
        let pr_ref = self.settings.pr_ref.replace("{}", &pr.0.to_string());
        self.run(&[
            "fetch",
            "--no-tags",
            &self.settings.remote,
            &format!("+{pr_ref}"),
        ])?;
        let fetched = self.run(&["rev-parse", "FETCH_HEAD"])?;
        if fetched.trim() != sha.0 {
            bail!(
                "cannot fetch {sha} for {pr}: fetching by SHA failed ({}) and {pr_ref} is at {}",
                describe_failure(
                    &["fetch", "--no-tags", &self.settings.remote, &sha.0],
                    &by_sha
                ),
                fetched.trim()
            );
        }
        Ok(())
    }

    fn has_commit(&self, sha: &Sha) -> Result<bool> {
        let object = format!("{}^{{commit}}", sha.0);
        Ok(self
            .exec(&self.workdir, &["cat-file", "-e", &object], None)?
            .status
            .success())
    }

    /// Merges and ancestry need full history; an Actions checkout is
    /// shallow unless `fetch-depth: 0`.
    fn ensure_full_history(&self) -> Result<()> {
        if self.run(&["rev-parse", "--is-shallow-repository"])?.trim() == "true" {
            self.run(&["fetch", "--unshallow", "--no-tags", &self.settings.remote])?;
        }
        Ok(())
    }

    fn is_ancestor(&self, ancestor: &Sha, descendant: &Sha) -> Result<bool> {
        let args = ["merge-base", "--is-ancestor", &ancestor.0, &descendant.0];
        let output = self.exec(&self.workdir, &args, None)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!(describe_failure(&args, &output)),
        }
    }

    fn create_worktree(&self, batch: BatchId, base: &Sha) -> Result<Worktree<'_>> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or_default();
        let path = std::env::temp_dir().join(format!(
            "merge-train-batch-{batch}-{}-{nanos}",
            std::process::id()
        ));
        let path_text = path
            .to_str()
            .context("temporary directory path is not UTF-8")?
            .to_owned();
        self.run(&["worktree", "add", "--detach", &path_text, &base.0])?;
        Ok(Worktree { git: self, path })
    }

    /// Merges one PR into the worktree's HEAD. Returns the conflicted files
    /// if it conflicts and no resolver fixed it; the merge is aborted then.
    fn merge_pr(
        &self,
        worktree: &Path,
        batch: BatchId,
        batch_pr: &BatchPr,
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<Option<Vec<String>>> {
        let message = format!("Merge #{} into merge train batch {batch}", batch_pr.pr.0);
        let merge_args = [
            "merge",
            "--no-ff",
            "--no-edit",
            "--no-verify",
            "-m",
            &message,
            &batch_pr.head.0,
        ];
        let merge = self.exec(worktree, &merge_args, None)?;
        if merge.status.success() {
            return Ok(None);
        }
        let conflicted = conflicted_files(self, worktree)?;
        if conflicted.is_empty() {
            let _ = self.exec(worktree, &["merge", "--abort"], None);
            bail!(describe_failure(&merge_args, &merge));
        }
        let resolved = match resolver {
            None => false,
            Some(resolver) => {
                self.try_resolve(worktree, batch_pr.pr, &conflicted, resolver, &message)?
            }
        };
        if resolved {
            return Ok(None);
        }
        self.exec_checked(worktree, &["merge", "--abort"], None)?;
        Ok(Some(conflicted))
    }

    /// What `conflicting` clashes with, given that it did not merge onto
    /// `base` plus `earlier`, conflicting in `conflicted`.
    fn conflict_cause(
        &self,
        base: &Sha,
        target: &Sha,
        earlier: &[BatchPr],
        conflicting: &BatchPr,
        conflicted: &[String],
    ) -> Result<ConflictCause> {
        if !earlier.is_empty() && self.merges_cleanly(base, &conflicting.head)? {
            let mut clashing = Vec::new();
            for earlier_pr in earlier {
                if self.touches_any(base, &earlier_pr.head, conflicted)? {
                    clashing.push(earlier_pr.pr);
                }
            }
            return Ok(ConflictCause::EarlierInBatch { prs: clashing });
        }
        if base != target {
            self.ensure_commit(target, None)?;
            if self.merges_cleanly(target, &conflicting.head)? {
                return Ok(ConflictCause::BatchesBelow);
            }
        }
        Ok(ConflictCause::Target)
    }

    /// Whether `head` merges onto `base` with no other PR in between.
    fn merges_cleanly(&self, base: &Sha, head: &Sha) -> Result<bool> {
        let args = [
            "merge-tree",
            "--write-tree",
            "--no-messages",
            &base.0,
            &head.0,
        ];
        let output = self.exec(&self.workdir, &args, None)?;
        match output.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => bail!(describe_failure(&args, &output)),
        }
    }

    /// Whether `head`'s own changes, since it forked from `base`, touch any
    /// of `files`.
    fn touches_any(&self, base: &Sha, head: &Sha, files: &[String]) -> Result<bool> {
        let range = format!("{}...{}", base.0, head.0);
        let changed = self.run(&["diff", "--name-only", "--no-renames", "-z", &range])?;
        Ok(changed
            .split('\0')
            .any(|path| files.iter().any(|file| file == path)))
    }

    /// Hands the conflict to `resolver`, validates what it left, and commits
    /// the merge. Returns false if the resolution is refused.
    fn try_resolve(
        &self,
        worktree: &Path,
        pr: PrNumber,
        conflicted: &[String],
        resolver: &dyn ConflictResolver,
        message: &str,
    ) -> Result<bool> {
        let conflicted_set: BTreeSet<&str> = conflicted.iter().map(String::as_str).collect();
        let head_before = self.exec_checked(worktree, &["rev-parse", "HEAD"], None)?;
        let untouched_before = untouched_paths_snapshot(self, worktree, &conflicted_set)?;

        let conflict = Conflict {
            workdir: worktree,
            pr,
            files: conflicted,
        };
        match resolver.resolve(&conflict) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(error) => {
                eprintln!("warning: conflict resolver failed on {pr}: {error:#}");
                return Ok(false);
            }
        }

        let still_merging = self
            .exec(
                worktree,
                &["rev-parse", "-q", "--verify", "MERGE_HEAD"],
                None,
            )?
            .status
            .success();
        if !still_merging
            || self.exec_checked(worktree, &["rev-parse", "HEAD"], None)? != head_before
        {
            eprintln!("warning: conflict resolver on {pr} committed or ended the merge itself");
            return Ok(false);
        }
        if untouched_paths_snapshot(self, worktree, &conflicted_set)? != untouched_before {
            eprintln!("warning: conflict resolver on {pr} changed files outside the conflict");
            return Ok(false);
        }
        for file in conflicted {
            if has_conflict_markers(&worktree.join(file))? {
                eprintln!("warning: conflict resolver on {pr} left conflict markers in {file}");
                return Ok(false);
            }
        }

        let mut add_args = vec!["add", "-A", "--"];
        add_args.extend(conflicted.iter().map(String::as_str));
        self.exec_checked(worktree, &add_args, None)?;
        if !conflicted_files(self, worktree)?.is_empty() {
            return Ok(false);
        }
        self.exec_checked(worktree, &["commit", "--no-verify", "-m", message], None)?;
        Ok(true)
    }

    fn read_blob(&self, commit: &Sha, file: &str) -> Result<Option<String>> {
        let listing = self.run(&["ls-tree", "--name-only", &commit.0, "--", file])?;
        if listing.trim().is_empty() {
            return Ok(None);
        }
        Ok(Some(self.run(&["show", &format!("{}:{file}", commit.0)])?))
    }

    fn write_blob(&self, content: &str) -> Result<String> {
        Ok(self
            .exec_checked(
                &self.workdir,
                &["hash-object", "-w", "--stdin"],
                Some(content.as_bytes()),
            )?
            .trim()
            .to_owned())
    }
}

/// A temporary worktree, removed on drop so errors never leave one behind.
struct Worktree<'a> {
    git: &'a Git,
    path: PathBuf,
}

impl Drop for Worktree<'_> {
    fn drop(&mut self) {
        let path = self.path.to_string_lossy().into_owned();
        let removed = self
            .git
            .exec(
                &self.git.workdir,
                &["worktree", "remove", "--force", &path],
                None,
            )
            .map(|output| output.status.success())
            .unwrap_or(false);
        if !removed {
            let _ = std::fs::remove_dir_all(&self.path);
            let _ = self
                .git
                .exec(&self.git.workdir, &["worktree", "prune"], None);
        }
    }
}

impl Vcs for Git {
    fn build_batch(
        &self,
        batch: BatchId,
        base: &Sha,
        target: &Sha,
        prs: &[BatchPr],
        resolver: Option<&dyn ConflictResolver>,
    ) -> Result<BuildOutcome> {
        self.ensure_full_history()?;
        self.ensure_commit(base, None)?;
        for batch_pr in prs {
            self.ensure_commit(&batch_pr.head, Some(batch_pr.pr))?;
        }
        let worktree = self.create_worktree(batch, base)?;
        for (position, batch_pr) in prs.iter().enumerate() {
            let Some(conflicted) = self.merge_pr(&worktree.path, batch, batch_pr, resolver)? else {
                continue;
            };
            let cause =
                self.conflict_cause(base, target, &prs[..position], batch_pr, &conflicted)?;
            return Ok(BuildOutcome::Conflict {
                pr: batch_pr.pr,
                cause,
            });
        }
        let destination = format!("HEAD:refs/heads/{}", batch_branch(batch));
        self.exec_checked(
            &worktree.path,
            &["push", "--force", &self.settings.remote, &destination],
            None,
        )?;
        let tip = self.exec_checked(&worktree.path, &["rev-parse", "HEAD"], None)?;
        Ok(BuildOutcome::Built {
            tip: Sha::new(tip.trim()),
        })
    }

    fn move_branch(&self, branch: &str, from: &Sha, to: &Sha) -> Result<MoveOutcome> {
        let current = self.branch_head(branch)?.with_context(|| {
            format!("branch {branch} does not exist on {}", self.settings.remote)
        })?;
        if current == *to {
            return Ok(MoveOutcome::Moved);
        }
        if current != *from {
            return Ok(MoveOutcome::Rejected { current });
        }
        self.ensure_full_history()?;
        self.ensure_commit(to, None)?;
        self.ensure_commit(from, None)?;
        if !self.is_ancestor(from, to)? {
            return Ok(MoveOutcome::Rejected { current });
        }
        let lease = format!("--force-with-lease=refs/heads/{branch}:{}", from.0);
        let destination = format!("{}:refs/heads/{branch}", to.0);
        let push_args = ["push", &lease, &self.settings.remote, &destination];
        let push = self.exec(&self.workdir, &push_args, None)?;
        if push.status.success() {
            return Ok(MoveOutcome::Moved);
        }
        match self.branch_head(branch)? {
            Some(now) if now == *to => Ok(MoveOutcome::Moved),
            Some(now) if now != *from => Ok(MoveOutcome::Rejected { current: now }),
            _ => bail!(describe_failure(&push_args, &push)),
        }
    }

    fn delete_batch_branch(&self, batch: BatchId) -> Result<()> {
        let branch = batch_branch(batch);
        let reference = format!("refs/heads/{branch}");
        let delete_args = ["push", &self.settings.remote, "--delete", &reference];
        let delete = self.exec(&self.workdir, &delete_args, None)?;
        if delete.status.success() || self.branch_head(&branch)?.is_none() {
            return Ok(());
        }
        bail!(describe_failure(&delete_args, &delete))
    }

    fn branch_head(&self, branch: &str) -> Result<Option<Sha>> {
        let reference = format!("refs/heads/{branch}");
        let listing = self.run(&["ls-remote", &self.settings.remote, &reference])?;
        Ok(listing.lines().find_map(|line| {
            let (sha, name) = line.split_once('\t')?;
            (name == reference).then(|| Sha::new(sha))
        }))
    }
}

impl StateStore for Git {
    fn load(&self) -> Result<Option<(State, StoreVersion)>> {
        let Some(commit) = self.branch_head(STATE_BRANCH)? else {
            return Ok(None);
        };
        self.ensure_commit(&commit, None)?;
        let text = self
            .read_blob(&commit, STATE_FILE)?
            .with_context(|| format!("{STATE_BRANCH} at {commit} has no {STATE_FILE}"))?;
        let state = serde_json::from_str(&text)
            .with_context(|| format!("parse {STATE_FILE} at {commit}"))?;
        Ok(Some((state, StoreVersion(Some(commit)))))
    }

    fn save(&self, state: &State, journal: &[JournalEntry], expected: &StoreVersion) -> Result<()> {
        let previous_journal = match &expected.0 {
            Some(parent) => {
                self.ensure_commit(parent, None)?;
                self.read_blob(parent, JOURNAL_FILE)?.unwrap_or_default()
            }
            None => String::new(),
        };
        let mut lines: Vec<String> = previous_journal.lines().map(str::to_owned).collect();
        for entry in journal {
            lines.push(serde_json::to_string(entry)?);
        }
        let skip = lines.len().saturating_sub(JOURNAL_MAX_LINES);
        let mut journal_text = lines[skip..].join("\n");
        if !journal_text.is_empty() {
            journal_text.push('\n');
        }
        let state_text = serde_json::to_string_pretty(state)? + "\n";

        let journal_blob = self.write_blob(&journal_text)?;
        let state_blob = self.write_blob(&state_text)?;
        let tree_listing = format!(
            "100644 blob {journal_blob}\t{JOURNAL_FILE}\n100644 blob {state_blob}\t{STATE_FILE}\n"
        );
        let tree = self.exec_checked(&self.workdir, &["mktree"], Some(tree_listing.as_bytes()))?;
        let mut commit_args = vec!["commit-tree", tree.trim(), "-m", "merge train state"];
        if let Some(parent) = &expected.0 {
            commit_args.extend(["-p", &parent.0]);
        }
        let commit = self.run(&commit_args)?;

        let expected_text = expected.0.as_ref().map(|sha| sha.0.as_str()).unwrap_or("");
        let lease = format!("--force-with-lease=refs/heads/{STATE_BRANCH}:{expected_text}");
        let destination = format!("{}:refs/heads/{STATE_BRANCH}", commit.trim());
        self.run(&["push", &lease, &self.settings.remote, &destination])
            .context("saving merge train state failed; another pass may have saved first")?;
        Ok(())
    }
}

fn describe_failure(args: &[&str], output: &Output) -> String {
    format!(
        "git {} failed ({}): {}",
        args.join(" "),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

fn conflicted_files(git: &Git, worktree: &Path) -> Result<Vec<String>> {
    let listing = git.exec_checked(
        worktree,
        &["diff", "--name-only", "-z", "--diff-filter=U"],
        None,
    )?;
    let unique: BTreeSet<&str> = listing
        .split('\0')
        .filter(|path| !path.is_empty())
        .collect();
    Ok(unique.into_iter().map(str::to_owned).collect())
}

/// Index entries and status of every path outside the conflict. Equal
/// snapshots before and after the resolver mean it touched nothing else.
fn untouched_paths_snapshot(
    git: &Git,
    worktree: &Path,
    conflicted: &BTreeSet<&str>,
) -> Result<Vec<String>> {
    let index = git.exec_checked(worktree, &["ls-files", "-s", "-z"], None)?;
    let status = git.exec_checked(
        worktree,
        &[
            "status",
            "--porcelain",
            "-z",
            "--no-renames",
            "--untracked-files=all",
        ],
        None,
    )?;
    let index_entries = index.split('\0').filter(|entry| {
        entry
            .split_once('\t')
            .is_some_and(|(_, path)| !conflicted.contains(path))
    });
    // A porcelain entry is "XY path".
    let status_entries = status.split('\0').filter(|entry| {
        entry
            .get(3..)
            .is_some_and(|path| !conflicted.contains(path))
    });
    Ok(index_entries
        .chain(status_entries)
        .map(str::to_owned)
        .collect())
}

fn has_conflict_markers(path: &Path) -> Result<bool> {
    if !path.is_file() {
        return Ok(false);
    }
    let content = std::fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(content.split(|byte| *byte == b'\n').any(|line| {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        line.starts_with(b"<<<<<<< ")
            || line == b"======="
            || line.starts_with(b">>>>>>> ")
            || line.starts_with(b"||||||| ")
    }))
}
