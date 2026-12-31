//! What the daemon does to real processes.
//!
//! Every test runs the `systeml` binary on temporary directories of its own
//! and drives it over its bus socket. Services report through files, and the
//! tests wait for conditions; only `stays_at` waits for a fixed time.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use nix::sys::signal::{kill, killpg, Signal};
use nix::unistd::Pid;

const PATIENCE: Duration = Duration::from_secs(20);

struct Systeml {
    dir: tempfile::TempDir,
    daemon: Child,
}

impl Systeml {
    /// A running daemon that has loaded `units`, given as (file name,
    /// contents). `@` in the contents stands for the test's directory.
    async fn start(units: &[(&str, &str)]) -> Self {
        // Not `$TMPDIR`: a socket path holds only 104 bytes.
        let dir = tempfile::Builder::new()
            .prefix("sml")
            .tempdir_in("/tmp")
            .unwrap();
        for sub in ["run", "state", "home", "config/systemd/user"] {
            fs::create_dir_all(dir.path().join(sub)).unwrap();
        }
        let daemon = spawn_daemon(dir.path());
        let this = Self { dir, daemon };
        for (name, body) in units {
            this.write_unit(name, body);
        }
        this.ready().await;
        this.call("Reload", &()).await;
        this
    }

    /// End the daemon with `signal` and start another in its place.
    async fn replace_daemon(&mut self, signal: Signal) {
        kill(Pid::from_raw(self.daemon.id() as i32), signal).unwrap();
        self.daemon.wait().unwrap();
        self.daemon = spawn_daemon(self.dir.path());
        self.ready().await;
    }

    /// Make `default.target` want a unit, as home-manager does.
    fn enable(&self, unit: &str) {
        let wants = self.unit_path("default.target.wants");
        fs::create_dir_all(&wants).unwrap();
        std::os::unix::fs::symlink(self.unit_path(unit), wants.join(unit)).unwrap();
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn unit_path(&self, name: &str) -> PathBuf {
        self.path("config/systemd/user").join(name)
    }

    fn expand(&self, body: &str) -> String {
        body.replace('@', self.dir.path().to_str().unwrap())
    }

    fn write_unit(&self, name: &str, body: &str) {
        fs::write(self.unit_path(name), self.expand(body)).unwrap();
    }

    /// An executable shell script `name` in the test's directory.
    fn script(&self, name: &str, body: &str) {
        let body = format!("#!/bin/sh\n{}\n", self.expand(body));
        fs::write(self.path(name), body).unwrap();
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(0o755)).unwrap();
    }

