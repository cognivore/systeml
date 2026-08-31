//! `.timer` activation engine.
//!
//! Persistent state for `Persistent=yes` lives at
//! `$XDG_STATE_HOME/systeml/timers/<name>.timer`. The pure next-fire
//! calculator is in [`systeml_unit::schedule`] so it can be reused
//! without pulling tokio in. The wake-up loop that actually triggers
//! linked services lives in [`firing`].

pub mod firing;

use anyhow::{anyhow, Result};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use systeml_unit::schedule;
use systeml_unit::timer::TimerUnit;
use systeml_unit::UnitName;
use time::OffsetDateTime;

pub use systeml_unit::schedule::next_fire;

/// Where we persist last-fire timestamps.
pub fn state_file(name: &UnitName) -> Option<PathBuf> {
    systeml_unit::search::systeml_state_dir().map(|d| d.join("timers").join(name.filename()))
}

/// Read the last persisted fire timestamp, if any.
pub fn read_last_fire(name: &UnitName) -> Option<OffsetDateTime> {
    let path = state_file(name)?;
    let s = std::fs::read_to_string(&path).ok()?;
    let secs: i64 = s.trim().parse().ok()?;
    OffsetDateTime::from_unix_timestamp(secs).ok()
}

/// Write a fire timestamp atomically.
pub fn write_last_fire(name: &UnitName, t: OffsetDateTime) -> Result<()> {
    let path = state_file(name).ok_or_else(|| anyhow!("no state dir for timers"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, t.unix_timestamp().to_string())?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

/// Compute the next fire time across every `OnCalendar=` plus monotonic
/// triggers (`OnActiveSec`, `OnUnitActiveSec`, …). Returns the *earliest*
/// instant > `now`. `manager_start` is the manager's startup time, used for
/// `OnStartupSec`/`OnBootSec`.
pub fn next_overall(
    now: OffsetDateTime,
    manager_start: OffsetDateTime,
    activated_at: Option<OffsetDateTime>,
    last_unit_active: Option<OffsetDateTime>,
    last_unit_inactive: Option<OffsetDateTime>,
    timer: &TimerUnit,
    last_fire: Option<OffsetDateTime>,
) -> Option<OffsetDateTime> {
    let mut best: Option<OffsetDateTime> = None;

    // Persistent=yes catch-up. systemd.timer(5):
    //
    //   the service unit is triggered immediately if it would have been
    //   triggered at least once during the time when the timer was inactive.
    //
    // Implementation: if a calendar instant happened in the past *after*
    // our last_fire stamp, fire ASAP. We surface it as `now` rather than
    // the past instant itself so the scheduler's `deadline_to_sleep` floor
    // doesn't have to (and the next-fire becomes "0 seconds from now").
    //
    // First-ever activation has `last_fire = None`; in that case we use
    // the manager start time as the anchor. That mirrors systemd's
    // touch-stamp-at-activation behavior with the manager start serving
    // as the implicit "the timer just became active" mtime.
    if timer.persistent {
        let anchor = last_fire.unwrap_or(manager_start);
        for spec in &timer.on_calendar {
            if let Some(prev) = schedule::prev_fire(now, spec) {
                if prev > anchor {
                    best = Some(min_t(best, now));
                    break;
                }
            }
        }
    }

    for spec in &timer.on_calendar {
        if let Some(t) = schedule::next_fire(now, spec, last_fire) {
            best = Some(min_t(best, t));
        }
    }
    if let Some(d) = timer.on_active_sec {
        if let Some(at) = activated_at {
            let t = at + duration(d.as_std());
            if t > now {
                best = Some(min_t(best, t));
            }
        }
    }
    if let Some(d) = timer.on_startup_sec {
        let t = manager_start + duration(d.as_std());
        if t > now {
            best = Some(min_t(best, t));
        }
    }
    if let Some(d) = timer.on_boot_sec {
        // We don't track boot time separately; alias to manager_start.
        let t = manager_start + duration(d.as_std());
        if t > now {
            best = Some(min_t(best, t));
        }
    }
    if let Some(d) = timer.on_unit_active_sec {
        if let Some(la) = last_unit_active {
            let t = la + duration(d.as_std());
            if t > now {
                best = Some(min_t(best, t));
            }
        }
    }
    if let Some(d) = timer.on_unit_inactive_sec {
        if let Some(li) = last_unit_inactive {
            let t = li + duration(d.as_std());
            if t > now {
                best = Some(min_t(best, t));
            }
        }
    }
    best
}

fn duration(d: Duration) -> time::Duration {
    let s = d.as_secs() as i64;
    let n = d.subsec_nanos() as i32;
    time::Duration::new(s, n)
}

fn min_t(a: Option<OffsetDateTime>, b: OffsetDateTime) -> OffsetDateTime {
    match a {
        None => b,
        Some(x) if x < b => x,
        _ => b,
    }
}

/// Convenience: now() at UTC offset (no panic).
pub fn now_utc() -> OffsetDateTime {
    OffsetDateTime::now_utc()
}

/// The machine's UTC offset at `unix`, from libc's timezone database.
///
/// `time`'s own `UtcOffset::current_local_offset()` refuses to answer in a
/// multi-threaded process — it cannot rule out another thread calling
/// `setenv("TZ")` underneath it — and the manager is a tokio program, so it
/// would fail here every time. Nothing in systeml sets `TZ`, so asking libc
/// directly is safe. Falls back to UTC if libc has no answer.
#[allow(unsafe_code)]
pub fn local_offset_at(unix: i64) -> time::UtcOffset {
    // SAFETY: `localtime_r` writes into our own `tm` and, unlike
    // `localtime`, keeps no shared state. `TZ` is never mutated by this
    // process.
    let seconds = unsafe {
        let when = unix as libc::time_t;
        let mut parts: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&when, &mut parts).is_null() {
            return time::UtcOffset::UTC;
        }
        parts.tm_gmtoff
    };
    i32::try_from(seconds)
        .ok()
        .and_then(|s| time::UtcOffset::from_whole_seconds(s).ok())
        .unwrap_or(time::UtcOffset::UTC)
}

/// now(), carrying the machine's *local* UTC offset.
///
/// `OnCalendar=` is local time in systemd unless the expression says
/// otherwise, and every calendar instant in [`systeml_unit::schedule`] is
/// built from the offset of the `now` it is handed. Passing a UTC `now`
/// therefore fired `OnCalendar=14:00:00` at 14:00 UTC — an hour late all
/// summer, and correct only in winter for a UTC+0 machine.
pub fn now_local() -> OffsetDateTime {
    let now = OffsetDateTime::now_utc();
    now.to_offset(local_offset_at(now.unix_timestamp()))
}

/// Compute `tokio::time::Instant` for an absolute `OffsetDateTime`.
/// Returns `Some(Instant)` only if the moment is in the future.
pub fn to_instant(t: OffsetDateTime) -> Option<tokio::time::Instant> {
    let target = SystemTime::UNIX_EPOCH + Duration::from_secs(t.unix_timestamp() as u64);
    let now_sys = SystemTime::now();
    let delta = target.duration_since(now_sys).ok()?;
    let _ = UNIX_EPOCH;
    Some(tokio::time::Instant::now() + delta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use systeml_unit::CalendarSpec;
    use time::macros::datetime;

    #[test]
    fn next_overall_picks_earliest() {
        let mut t = TimerUnit::default();
        t.on_calendar
            .push(CalendarSpec::parse("*-*-* *:*:00").unwrap());
        let now = datetime!(2026-04-27 10:00:30 UTC);
        let n = next_overall(now, now, None, None, None, &t, None).unwrap();
        assert_eq!(n.minute(), 1);
    }

    #[test]
    fn now_local_agrees_with_now_utc_on_the_instant() {
        // Same moment, different offset: only the wall-clock reading of the
        // calendar changes, never the instant itself.
        let local = now_local();
        let utc = OffsetDateTime::now_utc();
        assert!((local.unix_timestamp() - utc.unix_timestamp()).abs() <= 1);
    }

    #[test]
    fn local_offset_is_whole_minutes_and_plausible() {
        let offset = local_offset_at(OffsetDateTime::now_utc().unix_timestamp());
        let seconds = offset.whole_seconds();
        assert!(
            (-18 * 3600..=14 * 3600).contains(&seconds),
            "implausible UTC offset: {seconds}s"
        );
        assert_eq!(seconds % 60, 0, "offsets are whole minutes");
    }

    #[test]
    fn on_calendar_is_read_in_the_offset_of_now() {
        // The regression this guards: `schedule` builds candidate instants
        // from `now.offset()`, so handing it a UTC `now` makes
        // `OnCalendar=14:00:00` fire at 14:00 UTC instead of 14:00 local.
        let mut t = TimerUnit::default();
        t.on_calendar
            .push(CalendarSpec::parse("*-*-* 14:00:00").unwrap());

        let plus_two = time::UtcOffset::from_hms(2, 0, 0).unwrap();
        let now = datetime!(2026-08-31 09:00:00 UTC).to_offset(plus_two);
        let fire = next_overall(now, now, None, None, None, &t, None).unwrap();

        assert_eq!(fire.hour(), 14, "fires at 14:00 in the offset it was given");
        assert_eq!(fire.offset(), plus_two);
        // 14:00+02:00 is 12:00 UTC — an hour earlier than a UTC reading.
        assert_eq!(fire.to_offset(time::UtcOffset::UTC).hour(), 12);
    }
}
