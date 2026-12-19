use crate::cli::{Cli, McpAddLine, McpScopeArg, McpTransportArg};
use crate::config::{ensure_parent_exists, live_prefix, paths};
use crate::events::Origin;
use crate::mcp::{JsonField, McpOAuthConfig, McpServer, McpServersConfig, McpTransportType};
use crate::prompt::{
    InquirePrompter, PromptAction, PromptAnswer, PromptRequest, Prompter, ask, require_human,
};
use crate::vault::{SECRET_RE, Vault};
use anyhow::{Context, Result, anyhow, bail};
use indexmap::{IndexMap, IndexSet};
use std::collections::HashSet;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

impl From<McpTransportArg> for McpTransportType {
    fn from(value: McpTransportArg) -> Self {
        match value {
            McpTransportArg::Stdio => McpTransportType::Stdio,
            McpTransportArg::Http => McpTransportType::Http,
            McpTransportArg::Sse => McpTransportType::Sse,
        }
    }
}

/// Where an add was asked for, which decides the flag spellings its
/// messages name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpAddSource {
    Cli,
    Repl,
    /// The MCP add form, whose job prints nothing: its result text is its
    /// only report.
    Popup,
}

impl McpAddSource {
    fn force_flag(self) -> &'static str {
        match self {
            McpAddSource::Cli => "--mcp-force (--force with `coyote mcp`)",
            McpAddSource::Repl | McpAddSource::Popup => "--force",
        }
    }

    fn stdio_example(self) -> String {
        match self {
            McpAddSource::Cli => {
                "coyote mcp add NAME -- npx <your-mcp-server>` or `--mcp-add NAME -- npx <your-mcp-server>"
                    .to_string()
            }
            McpAddSource::Repl | McpAddSource::Popup => {
                live_prefix().spell(".mcp add NAME -- npx <your-mcp-server>")
            }
        }
    }

    fn add_secret_hint(self, name: &str) -> String {
        match self {
            McpAddSource::Cli => format!("coyote --add-secret {name}"),
            McpAddSource::Repl | McpAddSource::Popup => {
                live_prefix().spell(&format!(".vault add {name}"))
            }
        }
    }

    fn reports_added_secrets(self) -> bool {
        matches!(self, McpAddSource::Cli | McpAddSource::Repl)
    }
}

/// The question carries the fact itself: a line printed before it would be
/// lost under the full-screen UI, and from a pop-up it would land in a
/// running turn's output.
fn missing_secret_question(name: &str) -> String {
    format!("Vault secret '{name}' is not stored yet. Add it to the vault now?")
}

/// One MCP server to add, as given on the command line or in the REPL.
#[derive(Debug, Clone)]
pub(crate) struct McpAddSpec {
    pub(crate) name: String,
    pub(crate) transport: Option<McpTransportType>,
    pub(crate) command: Vec<String>,
    pub(crate) url: Option<String>,
    pub(crate) scope: McpScopeArg,
    pub(crate) env: Vec<String>,
    pub(crate) header: Vec<String>,
    pub(crate) cwd: Option<String>,
    pub(crate) client_id: Option<String>,
    pub(crate) client_secret: Option<String>,
    pub(crate) callback_port: Option<u16>,
    pub(crate) redirect_host: Option<String>,
    pub(crate) force: bool,
    pub(crate) source: McpAddSource,
}

impl McpAddSpec {
    fn from_cli(cli: &Cli, name: &str) -> Self {
        Self {
            name: name.to_string(),
            transport: cli.transport.map(McpTransportType::from),
            command: cli.mcp_command.clone(),
            url: cli.url.clone(),
            scope: cli.scope.unwrap_or_default(),
            env: cli.env.clone(),
            header: cli.header.clone(),
            cwd: cli.cwd.clone(),
            client_id: cli.client_id.clone(),
            client_secret: cli.client_secret.clone(),
            callback_port: cli.callback_port,
            redirect_host: cli.redirect_host.clone(),
            force: cli.mcp_force,
            source: McpAddSource::Cli,
        }
    }

