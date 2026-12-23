//! `ServiceRunner`: spawn + supervise one `.service` unit.
//!
//! Layered:
//! 1. `start()` runs `ExecCondition`, `ExecStartPre`, then `ExecStart`,
//!    waits for readiness per `Type=`, then runs `ExecStartPost`.
//! 2. The supervisor task (`supervise.rs`) waits for the main process.
//! 3. When it ends, `restart_delay()` applies the `Restart=` policy with its
//!    `StartLimitBurst=` and the `RestartSec=` to `RestartMaxDelaySec=` ramp;
//!    the manager starts the service again.
//! 4. `stop()` runs `ExecStop`, sends `KillSignal`, then `SIGKILL` after
//!    `TimeoutStopSec`.

#![allow(unsafe_code)]

use crate::exec::{build_command, resolve_environment, setup_journal_loggers};
use crate::service::notify::{bind_socket, NotifyMessage};
use crate::service::pid_file::read_with_retry;
use crate::service::record;
use crate::state::ActiveState;
use anyhow::{anyhow, Context, Result};
use std::collections::{BTreeMap, VecDeque};
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use systeml_unit::exec::{ExecCommand, ExecFlags};
use systeml_unit::service::{KillMode, ProcessOutcome, ServiceType, ServiceUnit, StandardStream};
use systeml_unit::UnitName;
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio::time::sleep;
use tracing::warn;

/// Outcome of one supervised `start()` cycle.
#[derive(Debug, Clone)]
pub struct StartOutcome {
    /// Whether we reached `Active`.
    pub active: bool,
    /// Final state if start failed.
    pub error: Option<String>,
}

impl StartOutcome {
    fn overtaken() -> Self {
        Self {
            active: false,
            error: Some("overtaken by a stop or another start".into()),
        }
    }
}

/// Supervises one .service unit. Owned by the manager and cloned by Arc.
pub struct ServiceRunner {
    /// Unit name (used for logging + journal-fallback paths).
    pub unit: UnitName,
    /// Parsed service definition.
    pub svc: ServiceUnit,
    run: Arc<Run>,
}

/// The live side of a service: its process and its state. A `daemon-reload`
/// replaces the definition around it, never this, so whoever holds the runner
/// from before the reload still sees and changes the same service.
pub struct Run {
    /// Tracked main child (if any). The supervisor takes it out to await it.
    pub child: Mutex<Option<Child>>,
    /// Last observed pid (used for forking + notify protocols).
    pub main_pid: Mutex<Option<i32>>,
    /// Current top-level state.
    pub state: Mutex<ActiveState>,
    /// Detailed sub-state (string per systemd convention).
    pub sub: Mutex<String>,
    /// Last status message reported via `sd_notify(STATUS=)`.
    pub status: Mutex<Option<String>>,
    /// Automatic restarts since the last requested start (for backoff).
    pub restarts: Mutex<u32>,
    /// The latest starts, for `StartLimitBurst=`; the oldest first.
    starts: Mutex<VecDeque<Instant>>,
    cycle: AtomicU64,
}

/// How the main process of a service came to its end.
#[derive(Debug, Clone, Copy)]
pub enum End {
    /// It exited or was killed.
    Exited(ExitStatus),
    /// It is gone, but it was no child of ours (a `Type=forking` daemon, or a
    /// service taken over from an earlier daemon), and the system did not say
    /// how it ended. That counts as success.
    Vanished,
    /// The start failed.
    NotStarted,
}

impl End {
    /// What this means for a service defined by `svc`.
    #[must_use]
    pub fn outcome(self, svc: &ServiceUnit) -> ProcessOutcome {
        match self {
            Self::Exited(status) => classify_exit(status, svc),
            Self::Vanished => ProcessOutcome::ExitedSuccess,
            Self::NotStarted => ProcessOutcome::ExitedNonZero,
        }
    }
}

/// One life of a service: from a start until the next start or stop. Work that
/// belongs to an earlier one (its supervisor, a start that a stop overtook)
/// finds it is no longer current and leaves the service alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cycle(u64);

impl std::ops::Deref for ServiceRunner {
    type Target = Run;
    fn deref(&self) -> &Run {
        &self.run
    }
}

