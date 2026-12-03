//! The merge train's engine as a pure, synchronous state machine.
//!
//! [`transition`] takes the current [`State`], the time and one [`Event`], and
//! returns the next state, the [`Effect`]s a shell must carry out, and when to
//! wake the engine with [`Event::Tick`] if nothing else happens first. It does
//! no I/O and reads no clock, so every run can be replayed from its events.
//! [`observe`] turns a snapshot of the outside world into events, so a
//! stateless shell can drive the engine by polling.
//!
//! Nothing here knows which forge, CI system or branch names are in use. A
//! "PR" is any change request a forge numbers (a GitHub pull request, a
//! GitLab merge request, a Gerrit change). The train lands PRs on the
//! *target branch* (`dev` in the RFC) and promotes tested commits from it to
//! the *release branch* (`main`); the shell names both.

mod invariants;
mod io;
mod machine;
mod model;
mod observe;

pub use invariants::check_invariants;
pub use io::{
    BatchPr, CiOutcome, ConflictCause, Effect, EjectReason, Event, Ignored, Notice, RequeueReason,
    TriageVerdict,
};
pub use machine::{Transition, transition};
pub use model::{
    Batch, BatchId, BatchPhase, Config, Millis, PendingBlame, PrNumber, QueuedPr, ReleasePhase,
    Sha, SplitGroup, SplitStrategy, State,
};
pub use observe::{Blocker, CiReport, PrFacts, Snapshot, observe};
