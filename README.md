# merge-train

A speculative merge train for any git host. It ships with GitHub and GitHub Actions adapters and runs entirely in Actions; see [Other hosts](#other-hosts) for what another forge or CI needs.

Add the `merge-train` label to a PR into `dev`. The train groups labeled PRs into a batch, merges them onto `dev` (or onto the batch already in CI), and runs CI once on exactly that commit. A green batch lands by fast-forwarding `dev` to the tested commit, so `dev` is always green and every PR shows as merged. A red batch is split until the PR that broke it is found and sent back to its author; the rest land. `main` moves only when someone runs a release, after a full CI run on the exact `dev` commit.

## How it works

The engine is a pure, synchronous state machine in [`merge-train-core`](crates/merge-train-core):

```rust
pub fn transition(state: &State, now: Millis, event: Event) -> Transition // { state, effects, ignored }
```

It does no I/O and reads no clock. Everything it knows arrives as an `Event` (a PR became ready, a batch was built, CI finished, dev moved); everything it wants done leaves as an `Effect` (build a batch, start CI, move dev, eject a PR). `observe(state, snapshot)` turns a snapshot of the world into events, so a stateless runner can drive it by polling. The engine knows no forge, CI system or branch name: it lands PRs on a *target branch* and promotes to a *release branch*, both named in `[branches]` (`dev` and `main` here).

[`mtctl`](crates/mtctl) is the shell. Each run of the [train workflow](.github/workflows/train.yml) is one pass:

1. load the state from the `merge-train/state` branch;
2. observe the world (the target branch from git, PRs from the forge, finished runs from CI) and feed the events through `transition`;
3. carry out the effects, feeding their results back in as events;
4. save the state with a compare-and-swap push.

Every effect is idempotent or compare-and-swap, so a pass can crash anywhere and the next one picks up from what is on the host. Passes never overlap. The shell talks to the outside only through the traits in [`ports.rs`](crates/mtctl/src/ports.rs).

Some things happen on the train's own clock: a batch window closing, a CI run timing out. GitHub's scheduled runs are too unreliable to wait for, so the workflow runs `mtctl pass --linger 10m`. Every transition returns, next to the new state and effects, `wake_at`: when the engine wants a `Tick` if nothing else happens first. After its pass, if the last transition's `wake_at` falls within ten minutes of the start, the run sleeps until just past it and runs another full pass, whose `Tick` acts on the deadline, and repeats until no wake time is left inside that budget. Each repeat is an ordinary pass, so nothing about compare-and-swap or crash safety changes. Deadlines already passed are no wake time: a window that closed while the stack was full waits for CI to free a slot, which wakes the train anyway. A paused train has no batch window to wait for. While a run lingers, runs triggered by other events wait behind it, at most until its next wake.

After each pass the train renders its state (the target branch, pause, release, batches in flight, the queue with wait times) as Markdown into the run's step summary and into an issue titled "Merge train" that it keeps up to date. `mtctl status` prints the same view (`--json` for the raw state).

Batches run CI by `workflow_dispatch` of [`ci.yml`](.github/workflows/ci.yml) on the exact tip commit. The run records its result as a commit status on that commit (`merge-train/ci`) and wakes the engine. A GitHub Enterprise server works through `GITHUB_API_URL` and `GITHUB_SERVER_URL`, which Actions sets.

## Other hosts

The shell's outside world is four traits in [`ports.rs`](crates/mtctl/src/ports.rs):

| Port | Does | Implemented by |
| --- | --- | --- |
| `Vcs`, `StateStore` | build batch branches, compare-and-swap branch moves, keep the state on a branch | [`git.rs`](crates/mtctl/src/git.rs): plain `git` against one remote, any host |
| `Forge` | list PRs that asked for the train and whether they pass the entry bar; comment on them; take them out; publish the status view | [`github`](crates/mtctl/src/github/mod.rs) |
| `Ci` | start a run on an exact commit, read its outcome, cancel a batch's runs, fetch failed logs for triage | [`github/actions.rs`](crates/mtctl/src/github/actions.rs) |

The forge and the CI are chosen separately, by `kind` under `[forge]` and `[ci]` in `merge-train.toml`, so any pair works (GitLab with Buildkite, Gerrit with Zuul). Adding one is a new adapter for that trait and one `kind`; the engine, the runtime and the git side do not change. A host needs:

- **Fast-forward pushes and `--force-with-lease`** to the target and release branches by the train's credentials. Any git server.
- **PRs marked merged when their head reaches the base branch.** The train lands a PR by merging its exact head with `--no-ff`, never through the forge's merge button. GitHub, GitLab, Gitea/Forgejo and Bitbucket do this; Gerrit does it for changes pushed with their `Change-Id`.
- **A way to fetch a PR's head**, by SHA or by a PR ref (`pr_ref` under `[git]`: `refs/pull/{}/head` on GitHub, `refs/merge-requests/{}/head` on GitLab).
- **CI that can run on a pushed branch** and report the result for an exact commit.

## Rules

- **Entry bar:** a PR queues once it has the label, is not a draft, and its `check` run is green on its head. Until it does, the train's comment on the PR says what it is waiting for. PRs that touch `protected_paths` (`.github/workflows/` by default) must be merged by hand: the Actions token cannot push workflow changes, so the train says so and removes the label.
- **Batching:** up to 8 PRs, after the oldest has waited a minute (or at once when full).
- **Overlap:** two batches in CI at once, each built on the one below, plus one built ahead.
- **Red batch:** everything stacked on it is cancelled. Once everything below it is green, every PR but the last is split into `max(2, depth)` stacked chunks that run at once, and the last PR waits. If every chunk is green, the red run already showed the last PR breaking them, so it is ejected with no run of its own; otherwise a red chunk is split the same way and the last PR is tested again. A PR is ejected only when CI shows it alone turning a green commit red. A timed-out run or one triage called a flake blames no one: all its PRs go into chunks. `split = "halves"` in `[engine]` restores the old two-halves split.
- **Conflicts:** a PR that does not merge onto the target branch by itself is ejected. One that conflicts only with PRs landing ahead of it (earlier in its batch, or in the batches below) is taken out of the batch and tried again once those PRs have landed or left; after `max_deferrals` (default 2) such holds, the next conflict ejects it, naming the PRs it conflicts with.
- **New push:** a queued PR that gets a new commit leaves the train and rejoins when its new head is green.
- **Foreign moves of the target branch:** the train rebuilds on it.

## AI helpers

Two optional helpers run through the [Codex CLI](https://github.com/openai/codex) (`codex exec`), behind the `ConflictResolver` and `Triage` ports, set under `[helpers]` in `merge-train.toml` (`model`, `timeout_seconds`) and switched on by `engine.resolve_conflicts` and `engine.triage`. They run only when `OPENAI_API_KEY` (or `CODEX_API_KEY`) is set and `codex` is on `PATH`.

- **Conflict resolution:** resolves lockfile, generated-file, doc and clearly separate code conflicts in the batch work tree, and gives up on logic conflicts. The train refuses any result with conflict markers or changes outside the conflicted files.
- **Triage:** reads the failed CI jobs' logs and says `flake`, `culprit #N` or `unknown`. A culprit is still tested alone before it is ejected.

## Commands

Run the train workflow by hand with a `command` input:

```sh
gh workflow run train.yml -f command=pause        # stop landing and starting batches
gh workflow run train.yml -f command=resume
gh workflow run train.yml -f command="remove 12"
gh workflow run train.yml -f command="prioritize 12"
gh workflow run train.yml -f command=release      # full CI on dev, then main := dev
```

The engine's state and a journal of every event it handled live on the `merge-train/state` branch.

## Developing

```sh
nix develop     # rustc, cargo, clippy, rustfmt, git, gh
cargo test --workspace
```

The engine's tests are scenario tests plus a seeded simulation that drives the real `transition` against a fake world with broken PRs, conflicts, flaky CI and a lying triage helper, checking invariants after every step.

Settings live in [`merge-train.toml`](merge-train.toml); every key and its default is in [`settings.rs`](crates/mtctl/src/settings.rs).

## License

MIT