impl ServiceRunner {
    /// New, idle runner.
    pub fn new(unit: UnitName, svc: ServiceUnit) -> Arc<Self> {
        let run = Arc::new(Run {
            child: Mutex::new(None),
            main_pid: Mutex::new(None),
            state: Mutex::new(ActiveState::Inactive),
            sub: Mutex::new("dead".into()),
            status: Mutex::new(None),
            restarts: Mutex::new(0),
            starts: Mutex::new(VecDeque::new()),
            cycle: AtomicU64::new(0),
        });
        Arc::new(Self { unit, svc, run })
    }

    /// The same service under a new definition, which its next start uses.
    pub fn redefined(&self, svc: ServiceUnit) -> Arc<Self> {
        Arc::new(Self {
            unit: self.unit.clone(),
            svc,
            run: Arc::clone(&self.run),
        })
    }

    /// Begin a new cycle, which ends the current one. The manager does this
    /// under its write lock, so a check under that lock stays true.
    pub fn begin_cycle(&self) -> Cycle {
        Cycle(self.cycle.fetch_add(1, Ordering::SeqCst) + 1)
    }

    /// Whether nothing was started or stopped since `cycle` began.
    pub fn is_current(&self, cycle: Cycle) -> bool {
        self.cycle.load(Ordering::SeqCst) == cycle.0
    }

    /// Change the state on behalf of `cycle`.
    pub async fn enter(&self, cycle: Cycle, state: ActiveState, sub: &str) {
        let mut current = self.state.lock().await;
        if self.is_current(cycle) {
            *current = state;
            *self.sub.lock().await = sub.into();
        }
    }

    /// Record the main process of `cycle`. If a stop or another start overtook
    /// the start, neither can know this process: end it here.
    async fn claim_main(&self, cycle: Cycle, pid: i32, child: Option<Child>) -> bool {
        let mut main_pid = self.main_pid.lock().await;
        if self.is_current(cycle) {
            *main_pid = Some(pid);
            *self.child.lock().await = child;
            if let Err(error) = record::write(&self.unit, pid) {
                warn!(unit = %self.unit, pid, %error,
                    "could not note the main process; a new daemon would start it again");
            }
            return true;
        }
        drop(main_pid);
        Target::ProcessGroup(pid).send(nix::sys::signal::Signal::SIGKILL);
        if let Some(mut child) = child {
            let _ = child.wait().await;
        }
        false
    }

    /// Run the start sequence end-to-end. Sets `state` to `Active` on success.
    pub async fn start(&self) -> Result<StartOutcome> {
        self.start_in(self.begin_cycle()).await
    }

