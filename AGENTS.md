# Agent guide

- Read README.md first. The engine (`crates/merge-train-core`) must stay pure: no I/O, no clock, no async, no dependencies beyond serde. Anything that talks to the world goes in `crates/mtctl` behind a trait in `ports.rs`. Nothing outside `crates/mtctl/src/github/` may know about GitHub; branch names come from `[branches]`.
- Every engine change gets a scenario test in `crates/merge-train-core/tests/scenarios.rs`, and must keep `tests/simulation.rs` passing.
- Before pushing: `cargo fmt --all --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --workspace` (inside `nix develop`).
- Land work through the train: open a PR into `dev`, wait for `check` to go green, add the `merge-train` label. Never push to `dev` or `main` directly.
- One logical change per PR, Conventional Commit titles (`feat(engine): ...`).
- Descriptive names, no abbreviations, comments only where the code can't say it.
