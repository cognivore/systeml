//! Where `systemlctl` looks for the daemon.

use std::process::Command;

/// An empty `XDG_RUNTIME_DIR` counts as unset, as the XDG specification says.
#[test]
fn an_empty_runtime_dir_counts_as_unset() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp
        .path()
        .join(format!("systeml-{}/systeml", nix::unistd::getuid()));
    std::fs::create_dir_all(&dir).unwrap();
    // It exists, so nothing else is tried, and it is no socket, so this fails.
    std::fs::write(dir.join("private"), "").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_systemlctl"))
        .arg("is-system-running")
        .env("XDG_RUNTIME_DIR", "")
        .env("TMPDIR", temp.path())
        .output()
        .unwrap();
    let error = String::from_utf8(output.stderr).unwrap();
    let wanted = format!("bus at {}", dir.join("private").display());
    assert!(error.contains(&wanted), "{error}");
}