    pub(crate) fn from_line(line: McpAddLine, command: Vec<String>) -> Self {
        Self {
            name: line.name,
            transport: line.transport.map(McpTransportType::from),
            command,
            url: line.url,
            scope: line.scope.unwrap_or_default(),
            env: line.env,
            header: line.header,
            cwd: line.cwd,
            client_id: line.client_id,
            client_secret: line.client_secret,
            callback_port: line.callback_port,
            redirect_host: line.redirect_host,
            force: line.force,
            source: McpAddSource::Repl,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AddOutcome {
    /// Written to the mcp.json at this path.
    Added(PathBuf),
    /// The overwrite of an existing server was declined; nothing was written.
    Declined,
}

pub fn handle(cli: &Cli, vault: &Vault) -> Result<()> {
    if cli.mcp_list {
        return handle_list(cli.scope);
    }
    if let Some(name) = &cli.mcp_get {
        return handle_get(name, cli.scope);
    }
    if let Some(name) = &cli.mcp_remove {
        return handle_remove(name, cli.scope, cli.mcp_force);
    }
    if let Some(name) = &cli.mcp_add {
        return handle_add(cli, name, vault);
    }

    Ok(())
}

fn handle_list(scope: Option<McpScopeArg>) -> Result<()> {
    let show_user = scope != Some(McpScopeArg::Workspace);
    let show_workspace = scope != Some(McpScopeArg::User);

    if show_user {
        let user_path = paths::mcp_config_file();
        let user_cfg = load_config_raw(&user_path)?;
        println!("User ({})", user_path.display());
        print_server_list(&user_cfg);
    }

    if show_workspace {
        match paths::workspace_mcp_config_file() {
            Some(ws_path) => {
                let ws_cfg = load_config_raw(&ws_path)?;
                if show_user {
                    println!();
                }
                println!("Workspace ({})", ws_path.display());
                print_server_list(&ws_cfg);
            }
            None if scope == Some(McpScopeArg::Workspace) => {
                println!("Workspace: no mcp.json found in current directory");
            }
            None => {}
        }
    }

    Ok(())
}

fn print_server_list(cfg: &McpServersConfig) {
    if cfg.mcp_servers.is_empty() {
        println!("  (none)");
        return;
    }
    let name_width = cfg.mcp_servers.keys().map(String::len).max().unwrap_or(0);
    for (name, spec) in &cfg.mcp_servers {
        let transport = match spec.transport_type {
            McpTransportType::Stdio => "stdio",
            McpTransportType::Http => "http",
            McpTransportType::Sse => "sse",
        };
        let target = spec.url.clone().unwrap_or_else(|| {
            let cmd = spec.command.clone().unwrap_or_default();
            let args = spec.args.as_ref().map(|a| a.join(" ")).unwrap_or_default();
            if args.is_empty() {
                cmd
            } else {
                format!("{cmd} {args}")
            }
        });
        println!(
            "  {name:<name_width$}  {transport:<5}  {target}",
            name_width = name_width
        );
    }
}

fn handle_get(name: &str, scope: Option<McpScopeArg>) -> Result<()> {
    let (path, cfg) = load_for_scope_or_search(name, scope)?;
    let spec = cfg
        .mcp_servers
        .get(name)
        .ok_or_else(|| anyhow!("MCP server '{name}' not found"))?;
    let pretty =
        serde_json::to_string_pretty(spec).context("failed to serialize MCP server config")?;
    println!("# {}", path.display());
    println!("{pretty}");

    Ok(())
}

#[derive(Debug)]
enum ChangeOutcome {
    Done,
    RemoveAborted,
    AddAborted,
}

impl ChangeOutcome {
    fn abort_line(&self) -> Option<&'static str> {
        match self {
            Self::Done => None,
            Self::RemoveAborted => Some("Aborted."),
            Self::AddAborted => Some(
                "Aborted. Use --mcp-force (--force with `coyote mcp`) to overwrite without prompting.",
            ),
        }
    }
}

fn handle_remove(name: &str, scope: Option<McpScopeArg>, force: bool) -> Result<()> {
    if let Some(line) = remove_with(name, scope, force, &terminal_prompter())?.abort_line() {
        println!("{line}");
    }
    Ok(())
}

fn remove_with(
    name: &str,
    scope: Option<McpScopeArg>,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<ChangeOutcome> {
    let (path, mut cfg) = load_for_scope_or_search(name, scope)?;
    if !force
        && !confirm_or_refuse(
            prompter,
            format_args!("remove MCP server '{name}'"),
            format!("Remove MCP server '{name}' from {}?", path.display()),
            " or pass --mcp-force (--force with `coyote mcp`).",
        )?
    {
        return Ok(ChangeOutcome::RemoveAborted);
    }

    cfg.mcp_servers.shift_remove(name);
    save_config(&path, &cfg)?;
    println!("✓ Removed MCP server '{name}' from {}", path.display());

    Ok(ChangeOutcome::Done)
}

fn handle_add(cli: &Cli, name: &str, vault: &Vault) -> Result<()> {
    if let Some(line) = add_with(cli, name, vault, &terminal_prompter())?.abort_line() {
        println!("{line}");
    }
    Ok(())
}

fn add_with(
    cli: &Cli,
    name: &str,
    vault: &Vault,
    prompter: &dyn Prompter,
) -> Result<ChangeOutcome> {
    let spec = McpAddSpec::from_cli(cli, name);
    match add_server(&spec, vault, prompter)? {
        AddOutcome::Added(path) => {
            println!("✓ Added MCP server '{name}' to {}", path.display());
            Ok(ChangeOutcome::Done)
        }
        AddOutcome::Declined => Ok(ChangeOutcome::AddAborted),
    }
}

/// Writes `spec` to the mcp.json of its scope. An existing server of the
/// same name is overwritten only with `force` or a yes from `prompter`, and
/// vault secrets the values reference but the vault lacks are asked for.
pub(crate) fn add_server(
    spec: &McpAddSpec,
    vault: &Vault,
    prompter: &dyn Prompter,
) -> Result<AddOutcome> {
    let name = spec.name.as_str();
    validate_name(name)?;
    let server = build_server(spec)?;
    server.validate(name)?;

    let path = write_path_for_scope(spec.scope);
    let mut cfg = load_config_raw(&path)?;

    if cfg.mcp_servers.contains_key(name) && !spec.force {
        let ok = confirm_or_refuse(
            prompter,
            format_args!("overwrite MCP server '{name}'"),
            format!(
                "MCP server '{name}' already exists in {}. Overwrite?",
                path.display()
            ),
            &format!(" or pass {}.", spec.source.force_flag()),
        )?;
        if !ok {
            return Ok(AddOutcome::Declined);
        }
    }

    provision_secrets(spec, vault, prompter)?;

    cfg.mcp_servers.insert(name.to_string(), server);
    save_config(&path, &cfg)?;

    Ok(AddOutcome::Added(path))
}

#[expect(
    clippy::disallowed_methods,
    reason = "the --mcp flow; the process never reaches a UI"
)]
fn terminal_prompter() -> InquirePrompter {
    InquirePrompter::new(Arc::default())
}

/// A yes/no question defaulting to no. A run with nowhere to ask is
/// refused in the shared shape rather than left on a widget nothing can
/// answer; `remedy` names the flag that skips it.
fn confirm_or_refuse(
    prompter: &dyn Prompter,
    action: fmt::Arguments<'_>,
    question: String,
    remedy: &str,
) -> Result<bool> {
    require_human(prompter, action, remedy)?;
    crate::prompt::confirm(prompter, question, false)
}

pub(crate) fn validate_name(name: &str) -> Result<()> {
    if name.is_empty() {
        bail!("MCP server name cannot be empty");
    }

    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        bail!("Invalid MCP server name '{name}': only letters, digits, '-', and '_' are allowed");
    }

