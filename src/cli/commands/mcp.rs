use super::HelpVerb;
use crate::cli::completer::{mcp_any_server_completer, mcp_server_completer};
use crate::cli::{McpScopeArg, McpTransportArg, mcp_scope_help};
use clap::{Args, Subcommand, ValueEnum, ValueHint};
use clap_complete::ArgValueCompleter;

#[derive(Args, Debug)]
#[command(
    arg_required_else_help = true,
    after_help = "Examples:\n  coyote mcp list\n  coyote mcp add fs -- npx <your-mcp-server>\n  coyote mcp get fs"
)]
pub(in crate::cli) struct McpCommand {
    #[command(subcommand)]
    verb: McpVerb,
}

impl McpCommand {
    pub(super) fn flat_args(&self) -> Vec<String> {
        self.verb.flat_args()
    }
}

#[derive(Subcommand, Debug)]
enum McpVerb {
    /// Add an MCP server: `-- <cmd> [args...]` for stdio, or `--url <URL>` for http/sse
    #[command(
        after_help = "Examples:\n  coyote mcp add github --transport http --url https://api.example.com/mcp\n  coyote mcp add fs -- npx <your-mcp-server>"
    )]
    Add(McpAddArgs),
    /// Remove an MCP server by name
    #[command(after_help = "Example:\n  coyote mcp remove github")]
    Remove {
        #[arg(value_name = "NAME", add = ArgValueCompleter::new(mcp_any_server_completer))]
        name: String,
        /// Scope to remove from: user or workspace. Default: user, then workspace
        #[arg(long, value_enum, value_name = "SCOPE")]
        scope: Option<McpScopeArg>,
        /// Remove without asking for confirmation
        #[arg(long, alias = "mcp-force")]
        force: bool,
    },
    /// List all configured MCP servers (user + workspace scopes)
    #[command(after_help = "Example:\n  coyote mcp list")]
    List {
        /// List only this scope: user or workspace. Default: both
        #[arg(long, value_enum, value_name = "SCOPE")]
        scope: Option<McpScopeArg>,
    },
    /// Show the JSON config for one MCP server
    #[command(after_help = "Example:\n  coyote mcp get github")]
    Get {
        #[arg(value_name = "NAME", add = ArgValueCompleter::new(mcp_any_server_completer))]
        name: String,
        /// Scope to look in: user or workspace. Default: user, then workspace
        #[arg(long, value_enum, value_name = "SCOPE")]
        scope: Option<McpScopeArg>,
    },
    /// Authenticate with an OAuth-protected remote MCP server
    #[command(after_help = "Example:\n  coyote mcp auth github")]
    Auth {
        #[arg(value_name = "SERVER_NAME", add = ArgValueCompleter::new(mcp_server_completer))]
        name: String,
    },
    /// Print this message or the help of the given subcommand(s)
    #[command(after_help = "Example:\n  coyote mcp help add")]
    Help(HelpVerb),
}

#[derive(Args, Debug)]
struct McpAddArgs {
    #[arg(value_name = "NAME")]
    name: String,
    /// Transport: stdio (default when `--` is present), http, or sse
    #[arg(long, value_enum, value_name = "TRANSPORT")]
    transport: Option<McpTransportArg>,
    /// URL of an http/sse MCP server
    #[arg(long, value_name = "URL")]
    url: Option<String>,
    #[arg(long, value_enum, value_name = "SCOPE", help = mcp_scope_help())]
    scope: Option<McpScopeArg>,
    /// Environment variable for a stdio server (repeatable): --env KEY=VALUE
    #[arg(long, value_name = "KEY=VALUE")]
    env: Vec<String>,
    /// HTTP header for an http/sse server (repeatable): --header "Name: Value"
    #[arg(long, value_name = "HEADER")]
    header: Vec<String>,
    /// Working directory for a stdio server
    #[arg(long, value_name = "PATH", value_hint = ValueHint::AnyPath)]
    cwd: Option<String>,
    /// OAuth client ID for an http/sse server
    #[arg(long, value_name = "ID")]
    client_id: Option<String>,
    /// OAuth client secret for an http/sse server (use {{NAME}} to reference a vault secret)
    #[arg(long, value_name = "SECRET")]
    client_secret: Option<String>,
    /// OAuth callback port for an http/sse server
    #[arg(long, value_name = "PORT")]
    callback_port: Option<u16>,
    /// OAuth redirect host for an http/sse server
    #[arg(long, value_name = "HOST")]
    redirect_host: Option<String>,
    /// Overwrite the server if it already exists, without asking
    #[arg(long, alias = "mcp-force")]
    force: bool,
    /// Stdio command: everything after `--` is passed to the server verbatim
    #[arg(last = true, allow_hyphen_values = true, value_name = "CMD")]
    command: Vec<String>,
}