    async fn ready(&self) {
        let socket = self.path("run/systeml/private");
        let end = Instant::now() + PATIENCE;
        while tokio::net::UnixStream::connect(&socket).await.is_err() {
            assert!(Instant::now() < end, "no bus socket; log:\n{}", self.log());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn call<B>(&self, method: &str, body: &B) -> zbus::Message
    where
        B: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let socket = self.path("run/systeml/private");
        let stream = tokio::net::UnixStream::connect(socket).await.unwrap();
        let bus = zbus::connection::Builder::unix_stream(stream)
            .p2p()
            .auth_mechanism(zbus::AuthMechanism::External)
            .build()
            .await
            .unwrap();
        bus.call_method(
            None::<&str>,
            "/org/freedesktop/systemd1",
            Some("org.freedesktop.systemd1.Manager"),
            method,
            body,
        )
        .await
        .unwrap_or_else(|e| panic!("{method}: {e}; log:\n{}", self.log()))
    }

    async fn job(&self, method: &str, unit: &str) {
        self.call(method, &(unit, "replace")).await;
    }

    /// `ActiveState/SubState`.
    async fn state(&self, unit: &str) -> String {
        type Row = (
            String,
            String,
            String,
            String,
            String,
            String,
            zbus::zvariant::OwnedObjectPath,
            u32,
            String,
            zbus::zvariant::OwnedObjectPath,
        );
        let reply = self.call("ListUnits", &()).await;
        let rows: Vec<Row> = reply.body().deserialize().unwrap();
        rows.iter()
            .find(|r| r.0 == unit)
            .map_or_else(|| "not loaded".to_owned(), |r| format!("{}/{}", r.3, r.4))
    }

    async fn wait_state(&self, unit: &str, wanted: &str) {
        let end = Instant::now() + PATIENCE;
        loop {
            let state = self.state(unit).await;
            if state == wanted {
                return;
            }
            assert!(
                Instant::now() < end,
                "{unit} is {state}, not {wanted}; log:\n{}",
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    /// The lines services wrote to `name`, once there are at least `n`.
    async fn lines(&self, name: &str, n: usize) -> Vec<String> {
        let end = Instant::now() + PATIENCE;
        loop {
            let lines = self.lines_now(name);
            if lines.len() >= n {
                return lines;
            }
            assert!(
                Instant::now() < end,
                "{name} has {} of {n} lines; log:\n{}",
                lines.len(),
                self.log()
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    fn lines_now(&self, name: &str) -> Vec<String> {
        let text = fs::read_to_string(self.path(name)).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    /// `name` has `n` lines and gets no more. The one place where a test has to
    /// let time pass: that nothing happens shows only over a while.
    async fn stays_at(&self, name: &str, n: usize) {
        self.lines(name, n).await;
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(self.lines_now(name).len(), n, "log:\n{}", self.log());
    }

    /// The `nth` (from 1) pid noted in `name`.
    async fn pid(&self, name: &str, nth: usize) -> i32 {
        self.lines(name, nth).await[nth - 1].parse().unwrap()
    }

    fn log(&self) -> String {
        fs::read_to_string(self.path("daemon.log")).unwrap_or_default()
    }
}

impl Drop for Systeml {
    fn drop(&mut self) {
        let _ = self.daemon.kill();
        let _ = self.daemon.wait();
        // Services run in sessions of their own and note their pids in files.
        for entry in fs::read_dir(self.dir.path()).into_iter().flatten().flatten() {
            if entry.path().extension().is_some_and(|e| e == "pids") {
                let pids = fs::read_to_string(entry.path()).unwrap_or_default();
                for pid in pids.lines().filter_map(|l| l.parse().ok()) {
                    let _ = killpg(Pid::from_raw(pid), Signal::SIGKILL);
                    let _ = kill(Pid::from_raw(pid), Signal::SIGKILL);
                }
            }
        }
    }
}

fn spawn_daemon(dir: &Path) -> Child {
    let log = fs::File::options()
        .create(true)
        .append(true)
        .open(dir.join("daemon.log"))
        .unwrap();
    Command::new(env!("CARGO_BIN_EXE_systeml"))
        .args(["--foreground", "--log-level", "debug"])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", dir.join("home"))
        .env("XDG_CONFIG_HOME", dir.join("config"))
        .env("XDG_STATE_HOME", dir.join("state"))
        .env("XDG_RUNTIME_DIR", dir.join("run"))
        .stdin(Stdio::null())
        .stdout(log.try_clone().unwrap())
        .stderr(log)
        .spawn()
        .unwrap()
}

fn alive(pid: i32) -> bool {
    kill(Pid::from_raw(pid), None).is_ok()
}

async fn gone(pid: i32) {
    let end = Instant::now() + PATIENCE;
    while alive(pid) {
        assert!(Instant::now() < end, "process {pid} is still running");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Runs until it is told to stop, noting its pid in `main.pids`.
const MAIN: &str = "echo $$ >> @/main.pids; while :; do sleep 0.05; done";

#[tokio::test]
async fn a_service_that_ignores_sigterm_is_killed_after_the_timeout() {
    let unit = "[Service]\nExecStart=@/main\nTimeoutStopSec=200ms\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", &format!("trap '' TERM; {MAIN}"));
    s.job("StartUnit", "main.service").await;
    let pid = s.pid("main.pids", 1).await;
    s.job("StopUnit", "main.service").await;
    s.wait_state("main.service", "inactive/dead").await;
    gone(pid).await;
}

#[tokio::test]
async fn services_know_whose_they_are() {
    let unit = "[Service]\nExecStart=@/main\nEnvironment=PATH=/custom:/bin SHELL=/bin/zsh\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", "/usr/bin/env > @/env.tmp; mv @/env.tmp @/env");
    s.job("StartUnit", "main.service").await;
    let env = s.lines("env", 1).await;
    for wanted in ["HOME=@/home", "XDG_RUNTIME_DIR=@/run", "PATH=/custom:/bin", "SHELL=/bin/zsh"] {
        assert!(env.contains(&s.expand(wanted)), "no {wanted} in {env:?}");
    }
    // The rest of the daemon's own environment is not theirs.
    assert!(!env.iter().any(|v| v.starts_with("XDG_STATE_HOME=")), "{env:?}");
}

#[tokio::test]
async fn directives_without_effect_are_reported_once() {
    let unit = "[Service]\nExecStart=/bin/sleep 9\nOOMPolicy=continue\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.call("Reload", &()).await;
    let log = s.log();
    let reports: Vec<_> = log.lines().filter(|l| l.contains("OOMPolicy")).collect();
    assert_eq!(reports.len(), 1, "{log}");
    assert!(reports[0].contains("WARN") && reports[0].contains("main.service"));
}

#[tokio::test]
async fn starting_an_active_service_changes_nothing() {
    let s = Systeml::start(&[("main.service", "[Service]\nExecStart=@/main\n")]).await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    s.pid("main.pids", 1).await;
    s.wait_state("main.service", "active/running").await;
    s.job("StartUnit", "main.service").await;
    s.stays_at("main.pids", 1).await;
}

#[tokio::test]
async fn a_service_that_could_not_start_can_be_started_again() {
    let s = Systeml::start(&[("main.service", "[Service]\nExecStart=@/main\n")]).await;
    s.job("StartUnit", "main.service").await;
    s.wait_state("main.service", "failed/failed").await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    s.wait_state("main.service", "active/running").await;
}

#[tokio::test]
async fn a_service_that_never_reports_ready_is_ended() {
    let unit = "[Service]\nType=notify\nExecStart=@/main\nTimeoutStartSec=2s\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    s.wait_state("main.service", "failed/failed").await;
    gone(s.pid("main.pids", 1).await).await;
}

#[tokio::test]
async fn a_stop_after_a_reload_ends_as_stopped() {
    let s = Systeml::start(&[("main.service", "[Service]\nExecStart=@/main\n")]).await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    let pid = s.pid("main.pids", 1).await;
    s.call("Reload", &()).await;
    s.job("StopUnit", "main.service").await;
    gone(pid).await;
    // Whatever still waits to change the state does so before this reload.
    s.call("Reload", &()).await;
    assert_eq!(s.state("main.service").await, "inactive/dead");
}

#[tokio::test]
async fn a_running_service_whose_unit_file_is_gone_can_be_stopped() {
    let s = Systeml::start(&[("main.service", "[Service]\nExecStart=@/main\n")]).await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    let pid = s.pid("main.pids", 1).await;
    fs::remove_file(s.unit_path("main.service")).unwrap();
    s.call("Reload", &()).await;
    s.job("StopUnit", "main.service").await;
    gone(pid).await;
    s.call("Reload", &()).await;
    assert_eq!(s.state("main.service").await, "not loaded");
}

#[tokio::test]
async fn a_stop_during_the_start_prevents_it() {
    let unit = "[Service]\nExecStartPre=/bin/sleep 0.3\nExecStart=@/main\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    s.job("StopUnit", "main.service").await;
    s.stays_at("main.pids", 0).await;
    assert_eq!(s.state("main.service").await, "inactive/dead");
    // Three starts, of which the last counts.
    for method in ["StartUnit", "RestartUnit", "RestartUnit"] {
        s.job(method, "main.service").await;
    }
    s.wait_state("main.service", "active/running").await;
    gone_but_last(&s).await;
}

/// Wait until, of all the processes that ran `MAIN`, only the last is left.
async fn gone_but_last(s: &Systeml) {
    let end = Instant::now() + PATIENCE;
    loop {
        let pids = s.lines("main.pids", 1).await;
        let alive: Vec<bool> = pids.iter().map(|p| alive(p.parse().unwrap())).collect();
        let (last, earlier) = alive.split_last().unwrap();
        if *last && !earlier.contains(&true) {
            return;
        }
        assert!(Instant::now() < end, "{pids:?}: {alive:?}\n{}", s.log());
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn restart_on_failure_replaces_a_killed_service_after_restart_sec() {
    let unit = "[Service]\nExecStart=@/main\nRestart=on-failure\nRestartSec=400ms\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    let pid = s.pid("main.pids", 1).await;
    s.wait_state("main.service", "active/running").await;
    let killed = Instant::now();
    kill(Pid::from_raw(pid), Signal::SIGKILL).unwrap();
    s.wait_state("main.service", "activating/auto-restart").await;
    s.pid("main.pids", 2).await;
    assert!(killed.elapsed() >= Duration::from_millis(400));
    s.wait_state("main.service", "active/running").await;
}

#[tokio::test]
async fn restart_on_failure_leaves_a_clean_end_alone() {
    let unit = "[Service]\nExecStart=@/main\nRestart=on-failure\nRestartSec=10ms\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", "echo $$ >> @/main.pids");
    s.job("StartUnit", "main.service").await;
    s.wait_state("main.service", "inactive/dead").await;
    s.stays_at("main.pids", 1).await;
    // Someone else's SIGTERM is a clean end too.
    s.script("main", &format!("exec 2>/dev/null; {MAIN}"));
    s.job("StartUnit", "main.service").await;
    kill(Pid::from_raw(s.pid("main.pids", 2).await), Signal::SIGTERM).unwrap();
    s.wait_state("main.service", "inactive/dead").await;
    s.stays_at("main.pids", 2).await;
}

#[tokio::test]
async fn a_service_that_keeps_failing_is_given_up() {
    let always = "[Service]\nExecStart=@/always\nRestart=on-failure\nRestartSec=10ms\n";
    let twice = "[Unit]\nStartLimitBurst=2\n[Service]\nExecStart=@/twice\nRestart=always\n";
    let s = Systeml::start(&[("always.service", always), ("twice.service", twice)]).await;
    s.script("always", "echo $$ >> @/always.pids; exit 3");
    s.script("twice", "echo $$ >> @/twice.pids; exit 3");
    s.job("StartUnit", "always.service").await;
    s.job("StartUnit", "twice.service").await;
    s.wait_state("always.service", "failed/failed").await;
    s.wait_state("twice.service", "failed/failed").await;
    s.stays_at("always.pids", 5).await;
    assert_eq!(s.lines_now("twice.pids").len(), 2);
}

#[tokio::test]
async fn a_stop_prevents_the_automatic_restart() {
    let unit = "[Service]\nExecStart=@/main\nRestart=always\nRestartSec=400ms\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", "echo $$ >> @/main.pids; exit 3");
    s.job("StartUnit", "main.service").await;
    s.wait_state("main.service", "activating/auto-restart").await;
    s.job("StopUnit", "main.service").await;
    s.stays_at("main.pids", 1).await;
    // Nor does a service that ends because of the stop come back, not even
    // when its definition was reloaded in the meantime.
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    s.pid("main.pids", 2).await;
    s.call("Reload", &()).await;
    s.job("StopUnit", "main.service").await;
    s.stays_at("main.pids", 2).await;
    assert_eq!(s.state("main.service").await, "inactive/dead");
}

#[tokio::test]
async fn an_automatic_restart_uses_the_reloaded_definition() {
    let unit = "[Service]\nExecStart=@/main\nRestart=on-failure\nRestartSec=10ms\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    let pid = s.pid("main.pids", 1).await;
    s.wait_state("main.service", "active/running").await;
    s.script("new", "echo $$ >> @/new.pids; while :; do sleep 0.05; done");
    s.write_unit("main.service", &unit.replace("@/main", "@/new"));
    s.call("Reload", &()).await;
    kill(Pid::from_raw(pid), Signal::SIGKILL).unwrap();
    s.pid("new.pids", 1).await;
}

/// A main process with a child in its process group. Each notes its pid, and
/// that it was asked to end; the main process takes a moment to do so.
const FAMILY: &str = r#"
(trap 'echo child >> @/asked; exit' TERM; sh -c 'echo $PPID' >> @/child.pids
 while :; do sleep 0.05; done) &
trap 'echo main >> @/asked; sleep 0.3; exit 0' TERM
echo $$ >> @/main.pids; while :; do sleep 0.05; done"#;

#[tokio::test]
async fn kill_mode_decides_who_is_asked_to_end() {
    for (mode, asked) in [
        ("mixed", vec!["main"]),
        ("control-group", vec!["child", "main"]),
    ] {
        let unit = format!("[Service]\nExecStart=@/main\nKillMode={mode}\n");
        let s = Systeml::start(&[("main.service", &unit)]).await;
        s.script("main", FAMILY);
        s.job("StartUnit", "main.service").await;
        let (main, child) = (s.pid("main.pids", 1).await, s.pid("child.pids", 1).await);
        s.job("StopUnit", "main.service").await;
        gone(main).await;
        gone(child).await;
        let mut lines = s.lines_now("asked");
        lines.sort();
        assert_eq!(lines, asked, "KillMode={mode}");
    }
}

#[tokio::test]
async fn nothing_of_a_killed_service_is_left_when_it_restarts() {
    let unit = "[Service]\nExecStart=@/main\nRestart=on-failure\nKillMode=mixed\n";
    let s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", FAMILY);
    s.job("StartUnit", "main.service").await;
    let (main, child) = (s.pid("main.pids", 1).await, s.pid("child.pids", 1).await);
    s.wait_state("main.service", "active/running").await;
    kill(Pid::from_raw(main), Signal::SIGKILL).unwrap();
    s.pid("main.pids", 2).await;
    gone(child).await;
}

#[tokio::test]
async fn a_new_daemon_takes_over_running_services() {
    let mut s = Systeml::start(&[("main.service", "[Service]\nExecStart=@/main\n")]).await;
    s.script("main", MAIN);
    s.enable("main.service");
    s.job("StartUnit", "main.service").await;
    let pid = s.pid("main.pids", 1).await;
    for signal in [Signal::SIGTERM, Signal::SIGKILL] {
        s.replace_daemon(signal).await;
        assert_eq!(s.state("main.service").await, "active/running");
        s.stays_at("main.pids", 1).await;
        assert!(alive(pid));
    }
    s.job("StopUnit", "main.service").await;
    gone(pid).await;
    // What ended while no daemon looked is started anew.
    s.job("StartUnit", "main.service").await;
    let pid = s.pid("main.pids", 2).await;
    s.wait_state("main.service", "active/running").await;
    kill(Pid::from_raw(s.daemon.id() as i32), Signal::SIGKILL).unwrap();
    s.daemon.wait().unwrap();
    kill(Pid::from_raw(pid), Signal::SIGKILL).unwrap();
    gone(pid).await;
    s.daemon = spawn_daemon(s.dir.path());
    s.ready().await;
    s.pid("main.pids", 3).await;
}

#[tokio::test]
async fn a_taken_over_service_is_restarted_after_a_crash_only() {
    let unit = "[Service]\nExecStart=@/main\nRestart=on-failure\nRestartSec=100ms\n";
    let mut s = Systeml::start(&[("main.service", unit)]).await;
    s.script("main", MAIN);
    s.job("StartUnit", "main.service").await;
    let crashed = s.pid("main.pids", 1).await;
    s.replace_daemon(Signal::SIGKILL).await;
    kill(Pid::from_raw(crashed), Signal::SIGKILL).unwrap();
    let asked_to_end = s.pid("main.pids", 2).await;
    s.wait_state("main.service", "active/running").await;

    s.replace_daemon(Signal::SIGKILL).await;
    kill(Pid::from_raw(asked_to_end), Signal::SIGTERM).unwrap();
    s.wait_state("main.service", "inactive/dead").await;
    s.stays_at("main.pids", 2).await;
}

/// A service may end itself with an error status to be started again: omfp
/// does, with status 76, to move to a newly installed version. The daemon
/// that sees it end may be one that only took the service over, after an
/// update of SystemL, and it must still restart it.
#[tokio::test]
async fn a_taken_over_service_that_ends_itself_with_an_error_is_restarted() {
    let unit = "[Service]\nExecStart=@/main\nRestart=on-failure\nRestartSec=100ms\n";
    let mut s = Systeml::start(&[("main.service", unit)]).await;
    // Ends with status 76 once the file named after its own pid exists.
    s.script(
        "main",
        "echo $$ >> @/main.pids; while [ ! -e @/leave.$$ ]; do sleep 0.05; done; exit 76",
    );
    s.job("StartUnit", "main.service").await;
    let first = s.pid("main.pids", 1).await;
    // As a switch that brings a new SystemL does.
    s.replace_daemon(Signal::SIGTERM).await;
    assert_eq!(s.state("main.service").await, "active/running");
    assert!(alive(first));

    fs::write(s.path(&format!("leave.{first}")), "").unwrap();
    gone(first).await;
    let second = s.pid("main.pids", 2).await;
    assert_ne!(first, second);
    s.wait_state("main.service", "active/running").await;
    assert!(alive(second));
}
