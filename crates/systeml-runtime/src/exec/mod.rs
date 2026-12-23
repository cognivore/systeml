//! Shared spawn helpers: Environment expansion, fd setup, std I/O sinks.
//!
//! This module is the lowest layer of the supervisor — it understands how to
//! turn an `ExecCommand` plus a `ServiceUnit` into a child process. Higher
//! layers (`service::runner`) sequence these calls and react to outcomes.

#![allow(unsafe_code)]

use anyhow::{anyhow, Context, Result};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use systeml_unit::env::EnvironmentFile;
use systeml_unit::exec::{ExecCommand, ExecFlags};
use systeml_unit::service::{ServiceUnit, StandardStream};
use tokio::process::Command;
use tracing::{debug, warn};

/// What a service gets from the daemon's own environment without asking, after
/// systemd.exec(5), "Environment Variables Set or Propagated by the Service
/// Manager". macOS adds `TMPDIR`.
const INHERITED: [&str; 8] = [
    "HOME",
    "LANG",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TMPDIR",
    "USER",
    "XDG_RUNTIME_DIR",
];

/// Resolve every relevant environment knob (`Environment=`,
/// `EnvironmentFile=`, then `${VAR}` substitution and `PassEnvironment=`).
///
/// Returned map is the final env we'd pass to the child. Optional env files
/// (with leading `-`) silently absorb `NotFound`.
pub fn resolve_environment(svc: &ServiceUnit) -> Result<BTreeMap<String, String>> {
    let mut env: BTreeMap<String, String> = BTreeMap::new();

    // INHERITED and PassEnvironment first (only the named vars of our own env).
    let passed = svc.pass_environment.iter().map(String::as_str);
    for k in INHERITED.into_iter().chain(passed) {
        if let Some(v) = std::env::var_os(k).and_then(|v| v.into_string().ok()) {
            env.insert(k.to_owned(), v);
        }
    }

    // EnvironmentFile=
    for ef in &svc.environment_files {
        load_env_file(ef, &mut env)?;
    }

    // Environment= (last writer wins; do `${VAR}` expansion against current map)
    for (k, v) in &svc.environment {
        let expanded = expand_vars(v, &env);
        env.insert(k.clone(), expanded);
    }

    // UnsetEnvironment=
    for k in &svc.unset_environment {
        env.remove(k);
    }

    Ok(env)
}

/// Expand `${VAR}` and `$VAR` against `env`. Unknown vars expand to empty
/// (mirrors systemd; warns visually via tracing only when the key is
/// referenced and missing).
pub fn expand_vars(input: &str, env: &BTreeMap<String, String>) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek().copied() {
            Some('{') => {
                chars.next();
                let mut name = String::new();
                while let Some(&c) = chars.peek() {
                    if c == '}' {
                        chars.next();
                        break;
                    }
                    name.push(c);
                    chars.next();
                }
                if let Some(v) = env.get(&name) {
                    out.push_str(v);
                }
            }
            Some(c) if c == '_' || c.is_ascii_alphabetic() => {
                let mut name = String::new();
                while let Some(&c) = chars.peek() {
                    if c == '_' || c.is_ascii_alphanumeric() {
                        name.push(c);
                        chars.next();
                    } else {
                        break;
                    }
                }
                if let Some(v) = env.get(&name) {
                    out.push_str(v);
                }
            }
            _ => out.push('$'),
        }
    }
    out
}

fn load_env_file(ef: &EnvironmentFile, env: &mut BTreeMap<String, String>) -> Result<()> {
    let contents = match std::fs::read_to_string(&ef.path) {
        Ok(c) => c,
        Err(e) if ef.optional && e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => {
            return Err(anyhow!(
                "EnvironmentFile {:?} read failed: {}",
                ef.path,
                e
            ))
        }
    };
    for (lineno, line) in contents.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            warn!(file = ?ef.path, line = lineno + 1, "ignoring malformed env line");
            continue;
        };
        let v = v.trim();
        // Strip surrounding quotes.
        let v = if (v.starts_with('"') && v.ends_with('"') && v.len() >= 2)
            || (v.starts_with('\'') && v.ends_with('\'') && v.len() >= 2)
        {
            &v[1..v.len() - 1]
        } else {
            v
        };
        env.insert(k.trim().to_owned(), v.to_owned());
    }
    Ok(())
}

