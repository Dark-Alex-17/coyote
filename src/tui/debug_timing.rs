//! Test-only harness hooks on the UI's clock. A debug build reads
//! `COYOTE_TUI_HOTKEY_IDLE_MS` as the modal hotkey gate in milliseconds,
//! `COYOTE_TUI_ELAPSED_OFFSET_SECS` as seconds added to the elapsed
//! times recomputed on every frame (running rows, the Working and Thinking
//! status and the roster; a settled row keeps the duration it recorded),
//! and `COYOTE_JOB_KILL_GRACE_MS` as how long a cancelled job may take to
//! exit after each signal, so a pty test neither sleeps through the
//! one-second gate, waits a real minute for a minutes reading, nor sits
//! out the full grace of a job that ignores SIGTERM. A build without
//! debug assertions compiles the defaults in and never reads any of the
//! variables.

use super::HOTKEY_IDLE;
use crate::function::jobs::JOB_KILL_GRACE;
use std::time::Duration;

#[cfg(any(debug_assertions, test))]
const HOTKEY_IDLE_ENV: &str = "COYOTE_TUI_HOTKEY_IDLE_MS";
#[cfg(any(debug_assertions, test))]
const ELAPSED_OFFSET_ENV: &str = "COYOTE_TUI_ELAPSED_OFFSET_SECS";
#[cfg(any(debug_assertions, test))]
const JOB_KILL_GRACE_ENV: &str = "COYOTE_JOB_KILL_GRACE_MS";

#[cfg(debug_assertions)]
pub(super) fn hotkey_idle() -> Duration {
    static IDLE: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *IDLE.get_or_init(|| env_number(HOTKEY_IDLE_ENV).map_or(HOTKEY_IDLE, Duration::from_millis))
}

#[cfg(not(debug_assertions))]
pub(super) fn hotkey_idle() -> Duration {
    HOTKEY_IDLE
}

#[cfg(debug_assertions)]
pub(super) fn elapsed_offset() -> Duration {
    static OFFSET: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *OFFSET
        .get_or_init(|| env_number(ELAPSED_OFFSET_ENV).map_or(Duration::ZERO, Duration::from_secs))
}

#[cfg(not(debug_assertions))]
pub(super) fn elapsed_offset() -> Duration {
    Duration::ZERO
}

/// Never longer than [`JOB_KILL_GRACE`]: the exit path's wait for the
/// control tasks is sized from the constant.
#[cfg(debug_assertions)]
pub(crate) fn job_kill_grace() -> Duration {
    static GRACE: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *GRACE.get_or_init(|| {
        env_number(JOB_KILL_GRACE_ENV)
            .map_or(JOB_KILL_GRACE, Duration::from_millis)
            .min(JOB_KILL_GRACE)
    })
}

#[cfg(not(debug_assertions))]
pub(crate) fn job_kill_grace() -> Duration {
    JOB_KILL_GRACE
}

#[cfg(debug_assertions)]
fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

#[cfg(all(test, not(debug_assertions)))]
mod tests {
    use super::*;

    /// Exists only in a build without debug assertions (CI's `nodebug`
    /// profile, or `cargo test --release`): with every variable set, it
    /// still gates hotkeys for the full second, adds nothing to elapsed
    /// times and gives a cancelled job the full kill grace.
    #[test]
    #[serial_test::serial]
    fn a_build_without_debug_assertions_ignores_the_timing_overrides() {
        let prev_idle = std::env::var_os(HOTKEY_IDLE_ENV);
        let prev_offset = std::env::var_os(ELAPSED_OFFSET_ENV);
        let prev_grace = std::env::var_os(JOB_KILL_GRACE_ENV);
        // SAFETY: `serial` keeps the other environment-writing tests from
        // running while this one writes, and the values are put back below.
        unsafe {
            std::env::set_var(HOTKEY_IDLE_ENV, "1");
            std::env::set_var(ELAPSED_OFFSET_ENV, "600");
            std::env::set_var(JOB_KILL_GRACE_ENV, "1");
        }
        let idle = hotkey_idle();
        let offset = elapsed_offset();
        let grace = job_kill_grace();
        // SAFETY: as above.
        unsafe {
            for (name, prev) in [
                (HOTKEY_IDLE_ENV, prev_idle),
                (ELAPSED_OFFSET_ENV, prev_offset),
                (JOB_KILL_GRACE_ENV, prev_grace),
            ] {
                match prev {
                    Some(v) => std::env::set_var(name, v),
                    None => std::env::remove_var(name),
                }
            }
        }
        assert_eq!(idle, Duration::from_secs(1));
        assert_eq!(offset, Duration::ZERO);
        assert_eq!(grace, Duration::from_secs(5));
    }
}