    Ok(())
}

pub(crate) fn parse_env_pair(kv: &str) -> Result<(String, String)> {
    let (k, v) = kv
        .split_once('=')
        .ok_or_else(|| anyhow!("expected KEY=VALUE"))?;
    if k.is_empty() {
        bail!("KEY cannot be empty");
    }
    Ok((k.to_string(), v.to_string()))
}

pub(crate) fn parse_header(h: &str) -> Result<(String, String)> {
    let (name, value) = h
        .split_once(':')
        .ok_or_else(|| anyhow!("expected 'Name: Value'"))?;
    let name = name.trim();
    if name.is_empty() {
        bail!("header name cannot be empty");
    }
    Ok((name.to_string(), value.trim_start_matches(' ').to_string()))
}

/// Whether `line`, fenced or not, is a `.mcp add` or `/mcp add` line whose
/// client secret, env value or header value is not a vault reference. A line
/// that does not parse counts as holding one.
pub(crate) fn line_holds_literal_secret(line: &str) -> bool {
    let line = crate::repl::unfence(line).trim();
    let Some(args) = line
        .strip_prefix(".mcp")
        .or_else(|| line.strip_prefix("/mcp"))
    else {
        return false;
    };
    if !args.starts_with(char::is_whitespace) {
        return false;
    }
    let mut parts = args.trim_start().splitn(2, char::is_whitespace);
    if parts.next() != Some("add") {
        return false;
    }
    let rest = parts.next().map(str::trim).unwrap_or("");
    if rest.is_empty() {
        return false;
    }
    let (words, command) = crate::repl::split_args_text(rest, cfg!(windows));
    if has_unclosed_quote(&rest[..rest.len() - command.len()]) {
        return true;
    }
    if words.iter().any(|w| w == "-h" || w == "--help") && !names_secret_flag(&words) {
        return false;
    }
    let Ok(parsed) = McpAddLine::parse_words(&words) else {
        return true;
    };
    parsed
        .client_secret
        .as_deref()
        .is_some_and(|value| !is_whole_secret_ref(value))
        || parsed.env.iter().any(|pair| {
            pair.split_once('=')
                .is_none_or(|(_, value)| !is_whole_secret_ref(value))
        })
        || parsed.header.iter().any(|header| {
            header
                .split_once(':')
                .is_none_or(|(_, value)| !is_header_secret_ref(value))
        })
}

fn names_secret_flag(words: &[String]) -> bool {
    words.iter().any(|word| {
        ["--client-secret", "--env", "--header"]
            .iter()
            .any(|flag| word.starts_with(flag))
    })
}

/// Mirrors the quote tracking of `split_args_text`, which drops an unclosed
/// quote's state without reporting it.
fn has_unclosed_quote(text: &str) -> bool {
    let mut open: Option<char> = None;
    for c in text.chars() {
        match open {
            Some(quote) if quote == c => open = None,
            Some(_) => {}
            None if matches!(c, '\'' | '"' | '`') => open = Some(c),
            None => {}
        }
    }
    open.is_some()
}