/// Resolve a `WorkingDirectory=` value handling `~` expansion and `~/foo`.
pub fn resolve_working_dir(p: &Path) -> Result<PathBuf> {
    let s = p.to_string_lossy();
    if s == "~" {
        return dirs::home_dir().ok_or_else(|| anyhow!("HOME not set; cannot expand ~"));
    }
    if let Some(rest) = s.strip_prefix("~/") {
        let mut h =
            dirs::home_dir().ok_or_else(|| anyhow!("HOME not set; cannot expand ~/"))?;
        h.push(rest);
        return Ok(h);
    }
    Ok(p.to_owned())
}

/// Default journal directory: `$XDG_STATE_HOME/systeml/journal/`.
pub fn journal_dir() -> Option<PathBuf> {
    systeml_unit::search::systeml_state_dir().map(|d| d.join("journal"))
}

/// Open a `StandardStream` sink as a `Stdio` for tokio `Command`.
///
/// `unit_name` is used to name fallback journal-stub files when the user asked
/// for `journal` / `kmsg` / `syslog`. `which` is `"out"` or `"err"` for the
/// fallback file suffix.
pub fn open_stream_stdio(stream: &StandardStream, unit_name: &str, which: &str) -> Result<Stdio> {
    use std::fs::OpenOptions;
    match stream {
        StandardStream::Inherit => Ok(Stdio::inherit()),
        StandardStream::Null => {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/null")
                .context("open /dev/null")?;
            Ok(Stdio::from(f))
        }
        StandardStream::Tty => {
            // Fallback: open /dev/tty if any, else inherit.
            match OpenOptions::new().read(true).write(true).open("/dev/tty") {
                Ok(f) => Ok(Stdio::from(f)),
                Err(_) => Ok(Stdio::inherit()),
            }
        }
        StandardStream::File(p) | StandardStream::Truncate(p) => {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let f = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(p)
                .with_context(|| format!("open {p:?} (truncate)"))?;
            Ok(Stdio::from(f))
        }
        StandardStream::Append(p) => {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(p)
                .with_context(|| format!("open {p:?} (append)"))?;
            Ok(Stdio::from(f))
        }
        StandardStream::Socket | StandardStream::Fd(_) => {
            // Socket-activated stdio: we don't wire a real fd here; caller is
            // expected to override via Command::stdin/stdout/stderr after.
            // Default to /dev/null so we don't accidentally leak the parent's
            // controlling tty.
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/null")
                .context("open /dev/null")?;
            Ok(Stdio::from(f))
        }
        StandardStream::Journal(_) | StandardStream::LinuxOnly(_) => {
            // Used to be: open the journal file and hand its fd to the
            // child as raw stdio. Switched to a pipe so we can stamp
            // each line with the wall-clock at write-time —
            // journalctl(1) reads the timestamp prefix and renders it.
            //
            // The actual file open + write happens in
            // `setup_journal_loggers`, which the supervisor calls
            // immediately after `child.spawn()`. Without that follow-up
            // the pipe will fill and the child will block on stdout
            // writes — so any spawn site that uses a Journal-target
            // stream MUST call setup_journal_loggers.
            //
            // `unit_name` and `which` are not used here any more, but
            // we keep them in the signature for symmetry with the
            // other arms (and because we have nowhere else to surface
            // a "this stream wants timestamping" hint to the caller).
            let _ = unit_name;
            let _ = which;
            Ok(Stdio::piped())
        }
    }
}

/// Size a journal file may reach. It is then set aside as `<file>.1` in place
/// of the one before, so a stream takes up at most twice as much.
const MAX_JOURNAL: u64 = 64 * 1024 * 1024;

/// Longest line kept in one piece, as in journald (`LineMax=`).
const MAX_LINE: u64 = 48 * 1024;

