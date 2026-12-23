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
//! 2. On exit, classifies the status, updates the runner's `state`/`sub`,
//!    and calls `Manager::mark_state` so subscribers (timers, the bus) see
//!    `StateChanged` immediately.
//! 3. Bails out without touching state once its cycle is over: a `stop()` sets
//!    the final state itself, and a new start has a supervisor of its own.
//!
//! This is the moral equivalent of systemd's `service_sigchld_event`: a
//! single point where unexpected child death turns into a unit state
//! transition. Without this, a `Type=simple` service that crashes would
//! stay reported as `Active/running` forever.

use crate::manager::Manager;
use crate::service::runner::{Cycle, ServiceRunner};
use crate::state::ActiveState;
use std::sync::{Arc, Weak};
use std::time::Duration;
use systeml_unit::UnitName;
use tokio::process::Child;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};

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
        let exit = wait_for_exit(child, pid).await;
        let Some(manager) = manager.upgrade() else {
            return; // The daemon is shutting down.
        };
        let mut manager = manager.write().await;
        if !runner.is_current(cycle) {
            debug!(unit = %name, "supervisor: superseded by a stop or another start");
            return;
        }
        let (active, sub) = match exit {
            ExitObservation::Clean => (ActiveState::Inactive, "dead"),
            ExitObservation::Failed => (ActiveState::Failed, "failed"),
            ExitObservation::NoChild => return,
        };
        runner.enter(cycle, active, sub).await;
        *runner.main_pid.lock().await = None;
        info!(unit = %name, ?active, sub, "service exited");
        manager.mark_state(&name, active, sub);
    });
}

enum ExitObservation {
    Clean,
    Failed,
    NoChild,
}

/// A direct child is awaited. A `Type=forking` daemon is a grandchild of which
/// only the PID (from `PIDFile=`) is known, so that is polled.
async fn wait_for_exit(child: Option<Child>, pid: Option<i32>) -> ExitObservation {
    if let Some(mut child) = child {
        match child.wait().await {
            Ok(status) if status.success() => return ExitObservation::Clean,
            Ok(_) => return ExitObservation::Failed,
            Err(e) => warn!(error = %e, "child.wait() failed; falling back to pid poll"),
        }
    }
    match pid {
        Some(p) => poll_pid_gone(p).await,
        None => ExitObservation::NoChild,
    }
}

/// Poll `kill(pid, 0)` every second until the kernel reports the process
/// is gone. Always returns `Failed` if the process was killed by signal,
/// `Clean` only when we observe a graceful disappearance — but `kill(pid,
/// 0)` doesn't surface exit codes, so this returns `Clean` for any
/// disappearance and lets the caller (or the user inspecting the journal)
/// figure out whether the daemon really succeeded. This is consistent with
/// systemd's behavior for `Type=forking`: without cgroup membership, the
/// main-PID exit only tells you "gone," not "succeeded."
async fn poll_pid_gone(pid: i32) -> ExitObservation {
    loop {
        match nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None) {
            Ok(()) => {
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(_) => return ExitObservation::Clean,
        }
    }
}