fn is_whole_secret_ref(value: &str) -> bool {
    let value = value.trim();
    matches!(SECRET_RE.find(value), Ok(Some(m)) if m.start() == 0 && m.end() == value.len())
}

/// A reference alone or after one auth-scheme word, as in `Bearer {{TOKEN}}`.
fn is_header_secret_ref(value: &str) -> bool {
    let value = value.trim();
    is_whole_secret_ref(value)
        || value
            .split_once(char::is_whitespace)
            .is_some_and(|(scheme, reference)| {
                !scheme.is_empty()
                    && scheme.chars().all(|c| c.is_ascii_alphabetic())
                    && is_whole_secret_ref(reference)
            })
}

fn build_server(spec: &McpAddSpec) -> Result<McpServer> {
    let has_command = !spec.command.is_empty();
    let has_url = spec.url.is_some();

    let transport = spec.transport.clone().unwrap_or(if has_command {
        McpTransportType::Stdio
    } else {
        McpTransportType::Http
    });

    match transport {
        McpTransportType::Stdio => build_stdio(spec, has_url),
        McpTransportType::Http | McpTransportType::Sse => {
            build_remote(spec, transport, has_command)
        }
    }
}

fn build_stdio(spec: &McpAddSpec, has_url: bool) -> Result<McpServer> {
    if spec.command.is_empty() {
        bail!(
            "stdio MCP server requires a command. Pass it after `--`, e.g. `{}`",
            spec.source.stdio_example()
        );
    }
    if has_url {
        bail!("stdio MCP server does not accept --url");
    }
    if !spec.header.is_empty() {
        bail!("stdio MCP server does not accept --header");
    }
    if spec.client_id.is_some()
        || spec.client_secret.is_some()
        || spec.callback_port.is_some()
        || spec.redirect_host.is_some()
    {
        bail!("stdio MCP server does not accept OAuth flags");
    }

    let (cmd, args) = spec.command.split_first().unwrap();

    let mut env: IndexMap<String, JsonField> = IndexMap::new();
    for kv in &spec.env {
        let (k, v) = parse_env_pair(kv).map_err(|e| anyhow!("invalid --env value '{kv}': {e}"))?;
        env.insert(k, JsonField::Str(v));
    }

    Ok(McpServer {
        transport_type: McpTransportType::Stdio,
        command: Some(cmd.clone()),
        args: (!args.is_empty()).then(|| args.to_vec()),
        env: (!env.is_empty()).then_some(env),
        cwd: spec.cwd.clone(),
        url: None,
        headers: None,
        oauth: None,
        allowed_tools: None,
        initialize_timeout: None,
    })
}

fn build_remote(
    spec: &McpAddSpec,
    transport: McpTransportType,
    has_command: bool,
) -> Result<McpServer> {
    if has_command {
        bail!(
            "http/sse MCP server does not accept a trailing `-- <cmd>`. Use `--url` \
             to specify the endpoint."
        );
    }
    let url = spec
        .url
        .clone()
        .ok_or_else(|| anyhow!("http/sse MCP server requires --url <URL>"))?;
    if !spec.env.is_empty() {
        bail!("http/sse MCP server does not accept --env; use --header instead");
    }
    if spec.cwd.is_some() {
        bail!("http/sse MCP server does not accept --cwd");
    }

    let mut headers: IndexMap<String, String> = IndexMap::new();
    for h in &spec.header {
        let (name, value) =
            parse_header(h).map_err(|e| anyhow!("invalid --header value '{h}': {e}"))?;
        headers.insert(name, value);
    }

    let oauth = if spec.client_id.is_some()
        || spec.client_secret.is_some()
        || spec.callback_port.is_some()
        || spec.redirect_host.is_some()
    {
        Some(McpOAuthConfig {
            client_id: spec.client_id.clone(),
            client_secret: spec.client_secret.clone(),
            callback_port: spec.callback_port,
            redirect_host: spec.redirect_host.clone(),
        })
    } else {
        None
    };

    Ok(McpServer {
        transport_type: transport,
        command: None,
        args: None,
        env: None,
        cwd: None,
        url: Some(url),
        headers: (!headers.is_empty()).then_some(headers),
        oauth,
        allowed_tools: None,
        initialize_timeout: None,
    })
}