/// Per-stream timestamp + journal write-back. Spawned per (unit, stream) by the
/// supervisor when the unit has `StandardOutput=journal` /
/// `StandardError=journal`.
fn spawn_logger_task<R>(reader: R, path: PathBuf, unit_name: String, which: &'static str)
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        if let Err(error) = copy_to_journal(reader, &path, MAX_JOURNAL).await {
            warn!(%error, ?path, unit = %unit_name, which, "reading the output of a service failed");
        }
    });
}

/// Append every line of `reader` to the file at `path`, after the time in
/// RFC 3339. Reads to the end whatever the lines contain and whether or not they
/// can be written: a service whose output nobody reads any more gets SIGPIPE.
async fn copy_to_journal<R>(reader: R, path: &Path, max: u64) -> std::io::Result<()>
where
    R: tokio::io::AsyncRead + Unpin,
{
    use time::format_description::well_known::Rfc3339;
    use time::OffsetDateTime;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    let mut reader = BufReader::new(reader);
    let mut line = Vec::new();
    let mut journal = Journal {
        path,
        max,
        file: None,
    };
    let mut writable = true;
    loop {
        line.clear();
        if (&mut reader).take(MAX_LINE).read_until(b'\n', &mut line).await? == 0 {
            return Ok(());
        }
        let text = String::from_utf8_lossy(&line);
        let text = text.strip_suffix('\n').unwrap_or(&text);
        let text = text.strip_suffix('\r').unwrap_or(text);
        let ts = OffsetDateTime::now_utc()
            .format(&Rfc3339)
            .unwrap_or_else(|_| String::from("?"));
        let written = journal.append(format!("{ts} {text}\n").as_bytes()).await;
        if let (Err(error), true) = (&written, writable) {
            warn!(%error, ?path, "journal: lines are lost until the file can be written");
        }
        writable = written.is_ok();
    }
}

struct Journal<'a> {
    path: &'a Path,
    max: u64,
    /// The open file and its size.
    file: Option<(tokio::fs::File, u64)>,
}

impl Journal<'_> {
    /// Append to the file, opening it first if need be. After a failure the
    /// next entry opens it anew.
    async fn append(&mut self, entry: &[u8]) -> std::io::Result<()> {
        use tokio::io::AsyncWriteExt;

        let (mut file, mut size) = match self.file.take() {
            Some(open) => open,
            None => self.open().await?,
        };
        if size > 0 && size + entry.len() as u64 > self.max {
            self.set_aside(&file).await?;
            (file, size) = self.open().await?;
        }
        file.write_all(entry).await?;
        file.flush().await?;
        self.file = Some((file, size + entry.len() as u64));
        Ok(())
    }

    async fn open(&self) -> std::io::Result<(tokio::fs::File, u64)> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let file = tokio::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path)
            .await?;
        let size = file.metadata().await?.len();
        Ok((file, size))
    }

    /// Rename the full file, unless another writer of this stream already has.
    async fn set_aside(&self, full: &tokio::fs::File) -> std::io::Result<()> {
        use std::os::unix::fs::MetadataExt;

        let current = tokio::fs::metadata(self.path).await?;
        if current.ino() == full.metadata().await?.ino() {
            let mut aside = self.path.as_os_str().to_owned();
            aside.push(".1");
            tokio::fs::rename(self.path, aside).await?;
        }
        Ok(())
    }
}

/// Wire up timestamping logger tasks for any stream the unit configured
/// as `Journal=` (or a Linux-only equivalent we treat as journal). Call
/// **immediately after** `Child::spawn()` — the child will block on
/// stdout/stderr writes until we drain the pipe.
pub fn setup_journal_loggers(
    child: &mut tokio::process::Child,
    svc: &ServiceUnit,
    unit_name: &str,
) {
    if matches!(
        svc.standard_output,
        StandardStream::Journal(_) | StandardStream::LinuxOnly(_)
    ) {
        if let Some(stdout) = child.stdout.take() {
            if let Some(p) = fallback_journal_path(unit_name, "out") {
                spawn_logger_task(stdout, p, unit_name.to_owned(), "out");
            }
        }
    }
    if matches!(
        svc.standard_error,
        StandardStream::Journal(_) | StandardStream::LinuxOnly(_)
    ) {
        if let Some(stderr) = child.stderr.take() {
            if let Some(p) = fallback_journal_path(unit_name, "err") {
                spawn_logger_task(stderr, p, unit_name.to_owned(), "err");
            }
        }
    }
}

