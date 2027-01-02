use super::line_editor_reading;
use anyhow::Result;
use crossterm::event::{self, Event, KeyCode, KeyModifiers};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub type AbortSignal = Arc<AbortSignalInner>;

pub struct AbortSignalInner {
    ctrlc: AtomicBool,
    ctrld: AtomicBool,
}

pub fn create_abort_signal() -> AbortSignal {
    AbortSignalInner::new()
}

impl AbortSignalInner {
    pub fn new() -> AbortSignal {
        Arc::new(Self {
            ctrlc: AtomicBool::new(false),
            ctrld: AtomicBool::new(false),
        })
    }

    pub fn aborted(&self) -> bool {
        if self.aborted_ctrlc() {
            return true;
        }
        if self.aborted_ctrld() {
            return true;
        }
        false
    }

    pub fn aborted_ctrlc(&self) -> bool {
        self.ctrlc.load(Ordering::SeqCst)
    }

    pub fn aborted_ctrld(&self) -> bool {
        self.ctrld.load(Ordering::SeqCst)
    }

    pub fn reset(&self) {
        self.ctrlc.store(false, Ordering::SeqCst);
        self.ctrld.store(false, Ordering::SeqCst);
    }

    pub fn set_ctrlc(&self) {
        self.ctrlc.store(true, Ordering::SeqCst);
    }

    pub fn set_ctrld(&self) {
        self.ctrld.store(true, Ordering::SeqCst);
    }
}

pub async fn wait_abort_signal(abort_signal: &AbortSignal) {
    loop {
        if abort_signal.aborted() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

/// Completes when the user interrupts: a SIGINT arrives, or the session's turn
/// signal is (or becomes) aborted. Needed because tools run in cooked mode --
/// tokio's global SIGINT handler (installed by the first `ctrl_c()` poll)
/// swallows the signal with nobody listening. On SIGINT, sets ctrl-c on the
/// session signal so the surrounding turn aborts too. With `None`, only the
/// SIGINT arm applies.
pub async fn wait_user_interrupt(session: Option<&AbortSignal>) {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    match session {
        Some(signal) => {
            tokio::select! {
                _ = ctrl_c => signal.set_ctrlc(),
                _ = wait_abort_signal(signal) => {}
            }
        }
        None => ctrl_c.await,
    }
}

/// Completes on SIGINT, latching it onto the session signal when one is
/// present, but never on an already aborted session. A spawned child's
/// collect loop carries no session signal, so a bare SIGINT is not its
/// interrupt: the child keeps waiting on its target and exits only when that
/// target finishes or is cancelled. Must not watch the session flag, since a
/// latched flag would make a select arm ready on every iteration.
pub async fn latch_user_interrupt(session: Option<&AbortSignal>) {
    if tokio::signal::ctrl_c().await.is_err() {
        std::future::pending::<()>().await;
    }
    if let Some(signal) = session {
        signal.set_ctrlc();
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainOutcome {
    pub aborted: bool,
    pub resized: bool,
}

/// Drains queued terminal events until an abort key is seen; `timeout` applies
/// to the first poll only. Stands down while the line editor reads, leaving
/// its keys, Ctrl-C included, in the queue for it.
#[expect(
    clippy::disallowed_methods,
    reason = "polled by the spinner and the REPL stream painter, both replaced under the TUI"
)]
pub fn drain_terminal_events(
    abort_signal: &AbortSignal,
    timeout: Duration,
) -> Result<DrainOutcome> {
    let mut outcome = DrainOutcome::default();
    let mut timeout = timeout;
    while !outcome.aborted && !line_editor_reading() && event::poll(timeout)? {
        timeout = Duration::ZERO;
        classify_event(&event::read()?, abort_signal, &mut outcome);
    }
    Ok(outcome)
}

fn classify_event(event: &Event, abort_signal: &AbortSignal, outcome: &mut DrainOutcome) {
    match event {
        Event::Key(key) => match key.code {
            KeyCode::Char('c') if key.modifiers == KeyModifiers::CONTROL => {
                abort_signal.set_ctrlc();
                outcome.aborted = true;
            }
            KeyCode::Char('d') if key.modifiers == KeyModifiers::CONTROL => {
                abort_signal.set_ctrld();
                outcome.aborted = true;
            }
            _ => {}
        },
        Event::Resize(..) => outcome.resized = true,
        _ => {}
    }
}

pub fn poll_abort_signal(abort_signal: &AbortSignal) -> Result<bool> {
    Ok(drain_terminal_events(abort_signal, Duration::from_millis(25))?.aborted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::utils::LineEditorGuard;
    use crossterm::event::KeyEvent;
    use serial_test::serial;

    #[tokio::test]
    async fn wait_user_interrupt_returns_promptly_on_preset_session_signal() {
        let signal = create_abort_signal();
        signal.set_ctrlc();

        tokio::time::timeout(Duration::from_secs(1), wait_user_interrupt(Some(&signal)))
            .await
            .expect("must return promptly when the session signal is already set");
    }

    #[tokio::test]
    async fn latch_user_interrupt_ignores_an_already_latched_session_signal() {
        let signal = create_abort_signal();
        signal.set_ctrlc();

        let waited = tokio::time::timeout(
            Duration::from_millis(300),
            latch_user_interrupt(Some(&signal)),
        )
        .await;
        assert!(
            waited.is_err(),
            "must keep waiting for SIGINT, not the session flag"
        );
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> Event {
        Event::Key(KeyEvent::new(code, modifiers))
    }

    #[test]
    #[serial]
    fn drain_terminal_events_stands_down_while_the_line_editor_reads() {
        let signal = create_abort_signal();
        let _keyboard = LineEditorGuard::hold();

        let started = std::time::Instant::now();
        let outcome = drain_terminal_events(&signal, Duration::from_secs(5))
            .expect("a held line editor leaves crossterm untouched");

        assert_eq!(outcome, DrainOutcome::default());
        assert!(!signal.aborted());
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "returned without waiting on a poll"
        );
    }

    #[test]
    fn classify_event_ignores_plain_keys_and_notes_resizes() {
        let signal = create_abort_signal();
        let mut outcome = DrainOutcome::default();

        classify_event(
            &key(KeyCode::Char('c'), KeyModifiers::NONE),
            &signal,
            &mut outcome,
        );
        assert_eq!(outcome, DrainOutcome::default());
        assert!(!signal.aborted());

        classify_event(&Event::Resize(80, 24), &signal, &mut outcome);
        assert_eq!(
            outcome,
            DrainOutcome {
                aborted: false,
                resized: true
            }
        );
        assert!(!signal.aborted());
    }

    #[test]
    fn classify_event_ctrl_c_sets_ctrlc_and_aborts() {
        let signal = create_abort_signal();
        let mut outcome = DrainOutcome::default();
        classify_event(
            &key(KeyCode::Char('c'), KeyModifiers::CONTROL),
            &signal,
            &mut outcome,
        );
        assert!(outcome.aborted);
        assert!(!outcome.resized);
        assert!(signal.aborted_ctrlc());
        assert!(!signal.aborted_ctrld());
    }

    #[test]
    fn classify_event_ctrl_d_sets_ctrld_and_aborts() {
        let signal = create_abort_signal();
        let mut outcome = DrainOutcome::default();
        classify_event(
            &key(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &signal,
            &mut outcome,
        );
        assert!(outcome.aborted);
        assert!(!outcome.resized);
        assert!(signal.aborted_ctrld());
        assert!(!signal.aborted_ctrlc());
    }
}