    /// [`Self::start`] in a cycle the caller has begun.
    pub async fn start_in(&self, cycle: Cycle) -> Result<StartOutcome> {
        self.enter(cycle, ActiveState::Activating, "start-pre").await;

        let env = resolve_environment(&self.svc)?;

        // ExecCondition — failure (non-zero) skips the unit silently.
        for cmd in &self.svc.exec_condition {
            let st = self.run_oneshot(cmd, &env, &[]).await?;
            if !st.success() && !cmd.flags.contains(ExecFlags::IGNORE_FAILURE) {
                self.enter(cycle, ActiveState::Inactive, "dead").await;
                return Ok(StartOutcome {
                    active: false,
                    error: Some("ExecCondition failed".into()),
                });
            }
        }

        // ExecStartPre.
        for cmd in &self.svc.exec_start_pre {
            let st = self.run_oneshot(cmd, &env, &[]).await?;
            if !st.success() && !cmd.flags.contains(ExecFlags::IGNORE_FAILURE) {
                self.enter(cycle, ActiveState::Failed, "failed").await;
                return Ok(StartOutcome {
                    active: false,
                    error: Some("ExecStartPre failed".into()),
                });
            }
        }

        // ExecStart.
        self.enter(cycle, ActiveState::Activating, "start").await;
        let exec_start = match self.svc.exec_start.first() {
            Some(c) => c,
            None if matches!(self.svc.service_type, ServiceType::Oneshot) => {
                // Oneshot can have no ExecStart (used as a placeholder).
                let state = if self.svc.remain_after_exit {
                    ActiveState::Active
                } else {
                    ActiveState::Inactive
                };
                self.enter(cycle, state, "dead").await;
                return Ok(StartOutcome {
                    active: self.svc.remain_after_exit,
                    error: None,
                });
            }
            None => {
                return Ok(StartOutcome {
                    active: false,
                    error: Some("no ExecStart".into()),
                });
            }
        };

        // For notify/notify-reload, set up the socket *before* spawn so
        // NOTIFY_SOCKET is in env.
        let mut notify_extra: Vec<(String, String)> = Vec::new();
        let mut notify_sock_path: Option<std::path::PathBuf> = None;
        let mut notify_sock = None;
        if matches!(
            self.svc.service_type,
            ServiceType::Notify | ServiceType::NotifyReload
        ) {
            let runtime_dir = systeml_unit::search::runtime_dir()
                .or_else(|| std::env::temp_dir().into())
                .ok_or_else(|| anyhow!("no runtime dir for notify socket"))?;
            std::fs::create_dir_all(&runtime_dir).ok();
            let sock_path = runtime_dir.join(format!("notify.{}.sock", self.unit));
            let sock = bind_socket(&sock_path)
                .with_context(|| format!("bind notify socket at {sock_path:?}"))?;
            notify_extra.push((
                "NOTIFY_SOCKET".into(),
                sock_path.to_string_lossy().into_owned(),
            ));
            notify_sock_path = Some(sock_path);
            notify_sock = Some(sock);
        }

        // For socket-activated services, the manager wires LISTEN_FDS *via*
        // build_command's extra_env list before calling us. We don't do
        // anything special here.

        match self.svc.service_type {
            ServiceType::Oneshot => self.start_oneshot(cycle, exec_start, &env).await,
            ServiceType::Forking => self.start_forking(cycle, exec_start, &env).await,
            ServiceType::Simple | ServiceType::Exec | ServiceType::Idle => {
                self.start_simple(cycle, exec_start, &env).await
            }
            ServiceType::Notify | ServiceType::NotifyReload => {
                let sock = notify_sock.take().expect("notify socket built above");
                self.start_notify(cycle, exec_start, &env, &notify_extra, sock)
                    .await
            }
            ServiceType::Dbus => {
                // Dbus activation requires a system D-Bus broker tracking
                // BusName ownership. macOS has no system D-Bus and we don't
                // ship a polyfill. Refuse the start outright instead of
                // silently degrading to Type=simple — the user's intent
                // (own this BusName before declaring readiness) is not
                // something we can fulfil, and pretending otherwise would
                // hide a misconfiguration.
                self.enter(cycle, ActiveState::Failed, "failed").await;
                Err(anyhow!(
                    "Type=dbus is not supported on macOS (no system D-Bus broker); \
                     change the unit to Type=notify or Type=simple"
                ))
            }
        }
        .inspect(|_| {
            // Cleanup notify socket file once start completes (sock is closed
            // when dropped; just remove the path).
            if let Some(p) = notify_sock_path.clone() {
                let _ = std::fs::remove_file(p);
            }
        })
    }

    /// Take over the process an earlier daemon left running, if there is one.
    pub async fn adopt(&self, cycle: Cycle) -> Option<i32> {
        let pid = record::running(&self.unit)?;
        *self.main_pid.lock().await = Some(pid);
        self.enter(cycle, ActiveState::Active, "running").await;
        Some(pid)
    }

    /// The main process is no more: forget it, and return what its pid was.
    pub async fn release_main(&self) -> Option<i32> {
        let pid = self.main_pid.lock().await.take();
        record::remove(&self.unit);
        pid
    }

    /// End a start that got stuck halfway: the program could not be run, or
    /// it did not report readiness in time. Nothing of it may stay behind,
    /// since the unit can be started again.
    pub async fn abandon_start(&self, cycle: Cycle) {
        let mut main_pid = self.main_pid.lock().await;
        if !self.is_current(cycle) {
            return;
        }
        let (pid, child) = (main_pid.take(), self.child.lock().await.take());
        record::remove(&self.unit);
        drop(main_pid);
        if let Some(pid) = pid {
            Target::ProcessGroup(pid).send(nix::sys::signal::Signal::SIGKILL);
        }
        if let Some(mut child) = child {
            let _ = child.wait().await;
        }
        self.enter(cycle, ActiveState::Failed, "failed").await;
    }