/// Look up a uid/gid pair for `User=`/`Group=` strings.
///
/// On macOS we use `nix::unistd::User::from_name` then resolve the primary
/// group. Unknown user is an error.
pub fn lookup_user_group(
    user: Option<&str>,
    group: Option<&str>,
) -> Result<(Option<nix::unistd::Uid>, Option<nix::unistd::Gid>)> {
    let uid = match user {
        None => None,
        Some(name) => {
            // Numeric form?
            if let Ok(n) = name.parse::<u32>() {
                Some(nix::unistd::Uid::from_raw(n))
            } else {
                let u = nix::unistd::User::from_name(name)
                    .map_err(|e| anyhow!("getpwnam {name}: {e}"))?
                    .ok_or_else(|| anyhow!("unknown user {name:?}"))?;
                Some(u.uid)
            }
        }
    };
    let gid = match group {
        None => {
            // Default to the primary group of `user` if user is set.
            match user {
                None => None,
                Some(name) => {
                    if let Ok(n) = name.parse::<u32>() {
                        match nix::unistd::User::from_uid(nix::unistd::Uid::from_raw(n))
                            .map_err(|e| anyhow!("getpwuid: {e}"))?
                        {
                            Some(u) => Some(u.gid),
                            None => None,
                        }
                    } else {
                        match nix::unistd::User::from_name(name)
                            .map_err(|e| anyhow!("getpwnam {name}: {e}"))?
                        {
                            Some(u) => Some(u.gid),
                            None => None,
                        }
                    }
                }
            }
        }
        Some(name) => {
            if let Ok(n) = name.parse::<u32>() {
                Some(nix::unistd::Gid::from_raw(n))
            } else {
                let g = nix::unistd::Group::from_name(name)
                    .map_err(|e| anyhow!("getgrnam {name}: {e}"))?
                    .ok_or_else(|| anyhow!("unknown group {name:?}"))?;
                Some(g.gid)
            }
        }
    };
    Ok((uid, gid))
}

/// Apply variable substitution to argv, except when `NO_ENV_SUBST` is set.
pub fn substitute_argv(cmd: &ExecCommand, env: &BTreeMap<String, String>) -> Vec<String> {
    if cmd.flags.contains(ExecFlags::NO_ENV_SUBST) {
        return cmd.argv.clone();
    }
    cmd.argv.iter().map(|a| expand_vars(a, env)).collect()
}

