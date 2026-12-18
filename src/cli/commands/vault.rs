use super::HelpVerb;
use crate::cli::completer::secrets_completer;
use clap::{Args, Subcommand};
use clap_complete::ArgValueCompleter;

#[derive(Args, Debug)]
#[command(
    arg_required_else_help = true,
    after_help = "Examples:\n  coyote vault list\n  coyote vault get OPENAI_API_KEY"
)]
pub(in crate::cli) struct VaultCommand {
    #[command(subcommand)]
    verb: VaultVerb,
}

impl VaultCommand {
    pub(super) fn flat_args(&self) -> Vec<String> {
        self.verb.flat_args()
    }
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
    /// Print this message or the help of the given subcommand(s)
    #[command(after_help = "Example:\n  coyote vault help list")]
    Help(HelpVerb),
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
            Self::Help(help) => return help.flat_args(&["vault"]),
        };
        vec![format!("{flag}={name}")]
    }
}

#[cfg(test)]
mod tests {
    use crate::cli::Cli;
    use clap::Parser;

    /// Each verb and the flat flag it stands for.
    const VERB_FLAGS: [(&[&str], &[&str]); 5] = [
        (&["vault", "add", "KEY"], &["--add-secret=KEY"]),
        (&["vault", "get", "KEY"], &["--get-secret=KEY"]),
        (&["vault", "update", "KEY"], &["--update-secret=KEY"]),
        (&["vault", "delete", "KEY"], &["--delete-secret=KEY"]),
        (&["vault", "list"], &["--list-secrets"]),
    ];

    fn parse(args: &[&str]) -> Cli {
        let mut full_args = vec!["coyote"];
        full_args.extend_from_slice(args);
        Cli::try_parse_from(full_args).unwrap()
    }

    #[test]
    fn each_vault_verb_translates_to_its_flag() {
        for (verb, flags) in VERB_FLAGS {
            assert_eq!(parse(verb).command.unwrap().flat_args(), flags, "{verb:?}");
        }
    }

    #[test]
    fn each_vault_verb_desugars_to_the_same_cli_as_its_flag() {
        for (verb, flags) in VERB_FLAGS {
            let desugared = parse(verb).desugar_command().unwrap();
            let flat = parse(flags);
            assert_eq!(desugared.add_secret, flat.add_secret, "{verb:?}");
            assert_eq!(desugared.get_secret, flat.get_secret, "{verb:?}");
            assert_eq!(desugared.update_secret, flat.update_secret, "{verb:?}");
            assert_eq!(desugared.delete_secret, flat.delete_secret, "{verb:?}");
            assert_eq!(desugared.list_secrets, flat.list_secrets, "{verb:?}");
            assert!(desugared.command.is_none(), "{verb:?}");
            assert_eq!(desugared.desugared_args.unwrap(), flags, "{verb:?}");
        }
    }
}
