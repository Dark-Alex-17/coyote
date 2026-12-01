//! Test-only harness hooks on the UI's clock. A debug build reads
//! `COYOTE_TUI_HOTKEY_IDLE_MS` as the modal hotkey gate in milliseconds
//! and `COYOTE_TUI_ELAPSED_OFFSET_SECS` as seconds added to every elapsed
//! time the UI shows, so a pty test neither sleeps through the one-second
//! gate nor waits a real minute for a minutes reading. A release binary
//! compiles the defaults in and never reads either variable.

use super::HOTKEY_IDLE;
use std::time::Duration;

#[cfg(any(debug_assertions, test))]
const HOTKEY_IDLE_ENV: &str = "COYOTE_TUI_HOTKEY_IDLE_MS";
#[cfg(any(debug_assertions, test))]
const ELAPSED_OFFSET_ENV: &str = "COYOTE_TUI_ELAPSED_OFFSET_SECS";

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

#[cfg(debug_assertions)]
fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.trim().parse().ok()
}

#[cfg(all(test, not(debug_assertions)))]
mod tests {
    use super::*;

    /// CI runs this under the `nodebug` profile, the one build where it
    /// exists: with both variables set, a build without debug assertions
    /// still gates hotkeys for the full second and adds nothing to elapsed
    /// times.
    #[test]
    fn a_build_without_debug_assertions_ignores_the_timing_overrides() {
        // SAFETY: CI runs this test alone in its process, so no other
        // thread reads the environment while it is written.
        unsafe {
            std::env::set_var(HOTKEY_IDLE_ENV, "1");
            std::env::set_var(ELAPSED_OFFSET_ENV, "600");
        }
        assert_eq!(hotkey_idle(), Duration::from_secs(1));
        assert_eq!(elapsed_offset(), Duration::ZERO);
    }
}
