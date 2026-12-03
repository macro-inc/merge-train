//! The merge train's shell: adapters for GitHub and git, and the runtime that
//! drives the pure engine in `merge-train-core` with them.

pub mod git;
pub mod github;
pub mod helpers;
pub mod ports;
pub mod runtime;
pub mod settings;
pub mod status;
