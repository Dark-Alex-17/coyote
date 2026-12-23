//! The actions a mesh row offers, declared as static tables by the tabs and dialogs.

use crate::repl::mesh::Verb;
use crate::tui::popups::PopupCx;
use crate::tui::popups::kit::actions::Action;
use crate::tui::popups::run::CoreJob;

/// One action a row of type `R` offers: what it shows, when it applies and
/// what it runs.
pub(crate) struct ActionSpec<R> {
    /// The `.mesh` verb the action runs; `None` for an action only the
    /// screen offers.
    #[expect(dead_code, reason = "TASK-1825: the coverage test reads it")]
    pub(crate) verb: Option<Verb>,
    pub(crate) key: &'static str,
    pub(crate) label: &'static str,
    /// `Err` carries why the action cannot run on this row here.
    pub(crate) applies: fn(&R, &PopupCx) -> Result<(), &'static str>,
    /// The command line the action stands for, as the user would type it.
    pub(crate) command: fn(&R) -> Option<String>,
    /// The core the action runs; the area wraps it with `run::core_job`, so
    /// no table builds a job of another kind.
    pub(crate) job: fn(&R) -> Option<CoreJob>,
    pub(crate) danger: bool,
}

impl<R> ActionSpec<R> {
    pub(crate) fn to_action(&self, row: &R, cx: &PopupCx) -> Action {
        Action {
            command: (self.command)(row),
            disabled: (self.applies)(row, cx).err().map(str::to_string),
            danger: self.danger,
            ..Action::new(self.key, self.label)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Row {
        reachable: bool,
    }

    static ACTIONS: &[ActionSpec<Row>] = &[
        ActionSpec {
            verb: Some(Verb::MessagingSend),
            key: "s",
            label: "send",
            applies: |_, _| Ok(()),
            command: |_| Some(".mesh status".to_string()),
            job: |_| None,
            danger: false,
        },
        ActionSpec {
            verb: Some(Verb::AccessRevoke),
            key: "b",
            label: "block",
            applies: |row, _| {
                if row.reachable {
                    Ok(())
                } else {
                    Err("not reachable")
                }
            },
            command: |_| Some(".mesh access revoke ab12cd34".to_string()),
            job: |_| None,
            danger: true,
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
            job: |_| None,
            danger: false,
        },
    ];

    fn cx(turn_running: bool) -> PopupCx {
        PopupCx {
            width: 120,
            turn_running,
            run_in_flight: false,
        }
    }

    fn actions(row: &Row, cx: &PopupCx) -> Vec<Action> {
        ACTIONS.iter().map(|spec| spec.to_action(row, cx)).collect()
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
