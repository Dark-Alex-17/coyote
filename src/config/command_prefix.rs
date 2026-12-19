use crate::repl::builtin_command_names;

use anyhow::bail;
use arc_swap::ArcSwap;
use serde::Deserialize;
use std::borrow::Cow;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, LazyLock, OnceLock};

static BUILTIN_NAMES: LazyLock<Vec<&'static str>> = LazyLock::new(builtin_command_names);

static LIVE_PREFIX: OnceLock<LivePrefix> = OnceLock::new();

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandPrefix {
    #[default]
    #[serde(alias = ".")]
    Dot,
    #[serde(alias = "/")]
    Slash,
    #[serde(alias = "either")]
    Both,
}

impl CommandPrefix {
    pub const NAMES: [&'static str; 3] = ["dot", "slash", "both"];

    pub fn accepts(self, c: char) -> bool {
        match self {
            Self::Dot => c == '.',
            Self::Slash => c == '/',
            Self::Both => c == '.' || c == '/',
        }
    }

    pub fn display(self) -> char {
        match self {
            Self::Dot | Self::Both => '.',
            Self::Slash => '/',
        }
    }

    pub fn with_dot(self) -> Self {
        match self {
            Self::Dot => Self::Dot,
            Self::Slash | Self::Both => Self::Both,
        }
    }

    /// `line` with a leading `.` or `/` swapped for this prefix's sigil, so a
    /// command reads as the user types it.
    pub fn spell(self, line: &str) -> String {
        match line.strip_prefix(['.', '/']) {
            Some(rest) => format!("{}{rest}", self.display()),
            None => line.to_string(),
        }
    }

    /// `line` with a leading `/` swapped for `.`, the form the dispatcher
    /// parses under [`CommandPrefix::Dot`] whatever prefix the user set.
    pub fn canonical(line: &str) -> String {
        Self::Dot.spell(line)
    }

    pub fn normalize(self, cmd: &str) -> Option<Cow<'_, str>> {
        let first = cmd.chars().next()?;
        if !self.accepts(first) {
            return None;
        }
        if first == '.' {
            Some(Cow::Borrowed(cmd))
        } else {
            Some(Cow::Owned(format!(".{}", &cmd[first.len_utf8()..])))
        }
    }

    pub fn render_hints(self, text: &str) -> Cow<'_, str> {
        if self.display() == '.' {
            return Cow::Borrowed(text);
        }
        let mut out = String::new();
        let mut last = 0;
        for (i, _) in text.match_indices('.') {
            let at_boundary = text[..i]
                .chars()
                .next_back()
                .is_none_or(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | '('));
            if !at_boundary || !is_hint_name(&text[i + 1..]) {
                continue;
            }
            out.push_str(&text[last..i]);
            out.push(self.display());
            last = i + 1;
        }
        if out.is_empty() {
            return Cow::Borrowed(text);
        }
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }
}

fn is_hint_name(rest: &str) -> bool {
    if rest.starts_with("<name>") {
        return true;
    }
    let len = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    len > 0 && BUILTIN_NAMES.contains(&&rest[..len]) && !continues_as_path(&rest[len..])
}

/// A builtin name followed by a path separator, a glob star, or `.` and more name
/// characters is a dotfile path such as `.vault/key`, `.vault\key`, `.vault*` or
/// `.mcp.json`, not a command hint.
fn continues_as_path(tail: &str) -> bool {
    let mut chars = tail.chars();
    match chars.next() {
        Some('/' | '\\' | '*') => true,
        Some('.') => chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '*' | '_' | '-')),
        _ => false,
    }
}

/// The prefix a running session renders hints in. Clones share one value, so a store
/// through any of them is what the next load through every other sees.
#[derive(Clone, Default)]
pub struct LivePrefix(Arc<ArcSwap<CommandPrefix>>);

impl LivePrefix {
    pub fn load(&self) -> CommandPrefix {
        **self.0.load()
    }

    pub fn store(&self, prefix: CommandPrefix) {
        self.0.store(Arc::new(prefix));
    }
}

/// Makes `live` the prefix `live_prefix` reads. The first install wins: one
/// interactive host (the REPL or the full-screen UI) owns the terminal for the life
/// of the process.
pub fn install_live_prefix(live: &LivePrefix) {
    LIVE_PREFIX.get_or_init(|| live.clone());
}

/// The prefix of the session that owns the terminal, for output sinks that are handed
/// no context; dot until one is installed.
pub fn live_prefix() -> CommandPrefix {
    #[cfg(test)]
    if let Some(prefix) = live_prefix_override::current() {
        return prefix;
    }
    LIVE_PREFIX
        .get()
        .map_or_else(CommandPrefix::default, LivePrefix::load)
}

#[cfg(test)]
pub(crate) mod live_prefix_override {
    //! Stands in for the installed prefix while a guard is held, so a test can drive the
    //! context-free sinks without a REPL. Process-global: tests using it must be
    //! `#[serial]`.