impl McpVerb {
    /// Values are attached with `=` so one starting with `-` is not read back
    /// as a flag when the flat args are parsed again.
    fn flat_args(&self) -> Vec<String> {
        match self {
            Self::Add(add) => add.flat_args(),
            Self::Remove { name, scope, force } => {
                let mut args = vec![format!("--mcp-remove={name}")];
                args.extend(scope_arg(*scope));
                if *force {
                    args.push("--mcp-force".to_string());
                }
                args
            }
            Self::List { scope } => {
                let mut args = vec!["--mcp-list".to_string()];
                args.extend(scope_arg(*scope));
                args
            }
            Self::Get { name, scope } => {
                let mut args = vec![format!("--mcp-get={name}")];
                args.extend(scope_arg(*scope));
                args
            }
            Self::Auth { name } => vec![format!("--auth-mcp={name}")],
            Self::Help(help) => help.flat_args(&["mcp"]),
        }
    }
}

impl McpAddArgs {
    fn flat_args(&self) -> Vec<String> {
        let mut args = vec![format!("--mcp-add={}", self.name)];
        if let Some(transport) = self.transport {
            args.push(format!("--transport={}", value_name(transport)));
        }
        args.extend(self.url.iter().map(|url| format!("--url={url}")));
        args.extend(scope_arg(self.scope));
        args.extend(self.env.iter().map(|env| format!("--env={env}")));
        args.extend(
            self.header
                .iter()
                .map(|header| format!("--header={header}")),
        );
        args.extend(self.cwd.iter().map(|cwd| format!("--cwd={cwd}")));
        args.extend(self.client_id.iter().map(|id| format!("--client-id={id}")));
        args.extend(
            self.client_secret
                .iter()
                .map(|secret| format!("--client-secret={secret}")),
        );
        args.extend(
            self.callback_port
                .iter()
                .map(|port| format!("--callback-port={port}")),
        );
        args.extend(
            self.redirect_host
                .iter()
                .map(|host| format!("--redirect-host={host}")),
        );
        if self.force {
            args.push("--mcp-force".to_string());
        }
        if !self.command.is_empty() {
            args.push("--".to_string());
            args.extend(self.command.iter().cloned());
        }
        args
    }
}

fn scope_arg(scope: Option<McpScopeArg>) -> Option<String> {
    scope.map(|scope| format!("--scope={}", value_name(scope)))
}

/// The name clap accepts for `value` on the command line.
fn value_name(value: impl ValueEnum) -> String {
    value
        .to_possible_value()
        .expect("the MCP value enums skip no variants")
        .get_name()
        .to_string()
}

#[cfg(test)]
mod tests {
    use crate::cli::Cli;
    use clap::{CommandFactory, Parser};

    /// Each verb and the flat flags it stands for.
    const VERB_FLAGS: [(&[&str], &[&str]); 17] = [
        (
            &["mcp", "add", "foo", "--", "npx", "srv", "--flag"],
            &["--mcp-add=foo", "--", "npx", "srv", "--flag"],
        ),
        (
            &[
                "mcp",
                "add",
                "foo",
                "--transport",
                "http",
                "--url",
                "https://h/mcp",
                "--header",
                "A: b",
                "--header",
                "C: d",
            ],
            &[
                "--mcp-add=foo",
                "--transport=http",
                "--url=https://h/mcp",
                "--header=A: b",
                "--header=C: d",
            ],
        ),
        (
            &[
                "mcp",
                "add",
                "s",
                "--scope",
                "workspace",
                "--env",
                "A=1",
                "--env",
                "B=2",
                "--cwd",
                "/tmp",
                "--",
                "npx",
                "-y",
                "srv",
            ],
            &[
                "--mcp-add=s",
                "--scope=workspace",
                "--env=A=1",
                "--env=B=2",
                "--cwd=/tmp",
                "--",
                "npx",
                "-y",
                "srv",
            ],
        ),
        (
            &[
                "mcp",
                "add",
                "o",
                "--transport",
                "sse",
                "--url",
                "https://h/sse",
                "--client-id",
                "cid",
                "--client-secret",
                "{{SECRET}}",
                "--callback-port",
                "8123",
                "--redirect-host",
                "localhost",
            ],
            &[
                "--mcp-add=o",
                "--transport=sse",
                "--url=https://h/sse",
                "--client-id=cid",
                "--client-secret={{SECRET}}",
                "--callback-port=8123",
                "--redirect-host=localhost",
            ],
        ),
        (
            &["mcp", "add", "foo", "--force", "--", "echo"],
            &["--mcp-add=foo", "--mcp-force", "--", "echo"],
        ),
        (
            &["mcp", "add", "foo", "--mcp-force", "--", "echo"],
            &["--mcp-add=foo", "--mcp-force", "--", "echo"],
        ),
        (
            &["mcp", "add", "foo", "--url", "https://h", "--header=-x"],
            &["--mcp-add=foo", "--url=https://h", "--header=-x"],
        ),
        (&["mcp", "remove", "foo"], &["--mcp-remove=foo"]),
        (
            &["mcp", "remove", "foo", "--scope", "user", "--force"],
            &["--mcp-remove=foo", "--scope=user", "--mcp-force"],
        ),
        (
            &["mcp", "remove", "foo", "--mcp-force"],
            &["--mcp-remove=foo", "--mcp-force"],
        ),
        (&["mcp", "list"], &["--mcp-list"]),
        (
            &["mcp", "list", "--scope", "workspace"],
            &["--mcp-list", "--scope=workspace"],
        ),
        (&["mcp", "get", "foo"], &["--mcp-get=foo"]),
        (
            &["mcp", "get", "X", "--scope", "user"],
            &["--mcp-get=X", "--scope=user"],
        ),
        (&["mcp", "get", "--", "-x"], &["--mcp-get=-x"]),
        (&["mcp", "auth", "foo"], &["--auth-mcp=foo"]),
        (&["mcp", "auth", "--", "-x"], &["--auth-mcp=-x"]),
    ];

