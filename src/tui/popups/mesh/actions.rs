//! The actions a mesh row offers, declared as static tables by the tabs and dialogs.

use super::dialogs::OpenModal;
use super::tree::RowKey;
use super::view::MeshView;
use crate::repl::mesh::Verb;
use crate::tui::popups::PopupCx;
use crate::tui::popups::kit::actions::Action;
use crate::tui::popups::run::{CoreJob, TypedJob};
use std::time::SystemTime;

/// The row an action is asked about, and the view it was read from.
pub(crate) struct Target<'a> {
    /// The highlighted row; `None` when the list is empty.
    pub(crate) key: Option<&'a RowKey>,
    pub(crate) view: &'a MeshView,
    /// When the view was read.
    pub(crate) now: SystemTime,
}

/// One action a row offers: what it shows, when it applies and what it runs.
pub(crate) struct ActionSpec {
    /// The `.mesh` verb the action runs; `None` for an action only the
    /// screen offers.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "only the coverage test reads it")
    )]
    pub(crate) verb: Option<Verb>,
    pub(crate) key: &'static str,
    pub(crate) label: &'static str,
    /// `Err` carries why the action cannot run on this row here.
    pub(crate) applies: fn(&Target<'_>, &PopupCx) -> Result<(), &'static str>,
    /// The command line the action stands for, as the user would type it.
    pub(crate) command: fn(&Target<'_>) -> Option<String>,
    /// The dialog the action opens instead of running a job; the area
    /// checks it before `job`.
    pub(crate) opens: Option<fn(&Target<'_>) -> OpenModal>,
    /// The core the action runs; the area wraps it with `run::core_job`, so
    /// no table builds a job of another kind.
    pub(crate) job: fn(&Target<'_>) -> Option<CoreJob>,
    pub(crate) danger: bool,
    /// The job asks the human itself, through `repl::mesh::confirmed`, so
    /// the area does not ask first however dangerous the action is.
    pub(crate) core_confirms: bool,
    /// The job that writes the session's in-memory config, which only the
    /// context can rewrite, so it waits for a turn to end; the area checks
    /// it after `job`.
    pub(crate) call: fn(&Target<'_>) -> Option<TypedJob>,
}

impl ActionSpec {
    pub(crate) fn to_action(&self, target: &Target<'_>, cx: &PopupCx) -> Action {
        Action {
            command: (self.command)(target),
            disabled: (self.applies)(target, cx).err().map(str::to_string),
            danger: self.danger,
            ..Action::new(self.key, self.label)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::popups::mesh::Standing;

    struct Row {
        reachable: bool,
    }

    static ACTIONS: &[ActionSpec] = &[
        ActionSpec {
            verb: Some(Verb::MessagingSend),
            key: "s",
            label: "send",
            applies: |_, _| Ok(()),
            command: |_| Some(".mesh status".to_string()),
            opens: None,
            job: |_| None,
            danger: false,
            core_confirms: false,
            call: |_| None,
        },
        ActionSpec {
            verb: Some(Verb::AccessRevoke),
            key: "b",
            label: "block",
            applies: |target, _| {
                if target.key.is_some() {
                    Ok(())
                } else {
                    Err("not reachable")
                }
            },
            command: |_| Some(".mesh access revoke ab12cd34".to_string()),
            opens: None,
            job: |_| None,
            danger: true,
            core_confirms: false,
            call: |_| None,
        },
        ActionSpec {
            verb: Some(Verb::MessagingSync),
            key: "y",
            label: "sync",
            applies: |_, cx| {
                if cx.turn_running {
                    Err("wait for the turn to end")
                } else {
                    Ok(())
                }
            },
            command: |_| None,
            opens: None,
            job: |_| None,
            danger: false,
            core_confirms: false,
            call: |_| None,
        },
    ];

    fn cx(turn_running: bool) -> PopupCx {
        PopupCx {
            width: 120,
            turn_running,
            run_in_flight: false,
        }
    }

    /// A reachable row is one the list highlights; an unreachable one is none.
    fn actions(row: &Row, cx: &PopupCx) -> Vec<Action> {
        let view = MeshView::default();
        let key = RowKey::Group(Standing::Trusted);
        let target = Target {
            key: row.reachable.then_some(&key),
            view: &view,
            now: SystemTime::UNIX_EPOCH,
        };
        ACTIONS
            .iter()
            .map(|spec| spec.to_action(&target, cx))
            .collect()
    }

    #[test]
    fn an_action_that_applies_is_enabled_with_its_command() {
        let [send, block, sync] = actions(&Row { reachable: true }, &cx(false))
            .try_into()
            .unwrap();
        assert_eq!(
            send,
            Action {
                command: Some(".mesh status".to_string()),
                ..Action::new("s", "send")
            }
        );
        assert_eq!(block.disabled, None);
        assert_eq!(sync, Action::new("y", "sync"));
    }

    #[test]
    fn an_action_that_does_not_apply_is_disabled_with_its_reason() {
        let [send, block, sync] = actions(&Row { reachable: false }, &cx(true))
            .try_into()
            .unwrap();
        assert_eq!(send.disabled, None);
        assert_eq!(block.disabled.as_deref(), Some("not reachable"));
        assert_eq!(
            block.command.as_deref(),
            Some(".mesh access revoke ab12cd34")
        );
        assert_eq!(sync.disabled.as_deref(), Some("wait for the turn to end"));
    }

    #[test]
    fn a_dangerous_action_stays_marked_whether_or_not_it_applies() {
        for reachable in [true, false] {
            let flags: Vec<bool> = actions(&Row { reachable }, &cx(false))
                .iter()
                .map(|action| action.danger)
                .collect();
            assert_eq!(flags, [false, true, false], "{reachable}");
        }
    }
}
