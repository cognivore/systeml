//! A `systemlctl` for the Nix checks, so that they can watch `sd-switch` act
//! without a SystemL daemon. It writes each request down in the file that
//! `FAKE_SYSTEMLCTL_CALLS` names, says on standard output that it did, and
//! refuses a request whose last word is a unit named `broken…`, as the real
//! command refuses a unit that does not come up.

use std::env;
use std::fs::OpenOptions;
use std::io::Write;
use std::process::ExitCode;

/// The status of a refused request. Any status but 0 would do; this one is
/// unlike a shell's own, so a check can tell it was passed on unchanged.
const REFUSED: u8 = 5;
/// The check did not say where requests are written down, or the file cannot
/// be written.
const MISUSED: u8 = 64;

fn main() -> ExitCode {
    let request = env::args().skip(1).collect::<Vec<_>>().join(" ");

    let Some(calls) = env::var_os("FAKE_SYSTEMLCTL_CALLS") else {
        eprintln!(
            "fake systemlctl: FAKE_SYSTEMLCTL_CALLS names no file, so the request `{request}` \
             cannot be written down. Set it to the file the check reads."
        );
        return ExitCode::from(MISUSED);
    };
    let written = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&calls)
        .and_then(|mut file| writeln!(file, "{request}"));
    if let Err(cause) = written {
        eprintln!(
            "fake systemlctl: the request `{request}` could not be written down in {}: {cause}",
            calls.to_string_lossy()
        );
        return ExitCode::from(MISUSED);
    }

    // What the real command says of its own on standard output. `sd-switch`
    // keeps its standard output for the account of what failed, so these words
    // must not arrive there.
    println!("fake systemlctl: {request}");

    let unit = request.rsplit(' ').next().unwrap_or_default();
    if unit.starts_with("broken") {
        eprintln!("fake systemlctl: {unit} did not come up");
        return ExitCode::from(REFUSED);
    }
    ExitCode::SUCCESS
}