    async fn start_simple(
        &self,
        cycle: Cycle,
        cmd: &ExecCommand,
        env: &BTreeMap<String, String>,
    ) -> Result<StartOutcome> {
        let mut command = build_command(&self.unit.to_string(), cmd, &self.svc, env, &[])?;
        let mut child = command
            .spawn()
            .with_context(|| format!("spawn {}", cmd.program))?;
        setup_journal_loggers(&mut child, &self.svc, &self.unit.to_string());
        let pid = child.id().context("the program ended before it had a pid")? as i32;
        if !self.claim_main(cycle, pid, Some(child)).await {
            return Ok(StartOutcome::overtaken());
        }
        self.enter(cycle, ActiveState::Active, "running").await;

        // ExecStartPost (best-effort).
        for c in &self.svc.exec_start_post {
            let _ = self.run_oneshot(c, env, &[]).await;
        }
        Ok(StartOutcome {
            active: true,
            error: None,
        })
    }

    async fn start_oneshot(
        &self,
        cycle: Cycle,
        cmd: &ExecCommand,
        env: &BTreeMap<String, String>,
    ) -> Result<StartOutcome> {
        let st = self.run_oneshot(cmd, env, &[]).await?;
        if !st.success() && !cmd.flags.contains(ExecFlags::IGNORE_FAILURE) {
            self.enter(cycle, ActiveState::Failed, "failed").await;
            return Ok(StartOutcome {
                active: false,
                error: Some(format!("oneshot exit {st:?}")),
            });
        }
        let active = self.svc.remain_after_exit;
        let state = if active {
            ActiveState::Active
        } else {
            ActiveState::Inactive
        };
        self.enter(cycle, state, "dead").await;

        for c in &self.svc.exec_start_post {
            let _ = self.run_oneshot(c, env, &[]).await;
        }
        Ok(StartOutcome {
            active,
            error: None,
        })
    }

    async fn start_forking(
        &self,
        cycle: Cycle,
        cmd: &ExecCommand,
        env: &BTreeMap<String, String>,
    ) -> Result<StartOutcome> {
        let mut command = build_command(&self.unit.to_string(), cmd, &self.svc, env, &[])?;
        let mut child = command
            .spawn()
            .with_context(|| format!("spawn {}", cmd.program))?;
        setup_journal_loggers(&mut child, &self.svc, &self.unit.to_string());
        // Wait for original to exit.
        let _ = child.wait().await;
        // Then read PIDFile (with retry).
        let timeout = self
            .svc
            .timeout_start_sec
            .map(|d| d.as_std())
            .unwrap_or(Duration::from_secs(90));
        if let Some(pf) = self.svc.pid_file.as_deref() {
            let deadline = Instant::now() + timeout;
            if let Some(pid) = read_with_retry(pf, deadline).await {
                if !self.claim_main(cycle, pid, None).await {
                    return Ok(StartOutcome::overtaken());
                }
            } else if !self.svc.guess_main_pid {
                self.enter(cycle, ActiveState::Failed, "failed").await;
                return Ok(StartOutcome {
                    active: false,
                    error: Some("PIDFile not produced in TimeoutStartSec".into()),
                });
            }
        }
        self.enter(cycle, ActiveState::Active, "running").await;
        for c in &self.svc.exec_start_post {
            let _ = self.run_oneshot(c, env, &[]).await;
        }
        Ok(StartOutcome {
            active: true,
            error: None,
        })
    }

