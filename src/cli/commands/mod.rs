mod mcp;
mod runs;
mod vault;

use clap::builder::StyledStr;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, Subcommand};
use mcp::McpCommand;
use runs::RunsCommand;
pub(super) use runs::refuse_queued_sandbox;
use std::ffi::OsStr;
use std::fmt::Display;
use vault::VaultCommand;

/// First words reserved for command groups. A prompt that begins with one of
/// them has to be quoted to reach the model.
const COMMAND_WORDS: [&str; 3] = ["mcp", "vault", "runs"];

/// Each group translates to the flat flags that already implement it, so a
/// subcommand runs through exactly the same validation and handlers.
#[derive(Subcommand, Debug)]
pub(super) enum CommandGroup {
    /// Manage secrets in the Coyote vault
    Vault(VaultCommand),
    /// Manage MCP server configuration
    Mcp(McpCommand),
    /// Queue, inspect and control background runs
    Runs(RunsCommand),
}

impl CommandGroup {
    pub(super) fn flat_args(&self) -> Vec<String> {
        match self {
            Self::Vault(vault) => vault.flat_args(),
            Self::Mcp(mcp) => mcp.flat_args(),
            Self::Runs(runs) => runs.flat_args(),
        }
    }
}

/// The `help` verb of a group. Keeping `help` free as a first word means
/// turning clap's help subcommand off, and clap applies that to every group
/// too, so each group carries this verb instead.
#[derive(Args, Debug)]
struct HelpVerb {
    #[arg(value_name = "COMMAND")]
    verbs: Vec<String>,
}

impl HelpVerb {
    /// The same words with `--help`, so clap prints that help and exits as it
    /// does for `--help`.
    fn flat_args(&self, group: &[&str]) -> Vec<String> {
        group
            .iter()
            .map(ToString::to_string)
            .chain(self.verbs.iter().cloned())
            .chain(["--help".to_string()])
            .collect()
    }
}

fn present<const N: usize>(args: [Option<String>; N]) -> Vec<String> {
    args.into_iter().flatten().collect()
}

/// Values are attached with `=` so one starting with `-` is not read back as
/// a flag when the flat args are parsed again.
fn with_value(flag: &str, value: Option<impl Display>) -> Option<String> {
    value.map(|value| format!("{flag}={value}"))
}

fn switch(flag: &str, on: bool) -> Option<String> {
    on.then(|| flag.to_string())
}

/// With no ids the flag stands alone, as typing it without a value does.
fn ids_flag(flag: &str, ids: &[u64]) -> String {
    if ids.is_empty() {
        return flag.to_string();
    }
    let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
    format!("{flag}={}", ids.join(","))
}

/// Adds a tip on quoting to an unknown-verb error when the invocation starts
/// with a command word, since the user most likely meant a prompt.
pub(crate) fn add_prompt_quoting_tip(err: &mut clap::Error, first_arg: Option<&OsStr>) {
    if err.kind() != ErrorKind::InvalidSubcommand {
        return;
    }
    let Some(word) = first_arg
        .and_then(OsStr::to_str)
        .filter(|word| COMMAND_WORDS.contains(word))
    else {
        return;
    };
    let mut tips = match err.get(ContextKind::Suggested) {
        Some(ContextValue::StyledStrs(tips)) => tips.clone(),
        _ => Vec::new(),
    };
    tips.push(StyledStr::from(format!(
        "to send a prompt that starts with \"{word}\", quote it: coyote \"{word} ...\""
    )));
    err.insert(ContextKind::Suggested, ContextValue::StyledStrs(tips));
}

#[cfg(test)]
mod test_support {
    use crate::cli::Cli;
    use clap::Parser;

    pub(super) fn parse(args: &[&str]) -> Cli {
        let mut full_args = vec!["coyote"];
        full_args.extend_from_slice(args);
        Cli::try_parse_from(full_args).unwrap()
    }

    /// Everything the desugared `Cli` holds but the flat args it records,
    /// which a `Cli` parsed from those args lacks.
    pub(super) fn desugared_fields(args: &[&str]) -> String {
        let mut cli = parse(args).desugar_command().unwrap();
        cli.desugared_args = None;
        format!("{cli:?}")
    }

    pub(super) fn fields(args: &[&str]) -> String {
        format!("{:?}", parse(args))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    fn parse_error(args: &[&str]) -> clap::Error {
        let mut full_args = vec!["coyote"];
        full_args.extend_from_slice(args);
        Cli::try_parse_from(full_args).unwrap_err()
    }

    #[test]
    fn an_unknown_vault_verb_gets_the_quoting_tip() {
        let mut err = parse_error(&["vault", "frobnicate"]);
        assert_eq!(err.kind(), ErrorKind::InvalidSubcommand);

        add_prompt_quoting_tip(&mut err, Some(OsStr::new("vault")));

        let rendered = err.render().to_string();
        assert!(
            rendered.contains(
                "tip: to send a prompt that starts with \"vault\", quote it: coyote \"vault ...\""
            ),
            "{rendered}"
        );
        assert!(rendered.contains("Usage:"), "{rendered}");
        assert_eq!(err.exit_code(), 2);
    }

    #[test]
    fn the_quoting_tip_is_left_off_other_errors_and_words() {
        let mut missing_value = parse_error(&["vault", "get"]);
        add_prompt_quoting_tip(&mut missing_value, Some(OsStr::new("vault")));
        assert!(!missing_value.render().to_string().contains("tip: to send"));

        let mut other_word = parse_error(&["vault", "frobnicate"]);
        add_prompt_quoting_tip(&mut other_word, Some(OsStr::new("--model")));
        assert!(!other_word.render().to_string().contains("tip: to send"));
    }
}