    fn parse(args: &[&str]) -> Cli {
        let mut full_args = vec!["coyote"];
        full_args.extend_from_slice(args);
        Cli::try_parse_from(full_args).unwrap()
    }

    #[test]
    fn each_mcp_verb_translates_to_its_flags() {
        for (verb, flags) in VERB_FLAGS {
            assert_eq!(parse(verb).command.unwrap().flat_args(), flags, "{verb:?}");
        }
    }

    #[test]
    fn each_mcp_verb_desugars_to_the_same_cli_as_its_flags() {
        for (verb, flags) in VERB_FLAGS {
            let desugared = parse(verb).desugar_command().unwrap();
            let flat = parse(flags);
            assert_eq!(desugared.mcp_add, flat.mcp_add, "{verb:?}");
            assert_eq!(desugared.mcp_remove, flat.mcp_remove, "{verb:?}");
            assert_eq!(desugared.mcp_list, flat.mcp_list, "{verb:?}");
            assert_eq!(desugared.mcp_get, flat.mcp_get, "{verb:?}");
            assert_eq!(desugared.auth_mcp, flat.auth_mcp, "{verb:?}");
            assert_eq!(desugared.transport, flat.transport, "{verb:?}");
            assert_eq!(desugared.url, flat.url, "{verb:?}");
            assert_eq!(desugared.scope, flat.scope, "{verb:?}");
            assert_eq!(desugared.env, flat.env, "{verb:?}");
            assert_eq!(desugared.header, flat.header, "{verb:?}");
            assert_eq!(desugared.cwd, flat.cwd, "{verb:?}");
            assert_eq!(desugared.client_id, flat.client_id, "{verb:?}");
            assert_eq!(desugared.client_secret, flat.client_secret, "{verb:?}");
            assert_eq!(desugared.callback_port, flat.callback_port, "{verb:?}");
            assert_eq!(desugared.redirect_host, flat.redirect_host, "{verb:?}");
            assert_eq!(desugared.mcp_force, flat.mcp_force, "{verb:?}");
            assert_eq!(desugared.mcp_command, flat.mcp_command, "{verb:?}");
            assert!(desugared.command.is_none(), "{verb:?}");
            assert_eq!(desugared.desugared_args.unwrap(), flags, "{verb:?}");
        }
    }

    #[test]
    fn verb_values_reach_the_flat_fields() {
        let stdio = parse(&["mcp", "add", "foo", "--", "npx", "srv", "--flag"])
            .desugar_command()
            .unwrap();
        assert_eq!(stdio.mcp_command, ["npx", "srv", "--flag"]);

        let http = parse(&[
            "mcp",
            "add",
            "foo",
            "--url",
            "https://h",
            "--header",
            "A: b",
            "--header",
            "C: d",
            "--header=-x",
        ])
        .desugar_command()
        .unwrap();
        assert_eq!(http.header, ["A: b", "C: d", "-x"]);

        for force in ["--force", "--mcp-force"] {
            for verb in [
                &["mcp", "add", "foo", force, "--", "echo"][..],
                &["mcp", "remove", "foo", force][..],
            ] {
                assert!(parse(verb).desugar_command().unwrap().mcp_force, "{verb:?}");
            }
        }

        let dash_name = parse(&["mcp", "get", "--", "-x"])
            .desugar_command()
            .unwrap();
        assert_eq!(dash_name.mcp_get.as_deref(), Some("-x"));
    }

    #[test]
    fn mcp_add_and_remove_help_show_force_but_hide_the_mcp_force_alias() {
        for verb in ["add", "remove"] {
            let mut cli = Cli::command();
            let help = cli
                .find_subcommand_mut("mcp")
                .unwrap()
                .find_subcommand_mut(verb)
                .unwrap()
                .render_help()
                .to_string();

            assert!(help.contains("--force"), "{verb}: {help}");
            assert!(!help.contains("--mcp-force"), "{verb}: {help}");
        }
    }
}