    async fn start_notify(
        &self,
        cycle: Cycle,
        cmd: &ExecCommand,
        env: &BTreeMap<String, String>,
        extra_env: &[(String, String)],
        sock: tokio::net::UnixDatagram,
    ) -> Result<StartOutcome> {
        let mut command = build_command(&self.unit.to_string(), cmd, &self.svc, env, extra_env)?;
        let mut child = command
            .spawn()
            .with_context(|| format!("spawn {}", cmd.program))?;
        setup_journal_loggers(&mut child, &self.svc, &self.unit.to_string());
        let pid = child.id().context("the program ended before it had a pid")? as i32;
        if !self.claim_main(cycle, pid, Some(child)).await {
            return Ok(StartOutcome::overtaken());
        }

        // Wait for READY=1 with TimeoutStartSec.
        let timeout = self
            .svc
            .timeout_start_sec
            .map(|d| d.as_std())
            .unwrap_or(Duration::from_secs(90));
        let deadline = Instant::now() + timeout;
        loop {
            let mut buf = [0u8; 4096];
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(StartOutcome {
                    active: false,
                    error: Some("Timed out waiting for READY=1".into()),
                });
            }
            let n = match tokio::time::timeout(remaining, sock.recv(&mut buf)).await {
                Ok(Ok(n)) => n,
                Ok(Err(e)) => {
                    return Ok(StartOutcome {
                        active: false,
                        error: Some(format!("notify recv: {e}")),
                    });
                }
                Err(_) => {
                    return Ok(StartOutcome {
                        active: false,
                        error: Some("Timed out waiting for READY=1".into()),
                    });
                }
            };
            let msg = NotifyMessage::parse(&buf[..n]);
            if let Some(pid) = msg.main_pid {
                *self.main_pid.lock().await = Some(pid);
            }
            if let Some(s) = msg.status {
                *self.status.lock().await = Some(s);
            }
            if msg.ready {
                break;
            }
        }
        self.enter(cycle, ActiveState::Active, "running").await;
        for c in &self.svc.exec_start_post {
            let _ = self.run_oneshot(c, env, &[]).await;
        }
        Ok(StartOutcome {
            active: true,
            error: None,
        })
    }

    /// Run an `Exec*=` synchronously and wait for completion.
    ///
    /// Honors `TimeoutStartSec=`. Per `man systemd.service`:
    ///
    /// > Defaults to `DefaultTimeoutStartSec=` from the manager
    /// > configuration file, except when `Type=oneshot` is used, in which
    /// > case the timeout is disabled by default.
    ///
    /// So `Type=oneshot` services default to no timeout (long-running
    /// backups, migrations, etc. are the canonical use case). Other
    /// service types fall back to 90s, matching systemd's
    /// `DefaultTimeoutStartSec=`.
    pub async fn run_oneshot(
        &self,
        cmd: &ExecCommand,
        env: &BTreeMap<String, String>,
        extra_env: &[(String, String)],
    ) -> Result<ExitStatus> {
        let mut command = build_command(&self.unit.to_string(), cmd, &self.svc, env, extra_env)?;
        let mut child = command
            .spawn()
            .with_context(|| format!("spawn {}", cmd.program))?;
        setup_journal_loggers(&mut child, &self.svc, &self.unit.to_string());
        let timeout = self
            .svc
            .timeout_start_sec
            .map(|d| d.as_std())
            .unwrap_or_else(|| match self.svc.service_type {
                ServiceType::Oneshot => Duration::MAX,
                _ => Duration::from_secs(90),
            });
        match tokio::time::timeout(timeout, child.wait()).await {
            Ok(Ok(st)) => Ok(st),
            Ok(Err(e)) => Err(anyhow!("wait: {e}")),
            Err(_) => {
                // Timeout — kill.
                let _ = child.kill().await;
                Err(anyhow!("oneshot timed out"))
            }
        }
    }

    /// Stop the unit. Runs `ExecStop`, sends `KillSignal` (default `SIGTERM`),
    /// then `SIGKILL` after `TimeoutStopSec`.
    pub async fn stop(&self) -> Result<()> {
        // From here on the supervisor leaves the state to us.
        self.begin_cycle();
        *self.state.lock().await = ActiveState::Deactivating;
        *self.sub.lock().await = "stop".into();
        let env = resolve_environment(&self.svc).context("resolve EnvironmentFile= for stop")?;

        for cmd in self.svc.exec_stop.clone() {
            let _ = self.run_oneshot(&cmd, &env, &[]).await;
        }

        let pid = *self.main_pid.lock().await;
        if let Some(pid) = pid {
            // KillSignal is validated at parse time, so any string here is
            // a known signal name. None means "use the systemd default."
            let signal = match self.svc.kill_signal.as_deref() {
                Some(name) => parse_signal_strict(name)?,
                None => nix::sys::signal::Signal::SIGTERM,
            };
            let first = match self.svc.kill_mode {
                KillMode::Process | KillMode::Mixed => Target::Pid(pid),
                KillMode::ControlGroup => Target::ProcessGroup(pid),
                KillMode::None => Target::None,
            };
            first.send(signal);
            let timeout = self
                .svc
                .timeout_stop_sec
                .unwrap_or(ServiceUnit::DEFAULT_TIMEOUT_STOP_SEC)
                .as_std();
            let child = self.child.lock().await.take();
            let ended = async {
                match child {
                    Some(mut child) => {
                        let _ = child.wait().await;
                    }
                    // The supervisor awaits it, or it is no child of ours.
                    None => gone(Target::Pid(pid)).await,
                }
                if self.svc.kill_mode == KillMode::ControlGroup {
                    gone(first).await;
                }
            };
            let in_time = tokio::time::timeout(timeout, ended).await.is_ok();
            if self.svc.send_sigkill {
                if !in_time {
                    first.send(nix::sys::signal::Signal::SIGKILL);
                }
                if self.svc.kill_mode == KillMode::Mixed {
                    Target::ProcessGroup(pid).send(nix::sys::signal::Signal::SIGKILL);
                }
            }
        }

        for cmd in self.svc.exec_stop_post.clone() {
            let _ = self.run_oneshot(&cmd, &env, &[]).await;
        }

        *self.state.lock().await = ActiveState::Inactive;
        *self.sub.lock().await = "dead".into();
        self.release_main().await;
        Ok(())
    }

    /// End what the main process left behind in its process group when it ended
    /// by itself, so that nothing stands in the way of the next start.
    pub fn kill_leftovers(&self, pid: i32) {
        if self.svc.send_sigkill
            && matches!(self.svc.kill_mode, KillMode::ControlGroup | KillMode::Mixed)
        {
            Target::ProcessGroup(pid).send(nix::sys::signal::Signal::SIGKILL);
        }
    }

    /// `ExecReload` runner (synchronous).
    pub async fn reload(&self) -> Result<()> {
        let env = resolve_environment(&self.svc)?;
        *self.sub.lock().await = "reload".into();
        for cmd in &self.svc.exec_reload {
            let _ = self.run_oneshot(cmd, &env, &[]).await;
        }
        *self.sub.lock().await = "running".into();
        Ok(())
    }

    /// Note a start, automatic or not, for `StartLimitBurst=`.
    pub async fn count_start(&self) {
        let mut starts = self.starts.lock().await;
        starts.push_back(Instant::now());
        while starts.len() > self.start_limit().1 {
            starts.pop_front();
        }
    }

    /// `StartLimitIntervalSec=` and `StartLimitBurst=`. Zero for either means
    /// no limit.
    fn start_limit(&self) -> (Duration, usize) {
        let interval = self
            .svc
            .start_limit_interval_sec
            .unwrap_or(ServiceUnit::DEFAULT_START_LIMIT_INTERVAL_SEC);
        let burst = self
            .svc
            .start_limit_burst
            .unwrap_or(ServiceUnit::DEFAULT_START_LIMIT_BURST);
        (interval.as_std(), burst as usize)
    }

    /// When to start the service again after `end`, if at all.
    pub async fn restart_delay(&self, end: End) -> Option<Duration> {
        let status = match end {
            End::Exited(status) => Some(status),
            End::Vanished | End::NotStarted => None,
        };
        let listed = |list: &[_]| status.is_some_and(|s| is_listed(s, list));
        let wanted = !listed(&self.svc.restart_prevent_exit_status)
            && (listed(&self.svc.restart_force_exit_status)
                || self.svc.restart.should_restart(end.outcome(&self.svc)));
        if !wanted {
            return None;
        }
        // As in systemd, except that only automatic restarts are refused.
        let (interval, burst) = self.start_limit();
        let starts = self.starts.lock().await;
        let recent = starts.iter().filter(|s| s.elapsed() < interval).count();
        if burst > 0 && recent >= burst {
            warn!(
                unit = %self.unit, burst, ?interval,
                "started too often (StartLimitBurst= within StartLimitIntervalSec=); \
                 not restarting it"
            );
            return None;
        }
        Some(self.next_restart_delay(*self.restarts.lock().await))
    }

    /// `RestartSec=`, growing to `RestartMaxDelaySec=` over `RestartSteps=`
    /// restarts if both are set.
    fn next_restart_delay(&self, restarts: u32) -> Duration {
        let base = self.svc.restart_sec.as_std();
        let steps = self.svc.restart_steps;
        match self.svc.restart_max_delay_sec {
            Some(systeml_unit::SdDuration::Finite(max))
                if steps > 0 && restarts > 0 && !base.is_zero() && base < max =>
            {
                if restarts >= steps {
                    return max;
                }
                let growth = max.as_secs_f64() / base.as_secs_f64();
                base.mul_f64(growth.powf(f64::from(restarts) / f64::from(steps)))
            }
            _ => base,
        }
    }
}

