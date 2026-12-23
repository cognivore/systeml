//! Per-service exit watcher.
//!
//! After a `Type=simple|exec|idle|notify|notify-reload|forking` service
//! reaches `Active`, the manager spawns one supervisor task per running
//! unit. The supervisor:
//!
//! 1. Owns the `tokio::process::Child` (taken out of `Run.child`), which it
//!    awaits, or only knows a PID: of a `Type=forking` daemon, a grandchild,
//!    or of a service taken over from an earlier daemon. macOS tells how such
//!    a process ended; elsewhere `kill(pid, 0)` is polled until it is gone.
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

/// A direct child is awaited. Of any other process only the PID is known.
async fn wait_for_exit(child: Option<Child>, pid: Option<i32>) -> Option<End> {
    if let Some(mut child) = child {
        match child.wait().await {
            Ok(status) => return Some(End::Exited(status)),
            Err(e) => warn!(error = %e, "child.wait() failed; falling back to pid poll"),
        }
    }
    let pid = pid?;
    #[cfg(target_os = "macos")]
    match exit_notice::wait(pid).await {
        Ok(status) => return Some(End::Exited(status)),
        Err(e) => debug!(pid, error = %e, "no exit status; falling back to pid poll"),
    }
    poll_pid_gone(pid).await;
    Some(End::Vanished)
}

/// Poll `kill(pid, 0)` every second until the kernel reports the process is
/// gone. That says nothing about how it ended (see [`End::Vanished`]).
async fn poll_pid_gone(pid: i32) {
    while nix::sys::signal::kill(nix::unistd::Pid::from_raw(pid), None).is_ok() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// How a process that is no child of ours ended, from kqueue. The kernel says
/// so to whoever may signal the process.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod exit_notice {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::ExitStatusExt;
    use std::process::ExitStatus;
    use std::ptr::{null, null_mut};
    use tokio::io::unix::AsyncFd;
    use tokio::io::Interest;

    /// Wait for process `pid` to end. Fails if there is none.
    pub(super) async fn wait(pid: i32) -> io::Result<ExitStatus> {
        let queue = watch(pid)?;
        // SAFETY: an `OwnedFd` is one open descriptor for as long as it lives,
        // and the `AsyncFd` owns it.
        let queue = unsafe { AsyncFd::register_with_interest(queue, Interest::READABLE) }?;
        loop {
            let mut ready = queue.readable().await?;
            if let Some(status) = take(&queue)? {
                return Ok(status);
            }
            ready.clear_ready();
        }
    }

    /// A queue that gets one event, when `pid` ends.
    fn watch(pid: i32) -> io::Result<OwnedFd> {
        // SAFETY: takes no arguments.
        let fd = unsafe { libc::kqueue() };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fd` is open and nothing else owns it.
        let queue = unsafe { OwnedFd::from_raw_fd(fd) };
        let event = libc::kevent {
            ident: usize::try_from(pid).map_err(|_| io::ErrorKind::InvalidInput)?,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_ONESHOT,
            fflags: libc::NOTE_EXIT | libc::NOTE_EXITSTATUS,
            data: 0,
            udata: null_mut(),
        };
        // SAFETY: reads the one event it is given and has no room to write any.
        let added = unsafe { libc::kevent(queue.as_raw_fd(), &event, 1, null_mut(), 0, null()) };
        if added < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(queue)
    }

    /// The exit status, if the event is there.
    fn take(queue: &AsyncFd<OwnedFd>) -> io::Result<Option<ExitStatus>> {
        let now = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let mut event = std::mem::MaybeUninit::<libc::kevent>::uninit();
        // SAFETY: there is room for the one event the kernel may write.
        let count =
            unsafe { libc::kevent(queue.as_raw_fd(), null(), 0, event.as_mut_ptr(), 1, &now) };
        match count {
            0 => Ok(None),
            1 => {
                // SAFETY: a count of 1 means the kernel wrote it.
                let event = unsafe { event.assume_init() };
                let status = i32::try_from(event.data).map_err(io::Error::other)?;
                Ok(Some(ExitStatus::from_raw(status)))
            }
            _ => Err(io::Error::last_os_error()),
        }
    }
}