fn provision_secrets(spec: &McpAddSpec, vault: &Vault, prompter: &dyn Prompter) -> Result<()> {
    let mut sources: Vec<&str> = Vec::new();
    if let Some(s) = spec.url.as_deref() {
        sources.push(s);
    }
    if let Some(s) = spec.client_secret.as_deref() {
        sources.push(s);
    }
    if let Some(s) = spec.client_id.as_deref() {
        sources.push(s);
    }
    if let Some(s) = spec.redirect_host.as_deref() {
        sources.push(s);
    }
    if let Some(s) = spec.cwd.as_deref() {
        sources.push(s);
    }
    sources.extend(spec.env.iter().map(String::as_str));
    sources.extend(spec.header.iter().map(String::as_str));

    let mut needed: IndexSet<String> = IndexSet::new();
    for value in sources {
        for caps in SECRET_RE.captures_iter(value).filter_map(Result::ok) {
            if let Some(m) = caps.get(1) {
                needed.insert(m.as_str().trim().to_string());
            }
        }
    }

    if needed.is_empty() {
        return Ok(());
    }

    let existing: HashSet<String> = vault.list_secrets(false)?.into_iter().collect();
    let missing: Vec<&str> = needed
        .iter()
        .filter(|name| !existing.contains(*name))
        .map(String::as_str)
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    refuse_missing_secrets_without_a_terminal(prompter, spec.source, &spec.name, &missing)?;
    for name in missing {
        let ok = crate::prompt::confirm(prompter, missing_secret_question(name), true)?;
        if !ok {
            bail!(
                "Vault secret '{name}' is required by the config; aborting. \
                 Add it later with `{}`.",
                spec.source.add_secret_hint(name)
            );
        }
        require_human(prompter, format_args!("add secret '{name}'"), ".")?;
        let value = ask_secret_value(prompter)?;
        vault.set_secret_value(name, &value)?;
        if spec.source.reports_added_secrets() {
            println!("✓ Secret '{name}' added to the vault."); // debris-exempt: keeps the CLI output identical
        }
    }

    Ok(())
}

/// The secret's value, masked, re-asked until it is non-empty.
fn ask_secret_value(prompter: &dyn Prompter) -> Result<String> {
    let label = "Enter the secret value:";
    let mut question = label.to_string();
    loop {
        let req = PromptRequest::new(PromptAction::Password, &question, Origin::detached());
        let value = ask(prompter, req)
            .and_then(PromptAnswer::into_text)
            .with_context(|| "unable to read secret from input")?;
        if value.is_empty() {
            question = crate::prompt::reask("A response is required.", label);
            continue;
        }
        return Ok(value);
    }
}

/// Each missing secret is asked for and then entered on the terminal, so
/// a run with nowhere to ask is refused before the first question rather
/// than part way through the list.
fn refuse_missing_secrets_without_a_terminal(
    prompter: &dyn Prompter,
    source: McpAddSource,
    server: &str,
    missing: &[&str],
) -> Result<()> {
    let commands: Vec<String> = missing
        .iter()
        .map(|name| format!("`{}`", source.add_secret_hint(name)))
        .collect();
    require_human(
        prompter,
        format_args!("provision the MCP secrets for '{server}'"),
        format_args!(
            " or add them to the vault first with {}.",
            commands.join(", ")
        ),
    )
}

fn load_for_scope_or_search(
    name: &str,
    scope: Option<McpScopeArg>,
) -> Result<(PathBuf, McpServersConfig)> {
    if let Some(s) = scope {
        let path = match s {
            McpScopeArg::User => paths::mcp_config_file(),
            McpScopeArg::Workspace => paths::workspace_mcp_config_file()
                .ok_or_else(|| anyhow!("no workspace mcp.json found in the current directory"))?,
        };
        let cfg = load_config_raw(&path)?;
        if !cfg.mcp_servers.contains_key(name) {
            bail!(
                "MCP server '{name}' not found in {} scope ({})",
                scope_label(s),
                path.display()
            );
        }

        return Ok((path, cfg));
    }

    let user_path = paths::mcp_config_file();
    let user_cfg = load_config_raw(&user_path)?;
    if user_cfg.mcp_servers.contains_key(name) {
        return Ok((user_path, user_cfg));
    }

    if let Some(ws_path) = paths::workspace_mcp_config_file() {
        let ws_cfg = load_config_raw(&ws_path)?;
        if ws_cfg.mcp_servers.contains_key(name) {
            return Ok((ws_path, ws_cfg));
        }
    }

    bail!("MCP server '{name}' not found in any scope");
}

fn write_path_for_scope(scope: McpScopeArg) -> PathBuf {
    match scope {
        McpScopeArg::User => paths::mcp_config_file(),
        McpScopeArg::Workspace => paths::workspace_mcp_config_file()
            .unwrap_or_else(|| paths::workspace_config_dir().join("mcp.json")),
    }
}

fn scope_label(scope: McpScopeArg) -> &'static str {
    match scope {
        McpScopeArg::User => "user",
        McpScopeArg::Workspace => "workspace",
    }
}

fn load_config_raw(path: &Path) -> Result<McpServersConfig> {
    if !path.exists() {
        return Ok(McpServersConfig {
            mcp_servers: IndexMap::new(),
            ..Default::default()
        });
    }

    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read MCP config at {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(McpServersConfig {
            mcp_servers: IndexMap::new(),
            ..Default::default()
        });
    }

    serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse MCP config at {}", path.display()))
}

