//! Recurring sweeps (design §6): per-root schedules evaluated on a tick,
//! gated on power and free disk. Gates also apply at every executor
//! checkpoint via the engine's pause hook.

use crate::sysinfo;
use cider_ipc::Schedule;
use std::path::Path;

/// Condition gates. Swappable so scheduler logic tests run with fakes.
pub trait Gates: Send + Sync + 'static {
    fn on_ac_power(&self) -> bool;
    fn free_fraction(&self, path: &Path) -> f64;
    fn thermal_ok(&self) -> bool;
    fn low_power_mode(&self) -> bool;

    fn all_pass(&self, path: &Path) -> bool {
        self.on_ac_power()
            && !self.low_power_mode()
            && self.thermal_ok()
            && self.free_fraction(path) >= MIN_FREE_FRACTION
    }
}

pub struct SystemGates;

impl Gates for SystemGates {
    fn on_ac_power(&self) -> bool {
        sysinfo::on_ac_power()
    }

    fn free_fraction(&self, path: &Path) -> f64 {
        sysinfo::volume_info(path)
            .map(|v| v.free_fraction())
            .unwrap_or(0.0)
    }

    fn thermal_ok(&self) -> bool {
        sysinfo::thermal_ok()
    }

    fn low_power_mode(&self) -> bool {
        sysinfo::low_power_mode()
    }
}

/// Minimum free-disk fraction below which sweeps are deferred.
pub const MIN_FREE_FRACTION: f64 = 0.02;
/// Deferral when a gate fails (design: retry 15m → next slot).
pub const DEFER_SECS: i64 = 15 * 60;

/// Is a sweep due now? Pure so it's testable with arbitrary clocks.
/// `Continuous` is time-independent — the watcher decides (see
/// `Engine::scheduler_tick`), so it's never *time*-due here.
pub fn is_due(schedule: Schedule, last_run_at: Option<i64>, now: i64) -> bool {
    match schedule {
        Schedule::Manual | Schedule::Continuous => false,
        Schedule::Interval { hours } => match last_run_at {
            None => true,
            Some(last) => now >= last + i64::from(hours) * 3600,
        },
        Schedule::Daily { hour, minute } => {
            let occurrence = last_occurrence_daily(now, hour, minute);
            now >= occurrence && last_run_at.is_none_or(|last| last < occurrence)
        }
        Schedule::Weekly {
            weekday,
            hour,
            minute,
        } => {
            let occurrence = last_occurrence_weekly(now, weekday, hour, minute);
            now >= occurrence && last_run_at.is_none_or(|last| last < occurrence)
        }
    }
}

fn local_tm(t: i64) -> libc::tm {
    let time = t as libc::time_t;
    let mut tm = unsafe { std::mem::zeroed::<libc::tm>() };
    // SAFETY: time points to a valid time_t; tm is a valid out-pointer.
    unsafe { libc::localtime_r(&time, &mut tm) };
    tm
}

fn epoch_of(mut tm: libc::tm) -> i64 {
    tm.tm_isdst = -1; // let mktime determine DST
    // SAFETY: tm is a valid, initialized struct; mktime normalizes fields.
    unsafe { libc::mktime(&mut tm) as i64 }
}

/// Most recent occurrence of `hour:minute` local time at or before `now`.
fn last_occurrence_daily(now: i64, hour: u8, minute: u8) -> i64 {
    let mut tm = local_tm(now);
    tm.tm_hour = i32::from(hour);
    tm.tm_min = i32::from(minute);
    tm.tm_sec = 0;
    let today = epoch_of(tm);
    if today <= now {
        today
    } else {
        tm.tm_mday -= 1; // mktime normalizes month/year underflow
        epoch_of(tm)
    }
}

/// Most recent occurrence of `weekday hour:minute` (0 = Sunday) at or before `now`.
fn last_occurrence_weekly(now: i64, weekday: u8, hour: u8, minute: u8) -> i64 {
    let mut tm = local_tm(now);
    let days_back = (tm.tm_wday - i32::from(weekday)).rem_euclid(7);
    tm.tm_mday -= days_back;
    tm.tm_hour = i32::from(hour);
    tm.tm_min = i32::from(minute);
    tm.tm_sec = 0;
    let candidate = epoch_of(tm);
    if candidate <= now {
        candidate
    } else {
        tm.tm_mday -= 7;
        epoch_of(tm)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_never_due() {
        assert!(!is_due(Schedule::Manual, None, 1_000_000));
        assert!(!is_due(Schedule::Manual, Some(0), 1_000_000));
    }

    #[test]
    fn interval_due_after_elapsed() {
        let schedule = Schedule::Interval { hours: 2 };
        assert!(is_due(schedule, None, 1000), "never run → due");
        assert!(!is_due(schedule, Some(1000), 1000 + 7199));
        assert!(is_due(schedule, Some(1000), 1000 + 7200));
    }

    #[test]
    fn daily_fires_once_per_occurrence() {
        // Build times through the same localtime/mktime pair the scheduler
        // uses, so the test is timezone-independent.
        let now = 1_700_000_000; // some evening, somewhere
        let mut tm = local_tm(now);
        tm.tm_hour = 3;
        tm.tm_min = 0;
        tm.tm_sec = 0;
        let three_am_today = epoch_of(tm);

        let schedule = Schedule::Daily { hour: 3, minute: 0 };
        // Just before the occurrence with a run yesterday: not due.
        assert!(!is_due(schedule, Some(three_am_today - 100), three_am_today - 1));
        // At/after the occurrence, last run before it: due.
        assert!(is_due(schedule, Some(three_am_today - 100), three_am_today + 1));
        // Already ran after the occurrence: not due again.
        assert!(!is_due(schedule, Some(three_am_today + 10), three_am_today + 3600));
        // Never run: due.
        assert!(is_due(schedule, None, three_am_today + 1));
    }

    #[test]
    fn weekly_fires_once_per_week() {
        let now = 1_700_000_000;
        let tm = local_tm(now);
        let weekday = tm.tm_wday as u8; // today
        let mut occ_tm = tm;
        occ_tm.tm_hour = 0;
        occ_tm.tm_min = 30;
        occ_tm.tm_sec = 0;
        let occurrence = epoch_of(occ_tm);

        let schedule = Schedule::Weekly {
            weekday,
            hour: 0,
            minute: 30,
        };
        if now >= occurrence {
            assert!(is_due(schedule, Some(occurrence - 100), now));
            assert!(!is_due(schedule, Some(occurrence + 100), now));
            // A run one week ago (just after last week's occurrence) is stale.
            assert!(is_due(schedule, Some(occurrence - 7 * 86_400 + 100), now));
        } else {
            // Before today's occurrence, last week's counts.
            assert!(!is_due(schedule, Some(occurrence - 86_400), now));
        }
    }
}
