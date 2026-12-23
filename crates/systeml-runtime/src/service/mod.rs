//! `.service` supervisor.
//!
//! `runner` holds the per-unit state machine, `notify` parses `sd_notify(3)`
//! datagrams, `pid_file` handles `Type=forking`'s `PIDFile=` polling, `record`
//! notes main processes for the next daemon.

pub mod notify;
pub mod pid_file;
mod record;
pub mod runner;
pub mod supervise;

pub use runner::{ServiceRunner, StartOutcome};