fn save_config(path: &Path, config: &McpServersConfig) -> Result<()> {
    ensure_parent_exists(path)?;
    let serialized =
        serde_json::to_string_pretty(config).context("failed to serialize MCP config")?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &serialized)
        .with_context(|| format!("failed to write temporary MCP config at {}", tmp.display()))?;
    fs::rename(&tmp, path)
        .with_context(|| format!("failed to finalize MCP config at {}", path.display()))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::conflict::prompt_script;
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::testing::{TempLocalVault, TestConfigDirGuard};
    use clap::Parser;
    use serial_test::serial;

    #[test]
    #[serial]
    fn without_a_terminal_missing_mcp_secrets_are_refused_before_asking() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install_non_interactive();

        let err = refuse_missing_secrets_without_a_terminal(
            &ScriptedPrompter::refusing(),
            McpAddSource::Cli,
            "github",
            &["GH_TOKEN", "GH_USER"],
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to provision the MCP secrets for 'github' non-interactively. \
             Re-run in a terminal or add them to the vault first with \
             `coyote --add-secret GH_TOKEN`, `coyote --add-secret GH_USER`."
        );
    }

    #[test]
    #[serial]
    fn without_a_terminal_a_repl_add_names_the_vault_add_command() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install_non_interactive();

        let err = refuse_missing_secrets_without_a_terminal(
            &ScriptedPrompter::refusing(),
            McpAddSource::Repl,
            "github",
            &["GH_TOKEN"],
        )
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to provision the MCP secrets for 'github' non-interactively. \
             Re-run in a terminal or add them to the vault first with `.vault add GH_TOKEN`."
        );
    }

    #[test]
    fn missing_secret_question_states_the_fact() {
        assert_eq!(
            missing_secret_question("GH_TOKEN"),
            "Vault secret 'GH_TOKEN' is not stored yet. Add it to the vault now?"
        );
    }

    #[test]
    fn only_a_cli_or_repl_add_reports_the_secrets_it_adds() {
        assert!(McpAddSource::Cli.reports_added_secrets());
        assert!(McpAddSource::Repl.reports_added_secrets());
        assert!(!McpAddSource::Popup.reports_added_secrets());
    }

    /// A pop-up add asks for a missing secret through its prompter, and
    /// stores the answer before writing the server.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_popup_add_stores_the_missing_secret_it_asks_for() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install(&[]);
        let dir = TestConfigDirGuard::new("mcp-add-popup-secret");
        let store = TempLocalVault::new("mcp-add-popup-secret");
        let mut spec = repl_spec(
            &[
                "docs",
                "--url",
                "https://mcp.example.test/docs",
                "--header",
                "Authorization: Bearer {{DOCS_TOKEN}}",
            ],
            &[],
        );
        spec.source = McpAddSource::Popup;
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(true),
            PromptAnswer::Text("tok-123".to_string()),
        ]);

        let outcome = add_server(&spec, &store.vault, &prompter).unwrap();

        assert_eq!(outcome, AddOutcome::Added(dir.path.join("mcp.json")));
        let questions: Vec<String> = prompter
            .requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(
            questions,
            [
                "Vault secret 'DOCS_TOKEN' is not stored yet. Add it to the vault now?",
                "Enter the secret value:",
            ]
        );
        assert_eq!(
            store.vault.get_secret("DOCS_TOKEN", false).unwrap(),
            "tok-123"
        );
    }

    #[test]
    fn parse_env_pair_splits_at_the_first_equals_sign() {
        assert_eq!(
            parse_env_pair("TOKEN=a=b").unwrap(),
            ("TOKEN".to_string(), "a=b".to_string())
        );
        assert_eq!(
            parse_env_pair("TOKEN").unwrap_err().to_string(),
            "expected KEY=VALUE"
        );
        assert_eq!(
            parse_env_pair("=x").unwrap_err().to_string(),
            "KEY cannot be empty"
        );
    }

    #[test]
    fn parse_header_trims_the_name_and_the_space_after_the_colon() {
        assert_eq!(
            parse_header(" X-Team : docs:1").unwrap(),
            ("X-Team".to_string(), "docs:1".to_string())
        );
        assert_eq!(
            parse_header("X-Team").unwrap_err().to_string(),
            "expected 'Name: Value'"
        );
        assert_eq!(
            parse_header(" : docs").unwrap_err().to_string(),
            "header name cannot be empty"
        );
    }

    #[test]
    #[serial]
    fn with_a_terminal_missing_mcp_secrets_go_on_to_be_asked_for() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install(&[]);

        refuse_missing_secrets_without_a_terminal(
            &ScriptedPrompter::refusing(),
            McpAddSource::Cli,
            "github",
            &["GH_TOKEN"],
        )
        .unwrap();
    }

    /// A config dir holding a user mcp.json with one server, plus the
    /// config.yaml the vault needs to open.
    fn config_dir_with_server(label: &str, name: &str) -> TestConfigDirGuard {
        let guard = TestConfigDirGuard::new(&format!("mcp-{label}"));
        fs::write(
            guard.path.join("config.yaml"),
            "vault_password_file: /dev/null\n",
        )
        .unwrap();
        fs::write(
            guard.path.join("mcp.json"),
            format!(
                r#"{{"mcpServers":{{"{name}":{{"type":"http","url":"https://example.test/mcp"}}}}}}"#
            ),
        )
        .unwrap();
        guard
    }

    fn mcp_json(dir: &TestConfigDirGuard) -> String {
        fs::read_to_string(dir.path.join("mcp.json")).unwrap()
    }

    #[test]
    #[serial]
    fn without_a_terminal_removing_an_mcp_server_is_refused_before_asking() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install_non_interactive();
        let dir = config_dir_with_server("remove", "github");
        let before = mcp_json(&dir);

        let err = handle_remove("github", Some(McpScopeArg::User), false).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to remove MCP server 'github' non-interactively. \
             Re-run in a terminal or pass --mcp-force (--force with `coyote mcp`)."
        );
        assert_eq!(mcp_json(&dir), before);
    }

    #[test]
    #[serial]
    fn without_a_terminal_overwriting_an_mcp_server_is_refused_before_asking() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install_non_interactive();
        let dir = config_dir_with_server("overwrite", "github");
        let before = mcp_json(&dir);
        let cli = Cli::try_parse_from([
            "coyote",
            "--mcp-add",
            "github",
            "--url",
            "https://example.test/other",
        ])
        .unwrap();
        let vault = Vault::init_bare().unwrap();

        let err = handle_add(&cli, "github", &vault).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to overwrite MCP server 'github' non-interactively. \
             Re-run in a terminal or pass --mcp-force (--force with `coyote mcp`)."
        );
        assert_eq!(mcp_json(&dir), before);
    }

    #[test]
    #[serial]
    fn declining_to_remove_an_mcp_server_keeps_it() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install(&[]);
        let dir = config_dir_with_server("remove-declined", "github");
        let before = mcp_json(&dir);
        let declining = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);

        let outcome = remove_with("github", Some(McpScopeArg::User), false, &declining).unwrap();

        assert_eq!(outcome.abort_line(), Some("Aborted."));
        assert_eq!(declining.requests().len(), 1);
        assert_eq!(mcp_json(&dir), before);
        let cfg = load_config_raw(&dir.path.join("mcp.json")).unwrap();
        assert!(cfg.mcp_servers.contains_key("github"));
    }

    #[test]
    #[serial]
    fn declining_to_overwrite_an_mcp_server_leaves_the_file_alone() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install(&[]);
        let dir = config_dir_with_server("overwrite-declined", "github");
        let before = mcp_json(&dir);
        let cli = Cli::try_parse_from([
            "coyote",
            "--mcp-add",
            "github",
            "--url",
            "https://example.test/other",
        ])
        .unwrap();
        let vault = Vault::init_bare().unwrap();
        let declining = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);

        let outcome = add_with(&cli, "github", &vault, &declining).unwrap();

        assert_eq!(
            outcome.abort_line(),
            Some(
                "Aborted. Use --mcp-force (--force with `coyote mcp`) to overwrite without prompting."
            )
        );
        assert_eq!(declining.requests().len(), 1);
        assert_eq!(mcp_json(&dir), before);
    }

    fn repl_spec(args: &[&str], command: &[&str]) -> McpAddSpec {
        let words: Vec<String> = args.iter().map(ToString::to_string).collect();
        let line = McpAddLine::parse_words(&words).unwrap();
        McpAddSpec::from_line(line, command.iter().map(ToString::to_string).collect())
    }

    #[test]
    #[serial]
    fn add_server_writes_an_http_server_with_its_headers() {
        let dir = config_dir_with_server("add-http", "github");
        let spec = repl_spec(
            &[
                "notion",
                "--url",
                "https://mcp.notion.test/mcp",
                "--header",
                "X-Team: docs",
            ],
            &[],
        );
        let vault = Vault::init_bare().unwrap();

        let outcome = add_server(&spec, &vault, &ScriptedPrompter::refusing()).unwrap();

        assert_eq!(outcome, AddOutcome::Added(dir.path.join("mcp.json")));
        let cfg = load_config_raw(&dir.path.join("mcp.json")).unwrap();
        let server = &cfg.mcp_servers["notion"];
        assert_eq!(server.transport_type, McpTransportType::Http);
        assert_eq!(server.url.as_deref(), Some("https://mcp.notion.test/mcp"));
        assert_eq!(
            server.headers.as_ref().unwrap()["X-Team"],
            "docs".to_string()
        );
        assert!(cfg.mcp_servers.contains_key("github"));
    }

    #[test]
    #[serial]
    fn add_server_asks_before_overwriting_and_a_no_writes_nothing() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install(&[]);
        let dir = config_dir_with_server("add-clash", "github");
        let before = mcp_json(&dir);
        let spec = repl_spec(&["github", "--url", "https://example.test/other"], &[]);
        let vault = Vault::init_bare().unwrap();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);

        let outcome = add_server(&spec, &vault, &prompter).unwrap();

        assert_eq!(outcome, AddOutcome::Declined);
        assert_eq!(
            prompter.requests()[0].question,
            format!(
                "MCP server 'github' already exists in {}. Overwrite?",
                dir.path.join("mcp.json").display()
            )
        );
        assert_eq!(mcp_json(&dir), before);
    }

    #[test]
    #[serial]
    fn add_server_with_force_overwrites_without_asking() {
        let dir = config_dir_with_server("add-force", "github");
        let spec = repl_spec(
            &["github", "--url", "https://example.test/other", "--force"],
            &[],
        );
        let vault = Vault::init_bare().unwrap();

        add_server(&spec, &vault, &ScriptedPrompter::refusing()).unwrap();

        let cfg = load_config_raw(&dir.path.join("mcp.json")).unwrap();
        assert_eq!(
            cfg.mcp_servers["github"].url.as_deref(),
            Some("https://example.test/other")
        );
    }

    #[test]
    #[serial]
    fn without_a_terminal_a_repl_overwrite_is_refused_naming_force() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install_non_interactive();
        let dir = config_dir_with_server("add-refused", "github");
        let spec = repl_spec(&["github", "--url", "https://example.test/other"], &[]);
        let vault = Vault::init_bare().unwrap();

        let err = add_server(&spec, &vault, &ScriptedPrompter::refusing()).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to overwrite MCP server 'github' non-interactively. \
             Re-run in a terminal or pass --force."
        );
        assert!(mcp_json(&dir).contains("https://example.test/mcp"));
    }

    #[test]
    fn a_stdio_add_without_a_command_names_the_callers_syntax() {
        let cli =
            Cli::try_parse_from(["coyote", "--mcp-add", "s", "--transport", "stdio"]).unwrap();
        let err = build_server(&McpAddSpec::from_cli(&cli, "s")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "stdio MCP server requires a command. Pass it after `--`, e.g. \
             `coyote mcp add NAME -- npx <your-mcp-server>` or \
             `--mcp-add NAME -- npx <your-mcp-server>`"
        );

        let err = build_server(&repl_spec(&["s", "--transport", "stdio"], &[])).unwrap_err();
        assert_eq!(
            err.to_string(),
            "stdio MCP server requires a command. Pass it after `--`, e.g. \
             `.mcp add NAME -- npx <your-mcp-server>`"
        );
    }

    fn assert_flags(cases: &[(&str, bool)]) {
        for (index, (rest, expected)) in cases.iter().enumerate() {
            for prefix in [".mcp", "/mcp"] {
                let line = format!("{prefix} {rest}");
                for (form, text) in [
                    ("bare", line.clone()),
                    ("single-line fenced", format!("::: {line} :::")),
                    ("multi-line fenced", format!(":::\n{line}\n:::")),
                ] {
                    assert_eq!(
                        line_holds_literal_secret(&text),
                        *expected,
                        "case {index} with the '{prefix}' prefix, {form}"
                    );
                }
            }
        }
    }

    #[test]
    fn line_holds_literal_secret_flags_literal_values_and_keeps_references() {
        assert_flags(&[
            (
                "add x --header 'Authorization: Bearer sk-1' --url https://h",
                true,
            ),
            (
                "add x --header 'Authorization: Bearer {{TOKEN}}' --url https://h",
                false,
            ),
            ("add x --header 'X-Key: {{KEY}}' --url https://h", false),
            (
                "add x --header 'X-Key: two words {{KEY}}' --url https://h",
                true,
            ),
            ("add x --client-secret s", true),
            ("add x\n--client-secret s", true),
            ("add x --client-secret {{S}}", false),
            ("add x --client-secret '{{S}}x'", true),
            ("add x --env K=v", true),
            ("add x --env K={{V}}", false),
            ("add x --client-secret s --help", true),
            ("add x --client-secret=s --help", true),
            ("add x --env K=v -h", true),
            ("add x --header 'X-Key: k' --help", true),
            ("add notes -- python3 x.py", false),
            ("add notes -- python3 -c 'it''s", false),
            ("add notes --url https://h", false),
        ]);
    }

    #[test]
    fn line_holds_literal_secret_fails_closed_on_unparsable_lines() {
        assert_flags(&[
            ("add x --bogus 1", true),
            ("add x --header 'Authorization: Bearer {{TOKEN}}", true),
            ("add --force", true),
            ("add x --env K", true),
            ("add x --header NoColon", true),
        ]);
    }

    #[test]
    fn line_holds_literal_secret_ignores_other_lines() {
        assert_flags(&[("add", false), ("add --help", false), ("add -h", false)]);
        for line in [
            "hello",
            ".mcp auth x",
            ".model foo",
            ".mcpadd x --client-secret s",
            "",
        ] {
            assert!(!line_holds_literal_secret(line));
        }
    }
}