    use super::{CommandPrefix, LivePrefix};
    use std::sync::Mutex;

    static OVERRIDE: Mutex<Option<LivePrefix>> = Mutex::new(None);

    #[must_use]
    pub fn install(live: LivePrefix) -> OverrideGuard {
        *OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(live);
        OverrideGuard
    }

    pub struct OverrideGuard;

    impl Drop for OverrideGuard {
        fn drop(&mut self) {
            OVERRIDE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
        }
    }

    pub(super) fn current() -> Option<CommandPrefix> {
        OVERRIDE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(LivePrefix::load)
    }
}

impl FromStr for CommandPrefix {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "dot" | "." => Ok(Self::Dot),
            "slash" | "/" => Ok(Self::Slash),
            "both" | "either" => Ok(Self::Both),
            _ => bail!(
                "Invalid value '{value}', expected one of: {}",
                Self::NAMES.join(", ")
            ),
        }
    }
}

impl fmt::Display for CommandPrefix {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Dot => "dot",
            Self::Slash => "slash",
            Self::Both => "both",
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    mod live {
        use super::*;
        use serial_test::serial;

        #[test]
        fn a_store_through_one_clone_is_what_every_clone_loads() {
            let live = LivePrefix::default();
            let held = live.clone();
            assert_eq!(held.load(), CommandPrefix::Dot);
            live.store(CommandPrefix::Slash);
            assert_eq!(held.load(), CommandPrefix::Slash);
            held.store(CommandPrefix::Both);
            assert_eq!(live.load(), CommandPrefix::Both);
        }

        #[test]
        #[serial]
        fn live_prefix_follows_the_override_while_it_is_held() {
            let live = LivePrefix::default();
            {
                let _guard = live_prefix_override::install(live.clone());
                assert_eq!(live_prefix(), CommandPrefix::Dot);
                live.store(CommandPrefix::Slash);
                assert_eq!(live_prefix(), CommandPrefix::Slash);
            }
            assert_eq!(
                live_prefix(),
                CommandPrefix::Dot,
                "nothing is installed in tests"
            );
        }
    }

    #[derive(Deserialize, Debug)]
    struct Holder {
        command_prefix: CommandPrefix,
    }

    fn parse(yaml: &str) -> CommandPrefix {
        serde_yaml::from_str::<Holder>(yaml).unwrap().command_prefix
    }

    #[test]
    fn deserializes_lowercase_names_and_aliases() {
        assert_eq!(parse("command_prefix: dot"), CommandPrefix::Dot);
        assert_eq!(parse("command_prefix: slash"), CommandPrefix::Slash);
        assert_eq!(parse("command_prefix: both"), CommandPrefix::Both);
        assert_eq!(parse("command_prefix: '.'"), CommandPrefix::Dot);
        assert_eq!(parse("command_prefix: '/'"), CommandPrefix::Slash);
        assert_eq!(parse("command_prefix: either"), CommandPrefix::Both);
    }

