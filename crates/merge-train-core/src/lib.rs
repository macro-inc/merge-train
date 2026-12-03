//! The merge train's engine as a pure, synchronous state machine.
//!
//! [`transition`] takes the current [`State`], the time and one [`Event`], and
//! returns the next state and the [`Effect`]s a shell must carry out. It does
//! no I/O and reads no clock, so every run can be replayed from its events.
//! [`observe`] turns a snapshot of the outside world into events, so a
//! stateless shell can drive the engine by polling.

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
pub use machine::{Transition, next_deadline, transition};
pub use model::{
    Batch, BatchId, BatchPhase, Config, Millis, PendingBlame, PrNumber, QueuedPr, ReleasePhase,
    Sha, SplitGroup, SplitStrategy, State,
};
pub use observe::{Blocker, CiReport, PrFacts, Snapshot, observe};
