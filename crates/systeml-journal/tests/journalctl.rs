//! `journalctl` on the files the runtime leaves.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Command, Stdio};

fn journalctl(state: &Path, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_journalctl"));
    command
        .args(["-u", "x.service", "-o", "cat"])
        .args(args)
        .env("XDG_STATE_HOME", state);
    command
}

/// A state directory whose stream was set aside once.
fn state() -> tempfile::TempDir {
    let state = tempfile::tempdir().unwrap();
    let dir = state.path().join("systeml/journal");
    fs::create_dir_all(&dir).unwrap();
    let time = "2026-12-23T10:00:00Z";
    fs::write(dir.join("x.service.out.log.1"), format!("{time} a\n{time} b\n")).unwrap();
    let present = [format!("{time} not ").as_bytes(), b"\xff UTF-8\n"].concat();
    fs::write(dir.join("x.service.out.log"), present).unwrap();
    state
}

#[test]
fn prints_what_was_set_aside_first() {
    let state = state();
    for (args, wanted) in [
        (vec![], "a\nb\nnot \u{fffd} UTF-8\n"),
        (vec!["-n", "2"], "b\nnot \u{fffd} UTF-8\n"),
        (vec!["-n", "0"], ""),
    ] {
        let output = journalctl(state.path(), &args).output().unwrap();
        assert_eq!(String::from_utf8(output.stdout).unwrap(), wanted, "{args:?}");
    }
}

#[test]
fn follows_into_the_next_file() {
    let state = state();
    let path = state.path().join("systeml/journal/x.service.out.log");
    let mut child = journalctl(state.path(), &["-f", "-n", "1"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut next = || lines.next().unwrap().unwrap();
    assert_eq!(next(), "not \u{fffd} UTF-8");
    let mut file = fs::File::options().append(true).open(&path).unwrap();
    writeln!(file, "last here").unwrap();
    fs::rename(&path, path.with_extension("log.1")).unwrap();
    fs::write(&path, "first there\n").unwrap();
    assert_eq!((next(), next()), ("last here".into(), "first there".into()));
    child.kill().unwrap();
    child.wait().unwrap();
}