/// Whether an `*ExitStatus=` list names this wait-status.
fn is_listed(status: ExitStatus, list: &[systeml_unit::ExitStatus]) -> bool {
    list.iter().any(|entry| match entry {
        systeml_unit::ExitStatus::Code(code) => status.code() == Some(i32::from(*code)),
        systeml_unit::ExitStatus::Signal(name) => signal_name(status) == Some(name),
    })
}

fn signal_name(status: ExitStatus) -> Option<&'static str> {
    let signal = nix::sys::signal::Signal::try_from(status.signal()?).ok()?;
    Some(signal.as_str())
}

/// Convert a wait-status into `ProcessOutcome` per `SuccessExitStatus=`. Like
/// systemd, take a long-running service that ends by one of the usual requests
/// to end as successful.
pub fn classify_exit(status: ExitStatus, svc: &ServiceUnit) -> ProcessOutcome {
    let asked_to_end = svc.service_type != ServiceType::Oneshot
        && matches!(
            signal_name(status),
            Some("SIGHUP" | "SIGINT" | "SIGTERM" | "SIGPIPE")
        );
    if status.success() || asked_to_end || is_listed(status, &svc.success_exit_status) {
        ProcessOutcome::ExitedSuccess
    } else if status.core_dumped() {
        ProcessOutcome::CoreDumped
    } else if status.signal().is_some() {
        ProcessOutcome::Signaled
    } else {
        ProcessOutcome::ExitedNonZero
    }
}

