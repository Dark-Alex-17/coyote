//! The signals that ask the whole process to stop, for any host that owns
//! the process and wants to leave in order rather than die mid-write.

use crate::config::headless_mesh::StopCause;
use crate::utils::AbortSignal;
use anyhow::{Result, anyhow};
use std::pin::pin;
use std::time::Duration;

#[cfg(unix)]
pub(crate) struct Termination {
    term: tokio::signal::unix::Signal,
    hup: tokio::signal::unix::Signal,
    /// SIGINT gets the same orderly leave as SIGTERM. Under the TUI's raw
    /// mode Ctrl+C is a key, so there it can only be a `kill -INT`.
    int: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Termination {
    pub(crate) fn arm() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            term: signal(SignalKind::terminate())?,
            hup: signal(SignalKind::hangup())?,
            int: signal(SignalKind::interrupt())?,
        })
    }

    pub(crate) fn arm_for_tui() -> std::io::Result<Self> {
        Self::arm()
    }

    pub(crate) async fn recv(&mut self) {
        tokio::select! {
            _ = self.term.recv() => {}
            _ = self.hup.recv() => {}
            _ = self.int.recv() => {}
        }
    }

    /// Forgets a SIGINT that landed while the terminal was lent to a child
    /// such as an editor. The child and coyote share the foreground process
    /// group, so a Ctrl+C meant for the child also reaches coyote, where it
    /// would otherwise sit latched and end the session at the next select.
    /// SIGTERM and SIGHUP are addressed to coyote itself and stay latched,
    /// so a kill or a lost terminal while the child runs still quits
    /// afterwards.
    pub(crate) fn discard_pending(&mut self) {
        use futures_util::FutureExt;
        while self.int.recv().now_or_never().flatten().is_some() {}
    }
}

#[cfg(windows)]
pub(crate) enum Termination {
    Armed {
        ctrl_c: tokio::signal::windows::CtrlC,
        ctrl_break: tokio::signal::windows::CtrlBreak,
    },
    /// Never resolves. The TUI takes this on Windows, where its raw console
    /// reads Ctrl+C as a key.
    Inert,
}

#[cfg(windows)]
impl Termination {
    pub(crate) fn arm() -> std::io::Result<Self> {
        use tokio::signal::windows::{ctrl_break, ctrl_c};
        Ok(Self::Armed {
            ctrl_c: ctrl_c()?,
            ctrl_break: ctrl_break()?,
        })
    }

    pub(crate) fn arm_for_tui() -> std::io::Result<Self> {
        Ok(Self::Inert)
    }

    pub(crate) async fn recv(&mut self) {
        match self {
            Self::Armed { ctrl_c, ctrl_break } => {
                tokio::select! {
                    _ = ctrl_c.recv() => {}
                    _ = ctrl_break.recv() => {}
                }
            }
            Self::Inert => std::future::pending().await,
        }
    }

    pub(crate) fn discard_pending(&mut self) {}
}

impl Termination {
    /// A future that resolves on a termination signal, or never when `wanted` is false or the
    /// signals could not be armed. Arms now, before the future is first polled.
    pub(crate) fn stop_signal(wanted: bool) -> impl Future<Output = ()> + Send + 'static {
        // stderr, not the logger: a one-shot run's console log goes to stdout, where it
        // would corrupt `--output json`, and an ACP server's stdout is JSON-RPC only.
        let termination = wanted
            .then(|| {
                Self::arm()
                    .map_err(|err| {
                        eprintln!("Could not arm termination signals, running without them: {err}")
                    })
                    .ok()
            })
            .flatten();
        async move {
            match termination {
                Some(mut termination) => termination.recv().await,
                None => std::future::pending().await,
            }
        }
    }
}

pub(crate) fn aborted_turn() -> anyhow::Error {
    anyhow!("Aborted.")
}

/// Runs `work` to its end unless `signal` resolves first. Then the work is aborted
/// the way Ctrl-C aborts it and gets `abort_wait` to end through its own error path;
/// past that it is dropped, so a turn deaf to the abort cannot hold the exit.
pub(crate) async fn run_until_signal<T>(
    work: impl Future<Output = Result<T>>,
    signal: impl Future<Output = ()>,
    abort_signal: &AbortSignal,
    abort_wait: Duration,
) -> (Result<T>, StopCause) {
    let mut work = pin!(work);
    tokio::select! {
        biased;
        result = &mut work => (result, StopCause::EndOfRun),
        () = signal => {
            abort_signal.set_ctrlc();
            let result = tokio::time::timeout(abort_wait, work)
                .await
                .unwrap_or_else(|_| Err(aborted_turn()));
            (result, StopCause::Signal)
        }
    }
}

