use crate::config::{AppConfig, CommandPrefix};
use crate::repl::unfence;

use super::keys::{self, Action};

/// A command whose output the TUI can also show on a screen of its own,
/// and the key that opens that screen.
pub(super) struct CommandHint {
    command: &'static str,
    action: Action,
    screen: &'static str,
}

/// The commands that get a tip under their output in the TUI. The key is
/// read from the key help by action, so a rebinding cannot leave a tip
/// naming the old key.
pub(super) const COMMAND_HINTS: &[CommandHint] = &[CommandHint {
    command: ".info todo",
    action: Action::ToggleTodoPopup,
    screen: "the todo pop-up",
}];

/// The tip a command cell for `line` shows, unless `tui_command_hints` is
/// off.
pub(super) fn command_hint(config: &AppConfig, line: &str) -> Option<String> {
    config
        .tui_command_hints
        .then(|| hint_for(line, config.command_prefix))
        .flatten()
}

/// The tip for `line` when it is exactly a command in [`COMMAND_HINTS`]
/// under the active prefix; extra words or a different command get none.
pub(super) fn hint_for(line: &str, prefix: CommandPrefix) -> Option<String> {
    let line = prefix.normalize(unfence(line).trim())?;
    let words: Vec<&str> = line.split_whitespace().collect();
    let hint = COMMAND_HINTS
        .iter()
        .find(|hint| hint.command.split_whitespace().eq(words.iter().copied()))?;
    let keys = keys::composer_keys(&hint.action)?;
    Some(format!("Tip: {keys} opens {}.", hint.screen))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