/// Where to direct a kill signal.
#[derive(Debug, Clone, Copy)]
enum Target {
    Pid(i32),
    ProcessGroup(i32),
    None,
}

impl Target {
    /// Signal it. That there is nothing to signal (any more) is no failure.
    fn send(self, signal: nix::sys::signal::Signal) {
        let _ = self.kill(Some(signal));
    }

    fn exists(self) -> bool {
        !matches!(self, Self::None) && self.kill(None).is_ok()
    }

    fn kill(self, signal: Option<nix::sys::signal::Signal>) -> nix::Result<()> {
        match self {
            Self::None => Ok(()),
            Self::Pid(p) => nix::sys::signal::kill(nix::unistd::Pid::from_raw(p), signal),
            Self::ProcessGroup(p) => {
                nix::sys::signal::killpg(nix::unistd::Pid::from_raw(p), signal)
            }
        }
    }
}

/// Translate a validated KillSignal string into a `nix::Signal`. The unit
/// parser rejects unknown names, so any string reaching here was accepted
/// — but we still error rather than fall back to SIGTERM if a logic gap
/// lets an unknown name through.
fn parse_signal_strict(name: &str) -> Result<nix::sys::signal::Signal> {
    use nix::sys::signal::Signal::*;
    Ok(match name {
        "SIGTERM" => SIGTERM,
        "SIGKILL" => SIGKILL,
        "SIGINT" => SIGINT,
        "SIGHUP" => SIGHUP,
        "SIGUSR1" => SIGUSR1,
        "SIGUSR2" => SIGUSR2,
        "SIGQUIT" => SIGQUIT,
        "SIGABRT" => SIGABRT,
        other => return Err(anyhow!("unknown signal name: {other}")),
    })
}

/// Wait until nothing is left to signal.
async fn gone(target: Target) {
    while target.exists() {
        sleep(Duration::from_millis(50)).await;
    }
}

// Suppress lints from unused imports under cfg gating.
#[allow(unused_imports)]
use StandardStream as _;

#[cfg(test)]
mod tests {
    use super::*;
    use systeml_unit::exec::ExecCommand;
    use systeml_unit::name::UnitName;
    use systeml_unit::service::{ServiceType, ServiceUnit};

    fn unit_name(s: &str) -> UnitName {
        s.parse().unwrap()
    }

    /// Locate a binary on PATH. Used to skip cleanly when the build sandbox
    /// has neither `/bin/X` nor a discoverable path.
    fn find_in_path(name: &str) -> Option<String> {
        let path = std::env::var_os("PATH")?;
        for d in std::env::split_paths(&path) {
            let p = d.join(name);
            if p.is_file() {
                return Some(p.to_string_lossy().into_owned());
            }
        }
        let common = format!("/bin/{name}");
        if std::path::Path::new(&common).is_file() {
            return Some(common);
        }
        let common = format!("/usr/bin/{name}");
        if std::path::Path::new(&common).is_file() {
            return Some(common);
        }
        None
    }

