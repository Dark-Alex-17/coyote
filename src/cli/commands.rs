use crate::cli::completer::secrets_completer;
use clap::builder::StyledStr;
use clap::error::{ContextKind, ContextValue, ErrorKind};
use clap::{Args, Subcommand};
use clap_complete::ArgValueCompleter;
use std::ffi::OsStr;

/// First words reserved for command groups. A prompt that begins with one of
/// them has to be quoted to reach the model.
const COMMAND_WORDS: [&str; 3] = ["mcp", "vault", "runs"];

/// Each group translates to the flat flags that already implement it, so a
/// subcommand runs through exactly the same validation and handlers.
#[derive(Subcommand, Debug)]
pub(super) enum CommandGroup {
    /// Manage secrets in the Coyote vault
    #[command(arg_required_else_help = true)]
    Vault(VaultCommand),
}

impl CommandGroup {
    pub(super) fn flat_args(&self) -> Vec<String> {
        match self {
            Self::Vault(vault) => vault.verb.flat_args(),
        }
    }
}

#[derive(Args, Debug)]
pub(super) struct VaultCommand {
    #[command(subcommand)]
    verb: VaultVerb,
}

#[derive(Subcommand, Debug)]
enum VaultVerb {
    /// Add a secret to the Coyote vault
    #[command(after_help = "Example:\n  coyote vault add OPENAI_API_KEY")]
    Add {
        #[arg(value_name = "SECRET_NAME")]
        name: String,
    },
    /// Decrypt a secret from the Coyote vault and print the plaintext
    #[command(after_help = "Example:\n  coyote vault get OPENAI_API_KEY")]
    Get {
        #[arg(value_name = "SECRET_NAME", add = ArgValueCompleter::new(secrets_completer))]
        name: String,
    },
    /// Update an existing secret in the Coyote vault
    #[command(after_help = "Example:\n  coyote vault update OPENAI_API_KEY")]
    Update {
        #[arg(value_name = "SECRET_NAME", add = ArgValueCompleter::new(secrets_completer))]
        name: String,
    },
    /// Delete a secret from the Coyote vault
    #[command(after_help = "Example:\n  coyote vault delete OPENAI_API_KEY")]
    Delete {
        #[arg(value_name = "SECRET_NAME", add = ArgValueCompleter::new(secrets_completer))]
        name: String,
    },
    /// List all secrets stored in the Coyote vault
    #[command(after_help = "Example:\n  coyote vault list")]
    List,
}

impl VaultVerb {
    /// Names are attached with `=` so one starting with `-` is not read back
    /// as a flag when the flat args are parsed again.
    fn flat_args(&self) -> Vec<String> {
        let (flag, name) = match self {
            Self::Add { name } => ("--add-secret", name),
            Self::Get { name } => ("--get-secret", name),
            Self::Update { name } => ("--update-secret", name),
            Self::Delete { name } => ("--delete-secret", name),
            Self::List => return vec!["--list-secrets".to_string()],
        };
        vec![format!("{flag}={name}")]
    }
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
mod tests {
    use super::*;
    use crate::cli::Cli;
    use clap::Parser;

    fn group(args: &[&str]) -> CommandGroup {
        let mut full_args = vec!["coyote"];
        full_args.extend_from_slice(args);
        Cli::try_parse_from(full_args).unwrap().command.unwrap()
    }

    fn parse_error(args: &[&str]) -> clap::Error {
        let mut full_args = vec!["coyote"];
        full_args.extend_from_slice(args);
        Cli::try_parse_from(full_args).unwrap_err()
    }

    #[test]
    fn each_vault_verb_translates_to_its_flag() {
        let cases: [(&[&str], &[&str]); 5] = [
            (&["vault", "add", "KEY"], &["--add-secret=KEY"]),
            (&["vault", "get", "KEY"], &["--get-secret=KEY"]),
            (&["vault", "update", "KEY"], &["--update-secret=KEY"]),
            (&["vault", "delete", "KEY"], &["--delete-secret=KEY"]),
            (&["vault", "list"], &["--list-secrets"]),
        ];

        for (args, flat) in cases {
            assert_eq!(group(args).flat_args(), flat, "{args:?}");
        }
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
