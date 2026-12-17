//! The steps of a background run that file a notice in the TUI.

use crate::hooks::HookEvent;
use crate::runs::watcher::RunEvent;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunNotice {
    Finished,
    Failed,
    Killed,
    Queued,
}

impl RunNotice {
    /// The notice `event` may file. A queued step counts only when the run
    /// first appears, so a run queued again after a stash stays quiet.
    pub(crate) fn from_event(event: &RunEvent) -> Option<Self> {
        match event.hook {
            HookEvent::RunCompleted => Some(Self::Finished),
            HookEvent::RunFailed => Some(Self::Failed),
            HookEvent::RunInterrupted => Some(Self::Killed),
            HookEvent::RunQueued if event.previous.is_none() => Some(Self::Queued),
            _ => None,
        }
    }

    pub(crate) fn is_failure(self) -> bool {
        match self {
            Self::Failed | Self::Killed => true,
            Self::Finished | Self::Queued => false,
        }
    }

    /// What happened to the run, as in `Run 7 was killed`.
    pub(crate) fn verb(self) -> &'static str {
        match self {
            Self::Finished => "finished",
            Self::Failed => "failed",
            Self::Killed => "was killed",
            Self::Queued => "queued",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::model::RunStatus;
    use crate::runs::model::test_support::record;

    fn event(hook: HookEvent, previous: Option<RunStatus>) -> RunEvent {
        let run = record(1, "default", RunStatus::Queued);
        RunEvent {
            hook,
            status: run.status,
            previous,
            run,
        }
    }

    #[test]
    fn only_a_run_seen_for_the_first_time_is_a_queued_notice() {
        assert_eq!(
            RunNotice::from_event(&event(HookEvent::RunQueued, None)),
            Some(RunNotice::Queued)
        );
        assert_eq!(
            RunNotice::from_event(&event(HookEvent::RunQueued, Some(RunStatus::Stashed))),
            None
        );
    }

    #[test]
    fn steps_without_a_notice_are_none() {
        for hook in [
            HookEvent::RunStarted,
            HookEvent::RunPaused,
            HookEvent::RunStashed,
        ] {
            assert_eq!(
                RunNotice::from_event(&event(hook, Some(RunStatus::Running))),
                None
            );
        }
    }
}
