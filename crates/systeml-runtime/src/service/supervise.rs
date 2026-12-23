//! Per-service exit watcher.
//!
//! After a `Type=simple|exec|idle|notify|notify-reload|forking` service
//! reaches `Active`, the manager spawns one supervisor task per running
//! unit. The supervisor:
//!
//! 1. Owns the `tokio::process::Child` (taken out of `Run.child`) or, for `Type=forking`, the daemon's PID. Direct children are awaited
//!    via `Child::wait`; forked daemons are detected via periodic
//!    `kill(pid, 0)` polling, since the daemon is a grandchild that the
//!    parent reaped.
//! 2. On exit, reports how the process ended to `Manager::service_ended`,
//!    which publishes the state and applies `Restart=`. That ignores a report
//!    once the cycle is over: a `stop()` sets the final state itself, and a new
//!    start has a supervisor of its own.
//!
//! This is the moral equivalent of systemd's `service_sigchld_event`: a
//! single point where unexpected child death turns into a unit state
//! transition. Without this, a `Type=simple` service that crashes would
//! stay reported as `Active/running` forever.

use crate::manager::Manager;
use crate::service::runner::{Cycle, End, ServiceRunner};
use std::sync::{Arc, Weak};
use std::time::Duration;
use systeml_unit::UnitName;
use tokio::process::Child;
use tokio::sync::RwLock;
use tracing::{debug, warn};

/// Watch the main process of `cycle`. The caller holds the manager's write
/// lock and has checked that the cycle is current, so what is taken from the
/// runner here belongs to it.
pub(crate) async fn spawn(
    manager: Weak<RwLock<Manager>>,
    runner: Arc<ServiceRunner>,
    name: UnitName,
    cycle: Cycle,
) {
    let child = runner.child.lock().await.take();
    let pid = *runner.main_pid.lock().await;
    tokio::spawn(async move {
        debug!(unit = %name, "service supervisor started");
        // The lock is taken after the wait: a stop holds it while it waits for
        // the process to end.
        let end = wait_for_exit(child, pid).await;
        let Some(manager) = manager.upgrade() else {
            return; // The daemon is shutting down.
        };
        if let Some(end) = end {
            let mut manager = manager.write().await;
            manager.service_ended(name, runner, cycle, end).await;
        }
    });
}

/// A direct child is awaited. A `Type=forking` daemon is a grandchild of which
/// only the PID (from `PIDFile=`) is known, so that is polled.
async fn wait_for_exit(child: Option<Child>, pid: Option<i32>) -> Option<End> {
    if let Some(mut child) = child {
        match child.wait().await {
            Ok(status) => return Some(End::Exited(status)),
            Err(e) => warn!(error = %e, "child.wait() failed; falling back to pid poll"),
        }
    }
    poll_pid_gone(pid?).await;
    Some(End::Vanished)
}

/// Poll `kill(pid, 0)` every second until the kernel reports the process is
/// gone. That says nothing about how it ended (see [`End::Vanished`]).
async fn poll_pid_gone(pid: i32) {
    while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
