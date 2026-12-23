//! Which process runs a service, noted for the next daemon.
//!
//! Services run in sessions of their own, so they outlive the daemon, whether
//! it crashed or was replaced by a new version. The note in
//! `$XDG_RUNTIME_DIR/systeml/running/<unit>` lets the next daemon take such a
//! service over instead of starting a second copy. It holds the pid and the
//! time the process started, since a pid alone may meanwhile be another's.

#![allow(unsafe_code)]

use std::io;
use std::path::PathBuf;
use systeml_unit::UnitName;

fn path(unit: &UnitName) -> Option<PathBuf> {
    let dir = systeml_unit::search::runtime_dir()?;
    Some(dir.join("systeml/running").join(unit.to_string()))
}

/// The note about process `pid`, or `None` if there is no such process.
fn note(pid: i32) -> Option<String> {
    let (seconds, micros) = started_at(pid)?;
    Some(format!("{pid} {seconds}.{micros:06}\n"))
}

/// Note that `pid` is the main process of `unit`.
pub fn write(unit: &UnitName, pid: i32) -> io::Result<()> {
    let (Some(path), Some(note)) = (path(unit), note(pid)) else {
        return Ok(()); // Nowhere to note it, or it has ended already.
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, note)
}

/// Forget the main process of `unit`.
pub fn remove(unit: &UnitName) {
    if let Some(path) = path(unit) {
        // Without a note there is nothing to forget.
        let _ = std::fs::remove_file(path);
    }
}

/// The noted main process of `unit`, if that very process still runs.
#[must_use]
pub fn running(unit: &UnitName) -> Option<i32> {
    parse_running(&std::fs::read_to_string(path(unit)?).ok()?)
}

fn parse_running(noted: &str) -> Option<i32> {
    let pid = noted.split(' ').next()?.parse().ok().filter(|p| *p > 1)?;
    (note(pid)? == noted).then_some(pid)
}

/// When process `pid` started, in seconds and microseconds.
#[cfg(target_os = "macos")]
fn started_at(pid: i32) -> Option<(u64, u64)> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the kernel writes at most `size` bytes into `info`, and returning
    // `size` means it filled all of it.
    let info = unsafe {
        let written = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        (written == size).then(|| info.assume_init())
    }?;
    Some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

/// Unknown elsewhere, so nothing is noted and nothing is taken over.
#[cfg(not(target_os = "macos"))]
fn started_at(_pid: i32) -> Option<(u64, u64)> {
    None
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;

    #[test]
    fn only_the_very_process_counts_as_running() {
        let me = std::process::id() as i32;
        let mine = note(me).unwrap();
        assert_eq!(parse_running(&mine), Some(me));
        assert_eq!(parse_running(&format!("{me} 1.000000\n")), None);
        for broken in ["", "x", "0 1.000000\n", "-1 1.000000\n", &me.to_string()] {
            assert_eq!(parse_running(broken), None, "{broken:?}");
        }
    }
}
