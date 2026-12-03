//! The merge train's shell: the ports it needs from the world, adapters for
//! git and for GitHub, and the runtime that drives the pure engine in
//! `merge-train-core` through the ports.

pub mod git;
pub mod github;
pub mod helpers;
pub mod ports;
pub mod runtime;
pub mod settings;
pub mod status;
