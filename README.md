# merge-train

A speculative merge train for GitHub, run entirely in GitHub Actions.

Add the `merge-train` label to a PR into `dev`. The train groups labeled PRs into a batch, merges them onto `dev` (or onto the batch already in CI), and runs CI once on exactly that commit. A green batch lands by fast-forwarding `dev` to the tested commit, so `dev` is always green and every PR shows as merged. A red batch is split until the PR that broke it is found and sent back to its author; the rest land. `main` moves only when someone runs a release, after a full CI run on the exact `dev` commit.

## How it works

The engine is a pure, synchronous state machine in [`merge-train-core`](crates/merge-train-core):

```rust
pub fn transition(state: &State, now: Millis, event: Event) -> Transition // { state, effects, ignored }
```

It does no I/O and reads no clock. Everything it knows arrives as an `Event` (a PR became ready, a batch was built, CI finished, dev moved); everything it wants done leaves as an `Effect` (build a batch, start CI, move dev, eject a PR). `observe(state, snapshot)` turns a snapshot of GitHub into events, so a stateless runner can drive it by polling.

[`mtctl`](crates/mtctl) is the shell. Each run of the [train workflow](.github/workflows/train.yml) is one pass:

1. load the state from the `merge-train/state` branch;
2. observe GitHub and feed the events through `transition`;
3. carry out the effects, feeding their results back in as events;
4. save the state with a compare-and-swap push.

Every effect is idempotent or compare-and-swap, so a pass can crash anywhere and the next one picks up from what is on GitHub. Passes never overlap. The shell talks to the outside only through the traits in [`ports.rs`](crates/mtctl/src/ports.rs).

After each pass the train renders its state (dev, pause, release, batches in flight, the queue with wait times) as Markdown into the run's step summary and into an issue titled "Merge train" that it keeps up to date. `mtctl status` prints the same view (`--json` for the raw state).

Batches run CI by `workflow_dispatch` of [`ci.yml`](.github/workflows/ci.yml) on the exact tip commit. The run records its result as a commit status on that commit (`merge-train/ci`) and wakes the engine.

## Rules

- **Entry bar:** a PR queues once it has the label, is not a draft, and its `check` run is green on its head. Until it does, the train's comment on the PR says what it is waiting for. PRs that change `.github/workflows/` must be merged by hand: the Actions token cannot push workflow changes, so the train says so and removes the label.
- **Batching:** up to 8 PRs, after the oldest has waited a minute (or at once when full).
- **Overlap:** two batches in CI at once, each built on the one below, plus one built ahead.
- **Red batch:** everything stacked on it is cancelled. Once everything below it is green, it is split in half and each half retried. A PR is ejected only when it fails CI alone on a green base.
- **New push:** a queued PR that gets a new commit leaves the train and rejoins when its new head is green.
- **Foreign moves of `dev`:** the train rebuilds on the new `dev`.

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

Settings live in [`merge-train.toml`](merge-train.toml).

## License

MIT