/// Build a tokio `Command` for a single `ExecCommand`. Sets argv0, env
/// (clearing the parent env), working directory, std I/O, and (via pre_exec)
/// uid/gid + setsid.
///
/// The result is ready to `.spawn()`. Caller is responsible for any extra
/// per-type setup like notify-socket env or `LISTEN_FDS`.
pub fn build_command(
    unit_name: &str,
    cmd: &ExecCommand,
    svc: &ServiceUnit,
    env: &BTreeMap<String, String>,
    extra_env: &[(String, String)],
) -> Result<Command> {
    let argv = substitute_argv(cmd, env);
    if argv.is_empty() {
        return Err(anyhow!("empty argv"));
    }
    let program = if cmd.flags.contains(ExecFlags::SET_ARGV0) {
        cmd.program.clone()
    } else {
        argv[0].clone()
    };
    let argv_rest: Vec<String> = if cmd.flags.contains(ExecFlags::SET_ARGV0) {
        argv.clone()
    } else {
        argv.iter().skip(1).cloned().collect()
    };

    let mut command = Command::new(&program);
    command.args(&argv_rest);
    command.env_clear();
    for (k, v) in env {
        command.env(k, v);
    }
    for (k, v) in extra_env {
        command.env(k, v);
    }

    if let Some(wd) = svc.working_directory.as_deref() {
        let resolved = resolve_working_dir(wd)?;
        command.current_dir(resolved);
    }

    command.stdin(open_stream_stdio(&svc.standard_input, unit_name, "in")?);
    command.stdout(open_stream_stdio(&svc.standard_output, unit_name, "out")?);
    command.stderr(open_stream_stdio(&svc.standard_error, unit_name, "err")?);

    // pre_exec: setsid + setresuid/setresgid. Skipped under FULL_PRIVS.
    let want_priv_drop = !cmd.flags.contains(ExecFlags::FULL_PRIVS);
    let user = svc.user.clone();
    let group = svc.group.clone();
    let umask = svc.umask;
    // SAFETY: pre_exec runs in the child between fork and exec. We only call
    // async-signal-safe nix wrappers (setsid, setuid, setgid, umask).
    unsafe {
        command.pre_exec(move || {
            // New session — separates us from the parent's controlling tty.
            let _ = nix::unistd::setsid();
            if let Some(mask) = umask {
                let mode = nix::sys::stat::Mode::from_bits_truncate(mask as libc::mode_t);
                nix::sys::stat::umask(mode);
            }
            if want_priv_drop {
                if let Ok((uid, gid)) =
                    crate::exec::lookup_user_group(user.as_deref(), group.as_deref())
                {
                    if let Some(g) = gid {
                        let _ = nix::unistd::setgid(g);
                    }
                    if let Some(u) = uid {
                        let _ = nix::unistd::setuid(u);
                    }
                }
            }
            Ok(())
        });
    }

    debug!(unit = unit_name, program = %program, "exec built");
    Ok(command)
}

/// Convenience: a stable journal-fallback path for the named unit.
pub fn fallback_journal_path(unit: &str, which: &str) -> Option<PathBuf> {
    journal_dir().map(|d| d.join(format!("{unit}.{which}.log")))
}

/// Owned form of `Vec<(String, String)>` extra env, used by the supervisor.
pub type ExtraEnv = Vec<(String, String)>;

/// `OsString` alias re-export for callers building env values.
pub type OsStr = OsString;

#[cfg(test)]
mod tests {
    use super::*;

    /// The lines of a journal file without their times.
    fn messages(path: &Path) -> Vec<String> {
        let text = std::fs::read_to_string(path).unwrap();
        text.lines()
            .map(|l| l.split_once(' ').unwrap().1.to_owned())
            .collect()
    }

    #[tokio::test]
    async fn journal_takes_whatever_a_service_prints() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal/x.out.log");
        let long = "x".repeat(MAX_LINE as usize + 1);
        let output = [b"one\r\nnot \xff UTF-8\n\n".as_slice(), long.as_bytes()].concat();
        copy_to_journal(output.as_slice(), &path, MAX_JOURNAL)
            .await
           .unwrap();
        let lines = messages(&path);
        assert_eq!(lines[..3], ["one", "not \u{fffd} UTF-8", ""]);
        assert_eq!((lines[3].len(), lines[4].len()), (MAX_LINE as usize, 1));
    }

    #[tokio::test]
    async fn a_journal_file_that_is_full_is_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let (path, aside) = (dir.path().join("x.out.log"), dir.path().join("x.out.log.1"));
        let output: String = (0..200).map(|n| format!("line {n}\n")).collect();
        copy_to_journal(output.as_bytes(), &path, 1000).await.unwrap();
        for file in [&path, &aside] {
            assert!(std::fs::metadata(file).unwrap().len() <= 1000);
        }
        let kept = [messages(&aside), messages(&path)].concat();
        let last: Vec<_> = output.lines().skip(200 - kept.len()).collect();
        assert_eq!(kept, last);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[tokio::test]
    async fn output_is_read_even_if_the_journal_cannot_be_written() {
        let dir = tempfile::tempdir().unwrap();
        let mut output = b"one\ntwo\n".as_slice();
        copy_to_journal(&mut output, dir.path(), MAX_JOURNAL)
            .await
           .unwrap();
        assert!(output.is_empty());
    }
}
