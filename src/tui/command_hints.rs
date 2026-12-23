use crate::config::{AppConfig, CommandPrefix};
use crate::repl::unfence;

use super::keys::{self, Action};
use super::popups::PopupId;

/// How a line has to follow a hint's command words to get its tip.
enum Match {
    /// The command words and nothing else.
    Exact,
    /// The command words followed by at least one argument.
    Prefix,
}

/// A command whose output the TUI can also show on a screen of its own,
/// and the key that opens that screen.
pub(super) struct CommandHint {
    command: &'static str,
    matches: Match,
    action: Action,
    screen: &'static str,
}

impl CommandHint {
    fn applies_to(&self, words: &[&str]) -> bool {
        let command: Vec<&str> = self.command.split_whitespace().collect();
        match self.matches {
            Match::Exact => words == command.as_slice(),
            Match::Prefix => words.len() > command.len() && words.starts_with(&command),
        }
    }
}

/// The commands that get a tip under their output in the TUI. The key is
/// read from the key help by action, so a rebinding cannot leave a tip
/// naming the old key.
pub(super) const COMMAND_HINTS: &[CommandHint] = &[
    CommandHint {
        command: ".info todo",
        matches: Match::Exact,
        action: Action::ToggleTodoPopup,
        screen: "the todo pop-up",
    },
    // A bare `.mesh` opens the screen itself, so only a verb gets the tip.
    CommandHint {
        command: ".mesh",
        matches: Match::Prefix,
        action: Action::TogglePopup(PopupId::Mesh),
        screen: "the mesh screen",
    },
];

/// The tip a command cell for `line` shows, unless `tui_command_hints` is
/// off.
pub(super) fn command_hint(config: &AppConfig, line: &str) -> Option<String> {
    config
        .tui_command_hints
        .then(|| hint_for(line, config.command_prefix))
        .flatten()
}