#[cfg(test)]
mod run_until_signal_tests {
    use super::*;
    use crate::utils::{create_abort_signal, wait_abort_signal};

    #[tokio::test(start_paused = true)]
    async fn run_until_signal_without_a_signal_is_an_end_of_run() {
        let abort = create_abort_signal();

        let (result, cause) = run_until_signal(
            async { Ok("reply") },
            std::future::pending(),
            &abort,
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(result.unwrap(), "reply");
        assert_eq!(cause, StopCause::EndOfRun);
        assert!(!abort.aborted());
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_signal_aborts_the_work_and_keeps_its_error() {
        let abort = create_abort_signal();
        let work = async {
            wait_abort_signal(&abort).await;
            Err::<(), _>(anyhow!("the turn saw the abort"))
        };

        let (result, cause) =
            run_until_signal(work, async {}, &abort, Duration::from_secs(1)).await;

        assert_eq!(result.unwrap_err().to_string(), "the turn saw the abort");
        assert_eq!(cause, StopCause::Signal);
        assert!(abort.aborted_ctrlc());
    }

    #[tokio::test(start_paused = true)]
    async fn run_until_signal_gives_up_on_work_deaf_to_the_abort() {
        let abort = create_abort_signal();
        let started = tokio::time::Instant::now();

        let (result, cause) = run_until_signal(
            std::future::pending::<Result<()>>(),
            async {},
            &abort,
            Duration::from_secs(1),
        )
        .await;

        assert_eq!(result.unwrap_err().to_string(), "Aborted.");
        assert_eq!(cause, StopCause::Signal);
        assert_eq!(started.elapsed(), Duration::from_secs(1));
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::time::Duration;

    /// The TUI reads Ctrl+C as a key on Windows, so its handle must never
    /// end the session.
    #[tokio::test]
    async fn the_tui_handle_never_resolves() {
        let mut termination = Termination::arm_for_tui().unwrap();
        assert!(matches!(termination, Termination::Inert));
        tokio::time::timeout(Duration::from_millis(200), termination.recv())
            .await
            .expect_err("the TUI's handle resolved on Windows");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use futures_util::FutureExt;
    use serial_test::serial;
    use std::time::Duration;
    use tokio::signal::unix::{SignalKind, signal};

    /// Every raise here goes to the whole test process, so each test arms
    /// its handlers first and the signal never reaches the default
    /// disposition.
    async fn raised_signal_ends_recv(signum: libc::c_int) {
        let mut termination = Termination::arm().unwrap();
        // SAFETY: raise takes a signal number and no pointers.
        unsafe { libc::raise(signum) };
        tokio::time::timeout(Duration::from_secs(5), termination.recv())
            .await
            .unwrap_or_else(|_| panic!("signal {signum} did not end recv"));
    }

    #[tokio::test]
    #[serial]
    async fn sigterm_ends_recv() {
        raised_signal_ends_recv(libc::SIGTERM).await;
    }

    #[tokio::test]
    #[serial]
    async fn sighup_ends_recv() {
        raised_signal_ends_recv(libc::SIGHUP).await;
    }

    #[tokio::test]
    #[serial]
    async fn sigint_ends_recv() {
        raised_signal_ends_recv(libc::SIGINT).await;
    }

    /// A SIGTERM latched while the terminal was lent out survives the
    /// discard that follows, which is for the child's Ctrl+C only, and
    /// still ends the next `recv`. The probe is a second SIGINT stream:
    /// tokio hands every pending signal out in the same pass, so once the
    /// probe sees its SIGINT the earlier SIGTERM is latched too.
    #[tokio::test]
    #[serial]
    async fn discard_pending_keeps_a_latched_sigterm() {
        let mut termination = Termination::arm().unwrap();
        let mut probe = signal(SignalKind::interrupt()).unwrap();
        // SAFETY: raise takes a signal number and no pointers.
        unsafe {
            libc::raise(libc::SIGTERM);
            libc::raise(libc::SIGINT);
        }
        tokio::time::timeout(Duration::from_secs(5), probe.recv())
            .await
            .expect("the SIGINT never reached the probe");
        termination.discard_pending();
        assert!(
            termination.int.recv().now_or_never().is_none(),
            "the SIGINT outlived the discard"
        );
        tokio::time::timeout(Duration::from_secs(5), termination.recv())
            .await
            .expect("the SIGTERM was discarded along with the child's Ctrl+C");
    }
}