    #[test]
    fn bogus_value_is_a_config_error_naming_the_variants() {
        let err = serde_yaml::from_str::<Holder>("command_prefix: bogus")
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("dot") && err.contains("slash") && err.contains("both"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn default_is_dot() {
        assert_eq!(CommandPrefix::default(), CommandPrefix::Dot);
    }

    #[test]
    fn from_str_accepts_names_and_aliases_and_rejects_bogus() {
        assert_eq!("dot".parse::<CommandPrefix>().unwrap(), CommandPrefix::Dot);
        assert_eq!("/".parse::<CommandPrefix>().unwrap(), CommandPrefix::Slash);
        assert_eq!(
            "either".parse::<CommandPrefix>().unwrap(),
            CommandPrefix::Both
        );
        let err = "bogus".parse::<CommandPrefix>().unwrap_err().to_string();
        assert!(err.contains("dot, slash, both"), "unexpected error: {err}");
    }

    #[test]
    fn normalize_rewrites_accepted_sigils_to_dot() {
        assert_eq!(
            CommandPrefix::Dot.normalize(".info").as_deref(),
            Some(".info")
        );
        assert_eq!(CommandPrefix::Dot.normalize("/info"), None);
        assert_eq!(
            CommandPrefix::Slash.normalize("/info").as_deref(),
            Some(".info")
        );
        assert_eq!(CommandPrefix::Slash.normalize(".info"), None);
        assert_eq!(
            CommandPrefix::Both.normalize("/info").as_deref(),
            Some(".info")
        );
        assert_eq!(
            CommandPrefix::Both.normalize(".info").as_deref(),
            Some(".info")
        );
        assert_eq!(CommandPrefix::Both.normalize("info"), None);
        assert_eq!(CommandPrefix::Both.normalize(""), None);
    }

    #[test]
    fn display_sigil_is_slash_only_for_slash() {
        assert_eq!(CommandPrefix::Dot.display(), '.');
        assert_eq!(CommandPrefix::Both.display(), '.');
        assert_eq!(CommandPrefix::Slash.display(), '/');
    }

    #[test]
    fn with_dot_only_widens_slash() {
        assert_eq!(CommandPrefix::Dot.with_dot(), CommandPrefix::Dot);
        assert_eq!(CommandPrefix::Slash.with_dot(), CommandPrefix::Both);
        assert_eq!(CommandPrefix::Both.with_dot(), CommandPrefix::Both);
    }

    #[test]
    fn spell_writes_either_sigil_as_the_display_sigil() {
        assert_eq!(CommandPrefix::Slash.spell(".agent a"), "/agent a");
        assert_eq!(CommandPrefix::Slash.spell("/agent a"), "/agent a");
        assert_eq!(CommandPrefix::Dot.spell("/agent a"), ".agent a");
        assert_eq!(CommandPrefix::Dot.spell(".agent a"), ".agent a");
        assert_eq!(CommandPrefix::Both.spell("/agent a"), ".agent a");
        assert_eq!(CommandPrefix::Slash.spell("hello"), "hello");
        assert_eq!(CommandPrefix::Slash.spell(""), "");
    }

    #[test]
    fn canonical_writes_either_sigil_as_a_dot() {
        assert_eq!(CommandPrefix::canonical("/agent a"), ".agent a");
        assert_eq!(CommandPrefix::canonical(".agent a"), ".agent a");
        assert_eq!(CommandPrefix::canonical("hello"), "hello");
    }

    #[test]
    fn render_hints_is_identity_for_dot_and_both() {
        let text = "Usage: .set <key> <value>";
        assert_eq!(CommandPrefix::Dot.render_hints(text), text);
        assert_eq!(CommandPrefix::Both.render_hints(text), text);
    }

    #[test]
    fn render_hints_rewrites_builtin_names_at_token_boundaries() {
        let slash = CommandPrefix::Slash;
        assert_eq!(
            slash.render_hints("Usage: .set <key> <value>"),
            "Usage: /set <key> <value>"
        );
        assert_eq!(
            slash.render_hints(r#"Type ".help" for help"#),
            r#"Type "/help" for help"#
        );
        assert_eq!(
            slash.render_hints("runs as .<name> [args]"),
            "runs as /<name> [args]"
        );
        assert_eq!(slash.render_hints(".info"), "/info");
        assert_eq!(
            slash.render_hints("(see `.install --help`)"),
            "(see `/install --help`)"
        );
        assert_eq!(slash.render_hints("'.empty session'"), "'/empty session'");
        assert_eq!(
            slash.render_hints(".exit rag\n.exit role"),
            "/exit rag\n/exit role"
        );
    }

    #[test]
    fn render_hints_leaves_non_command_dots_alone() {
        let slash = CommandPrefix::Slash;
        for text in [
            "saved to messages.md",
            "edit config.yaml",
            "foo.info",
            "mcp_tools.<server>",
            "under .coyote/",
            "./file1.txt",
            "a .yaml file",
        ] {
            assert_eq!(slash.render_hints(text), text, "{text}");
        }
    }

    mod path_shaped_tails {
        use super::*;

        const PATHS: [&str; 9] = [
            "allow `.vault/key`",
            "deny .vault/** for everyone",
            "wrote .session/notes.md",
            "read .info.md and .rag_v2",
            "under (.agent/tools)",
            "\".file.tar-gz\"",
            "share .vault\\key on Windows",
            "deny .vault* to peers",
            "edit .mcp.json",
        ];

        #[test]
        fn dotfile_paths_named_like_builtins_survive_every_prefix() {
            for prefix in [
                CommandPrefix::Dot,
                CommandPrefix::Slash,
                CommandPrefix::Both,
            ] {
                for text in PATHS {
                    assert_eq!(prefix.render_hints(text), text, "{prefix}: {text}");
                }
            }
        }

        #[test]
        fn hints_at_sentence_end_and_before_punctuation_still_render() {
            let cases = [
                ("run .help.", "run /help."),
                ("run .help, then .info.", "run /help, then /info."),
                ("try `.vault`.", "try `/vault`."),
                ("(.session)", "(/session)"),
                ("use .rag; then .exit rag", "use /rag; then /exit rag"),
            ];
            for (text, slashed) in cases {
                assert_eq!(CommandPrefix::Slash.render_hints(text), slashed, "{text}");
                assert_eq!(CommandPrefix::Dot.render_hints(text), text, "{text}");
                assert_eq!(CommandPrefix::Both.render_hints(text), text, "{text}");
            }
        }

        #[test]
        fn a_hint_and_a_path_on_one_line_render_only_the_hint() {
            assert_eq!(
                CommandPrefix::Slash.render_hints("`.vault/key` is denied; run `.vault list`"),
                "`.vault/key` is denied; run `/vault list`"
            );
        }
    }
}