/// The tip for `line` when, under the active prefix, it is a command in
/// [`COMMAND_HINTS`] the way that hint's [`Match`] asks; a different
/// command, or words the match does not allow, get none.
pub(super) fn hint_for(line: &str, prefix: CommandPrefix) -> Option<String> {
    let line = prefix.normalize(unfence(line).trim())?;
    let words: Vec<&str> = line.split_whitespace().collect();
    let hint = COMMAND_HINTS.iter().find(|hint| hint.applies_to(&words))?;
    let keys = keys::composer_keys(&hint.action)?;
    Some(format!("Tip: {keys} opens {}.", hint.screen))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repl::mesh::VerbOutcome;
    use crate::tui::FooterInfo;
    use crate::tui::cells::Cell;
    use crate::tui::control::TurnOutcome;
    use crate::tui::run_now::CommandOutput;
    use crate::tui::tests::Harness;
    use std::sync::Arc;

    const MESH_LINE: &str = ".mesh messaging send bob hello";

    fn mesh_tip() -> String {
        let keys = keys::composer_keys(&Action::TogglePopup(PopupId::Mesh)).expect("a mesh key");
        format!("Tip: {keys} opens the mesh screen.")
    }

    fn harness(command_hints: bool) -> Harness {
        let config = Arc::new(AppConfig {
            highlight: false,
            save_shell_history: false,
            tui_command_hints: command_hints,
            ..Default::default()
        });
        Harness::new(100, 30, config, FooterInfo::default())
    }

    fn last_hint(harness: &Harness) -> Option<String> {
        harness
            .app
            .transcript
            .cells()
            .iter()
            .rev()
            .find_map(|cell| match cell {
                Cell::Command { hint, .. } => Some(hint.clone()),
                _ => None,
            })
            .expect("a Command cell")
    }

    fn mesh_turn_hint(outcome: TurnOutcome, command_hints: bool) -> Option<String> {
        let mut harness = harness(command_hints);
        harness.app.begin_turn(MESH_LINE, true);
        harness.app.end_turn(true, &outcome);
        last_hint(&harness)
    }

    fn mesh_result_hint(result: Result<CommandOutput, String>) -> Option<String> {
        let mut harness = harness(true);
        harness.app.push_command_result(MESH_LINE, result);
        last_hint(&harness)
    }

    fn verb(outcome: VerbOutcome) -> TurnOutcome {
        TurnOutcome {
            captured: "done\n".to_string(),
            verb_outcome: Some(outcome),
            ..TurnOutcome::default()
        }
    }

    #[test]
    fn every_hint_names_a_key_the_help_binds_to_its_action() {
        for hint in COMMAND_HINTS {
            assert!(
                keys::composer_keys(&hint.action).is_some(),
                "{} has no key",
                hint.command
            );
        }
    }

    #[test]
    fn the_todo_tip_names_alt_x_and_the_pop_up() {
        assert_eq!(
            hint_for(".info todo", CommandPrefix::Dot).as_deref(),
            Some("Tip: Alt+X opens the todo pop-up.")
        );
    }

    #[test]
    fn spacing_and_the_slash_prefix_still_match_but_extra_words_do_not() {
        assert!(hint_for("  .info   todo ", CommandPrefix::Dot).is_some());
        assert!(hint_for("/info todo", CommandPrefix::Slash).is_some());
        assert!(hint_for(".info todo extra", CommandPrefix::Dot).is_none());
        assert!(hint_for(".info", CommandPrefix::Dot).is_none());
        assert!(hint_for(".info todos", CommandPrefix::Dot).is_none());
    }

    #[test]
    fn the_mesh_tip_names_alt_m_and_the_screen() {
        assert_eq!(
            hint_for(MESH_LINE, CommandPrefix::Dot).as_deref(),
            Some("Tip: Alt+M opens the mesh screen.")
        );
    }

    #[test]
    fn a_mesh_verb_matches_under_each_prefix_but_a_bare_mesh_does_not() {
        for (prefix, line) in [
            (CommandPrefix::Dot, ".mesh status"),
            (CommandPrefix::Slash, "/mesh status"),
            (CommandPrefix::Both, ".mesh status"),
            (CommandPrefix::Both, "/mesh  messaging send bob hi "),
        ] {
            assert_eq!(hint_for(line, prefix), Some(mesh_tip()), "{line}");
        }
        for (prefix, line) in [
            (CommandPrefix::Dot, ".mesh"),
            (CommandPrefix::Dot, "  .mesh  "),
            (CommandPrefix::Slash, "/mesh"),
            (CommandPrefix::Dot, ".meshy x"),
            (CommandPrefix::Dot, "/mesh status"),
            (CommandPrefix::Slash, ".mesh status"),
        ] {
            assert_eq!(hint_for(line, prefix), None, "{line}");
        }
    }

    #[test]
    fn a_mesh_turn_gets_the_tip_only_when_its_verb_ran() {
        assert_eq!(
            mesh_turn_hint(verb(VerbOutcome::Ran), true),
            Some(mesh_tip())
        );
        assert_eq!(mesh_turn_hint(verb(VerbOutcome::Usage), true), None);
        assert_eq!(mesh_turn_hint(verb(VerbOutcome::Failed), true), None);
        let errored = TurnOutcome {
            error: Some("no mesh".to_string()),
            ..TurnOutcome::default()
        };
        assert_eq!(mesh_turn_hint(errored, true), None);
    }

    #[test]
    fn no_mesh_tip_while_command_hints_are_off() {
        assert_eq!(mesh_turn_hint(verb(VerbOutcome::Ran), false), None);
    }

    #[test]
    fn a_mesh_command_run_beside_a_turn_gets_the_tip_only_for_its_output() {
        assert_eq!(
            mesh_result_hint(Ok(CommandOutput::Text("done\n".to_string()))),
            Some(mesh_tip())
        );
        assert_eq!(
            mesh_result_hint(Ok(CommandOutput::Usage("usage\n".to_string()))),
            None
        );
        assert_eq!(
            mesh_result_hint(Ok(CommandOutput::Failed {
                text: String::new(),
                error: "no mesh".to_string(),
            })),
            None
        );
        assert_eq!(mesh_result_hint(Err("no mesh".to_string())), None);
    }
}