    fn runner(definition: &str) -> Arc<ServiceRunner> {
        let source = format!("[Service]\nExecStart=/bin/true\n{definition}");
        let parsed =
            systeml_unit::parse_unit_str(unit_name("policy.service"), &source, None).unwrap();
        let systeml_unit::UnitTypeData::Service(svc) = parsed.unit.kind else {
            panic!("not a service")
        };
        ServiceRunner::new(unit_name("policy.service"), svc)
    }

    #[tokio::test]
    async fn restart_policy_by_exit() {
        let code = |c: i32| End::Exited(ExitStatus::from_raw(c << 8));
        let signal = |s: i32| End::Exited(ExitStatus::from_raw(s));
        for (definition, end, restarted) in [
            ("Restart=on-failure", code(0), false),
            ("Restart=on-failure", code(1), true),
            ("Restart=on-failure", signal(libc::SIGKILL), true),
            ("Restart=on-failure", signal(libc::SIGTERM), false),
            ("Restart=on-failure", End::NotStarted, true),
            ("Restart=on-failure\nType=oneshot", signal(libc::SIGTERM), true),
            ("Restart=on-failure\nSuccessExitStatus=1 SIGKILL", code(1), false),
            ("Restart=on-failure\nSuccessExitStatus=1 SIGKILL", signal(libc::SIGKILL), false),
            ("Restart=on-failure\nRestartPreventExitStatus=78", code(78), false),
            ("Restart=no\nRestartForceExitStatus=75", code(75), true),
            ("Restart=always", code(0), true),
            ("Restart=no", signal(libc::SIGKILL), false),
        ] {
            let delay = runner(definition).restart_delay(end).await;
            assert_eq!(delay.is_some(), restarted, "{definition:?} after {end:?}");
        }
    }

    #[test]
    fn restart_delay_grows_to_its_maximum() {
        let r = runner("RestartSec=1\nRestartSteps=2\nRestartMaxDelaySec=16");
        let delays: Vec<u64> = (0..4).map(|n| r.next_restart_delay(n).as_secs()).collect();
        assert_eq!(delays, [1, 4, 16, 16]);
        assert_eq!(runner("RestartSec=1").next_restart_delay(9).as_secs(), 1);
    }

    #[tokio::test]
    async fn oneshot_true() {
        let Some(path) = find_in_path("true") else {
            return;
        };
        let svc = ServiceUnit {
            service_type: ServiceType::Oneshot,
            exec_start: vec![ExecCommand::parse(&path).unwrap()],
            standard_output: StandardStream::Null,
            standard_error: StandardStream::Null,
            ..Default::default()
        };
        let r = ServiceRunner::new(unit_name("t.service"), svc);
        let out = r.start().await.unwrap();
        assert!(out.error.is_none());
        // Without remain_after_exit, ends inactive.
        assert_eq!(*r.state.lock().await, ActiveState::Inactive);
    }

    #[tokio::test]
    async fn oneshot_false_fails() {
        let Some(path) = find_in_path("false") else {
            return;
        };
        let svc = ServiceUnit {
            service_type: ServiceType::Oneshot,
            exec_start: vec![ExecCommand::parse(&path).unwrap()],
            standard_output: StandardStream::Null,
            standard_error: StandardStream::Null,
            ..Default::default()
        };
        let r = ServiceRunner::new(unit_name("t.service"), svc);
        let out = r.start().await.unwrap();
        assert!(out.error.is_some());
        assert_eq!(*r.state.lock().await, ActiveState::Failed);
    }

    #[tokio::test]
    async fn simple_starts_active() {
        let Some(path) = find_in_path("sleep") else {
            return;
        };
        let svc = ServiceUnit {
            service_type: ServiceType::Simple,
            exec_start: vec![ExecCommand::parse(&format!("{path} 5")).unwrap()],
            standard_output: StandardStream::Null,
            standard_error: StandardStream::Null,
            ..Default::default()
        };
        let r = ServiceRunner::new(unit_name("t.service"), svc);
        let out = r.start().await.unwrap();
        assert!(out.active);
        assert_eq!(*r.state.lock().await, ActiveState::Active);
        // Tear down.
        r.stop().await.unwrap();
        assert_eq!(*r.state.lock().await, ActiveState::Inactive);
    }
}
