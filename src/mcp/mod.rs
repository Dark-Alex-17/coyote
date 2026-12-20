mod auth_client;
#[cfg(test)]
mod handshake_tests;
pub(crate) mod manage;
pub(crate) mod oauth;
pub(crate) mod render;
mod sse_transport;

use crate::config::AppConfig;
use crate::config::paths;
use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::utils::{AbortSignal, UserInterrupt, abortable_run_with_spinner, dimmed_text};
use crate::vault::{MissingSecretSentinels, Vault, interpolate_secrets_marking_missing};
use anyhow::Error;
use anyhow::{Context, Result, anyhow, bail};
use auth_client::McpOAuthClient;
use futures_util::{StreamExt, TryStreamExt, stream};
use http::{HeaderName, HeaderValue};
use indexmap::IndexMap;
use indoc::formatdoc;
use rmcp::model::{ClientConfig, ErrorCode, PromptArgument, ProtocolVersion, ServerCapabilities};
use rmcp::service::{ClientInitializeError, RunningService};
use rmcp::transport::IntoTransport;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::TokioChildProcess;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{RoleClient, ServiceExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sse_transport::LegacySseTransport;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::fmt;
use std::fmt::Display;
use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

pub const MCP_INVOKE_META_FUNCTION_NAME_PREFIX: &str = "mcp_invoke";
pub const MCP_SEARCH_META_FUNCTION_NAME_PREFIX: &str = "mcp_search";
pub const MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX: &str = "mcp_describe";
pub const MCP_READ_META_FUNCTION_NAME_PREFIX: &str = "mcp_read";
pub const MCP_PROMPT_META_FUNCTION_NAME_PREFIX: &str = "mcp_prompt";

pub const MCP_META_FUNCTION_PREFIXES: [&str; 5] = [
    MCP_INVOKE_META_FUNCTION_NAME_PREFIX,
    MCP_SEARCH_META_FUNCTION_NAME_PREFIX,
    MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX,
    MCP_READ_META_FUNCTION_NAME_PREFIX,
    MCP_PROMPT_META_FUNCTION_NAME_PREFIX,
];

pub fn is_mcp_meta_function(name: &str) -> bool {
    MCP_META_FUNCTION_PREFIXES
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

pub fn mcp_meta_function_names(server: &str) -> Vec<String> {
    MCP_META_FUNCTION_PREFIXES
        .iter()
        .map(|prefix| format!("{prefix}_{server}"))
        .collect()
}

pub type ConnectedServer = RunningService<RoleClient, ClientConfig>;

const DEFAULT_MCP_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(300);

const FALLBACK_PROTOCOL_VERSION: ProtocolVersion = ProtocolVersion::V_2025_11_25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerFeatures {
    pub name: String,
    pub tools: bool,
    pub resources: bool,
    pub prompts: bool,
}

impl McpServerFeatures {
    pub fn from_capabilities(
        name: impl Into<String>,
        capabilities: Option<&ServerCapabilities>,
    ) -> Self {
        Self {
            name: name.into(),
            tools: capabilities.is_none_or(|c| c.tools.is_some()),
            resources: capabilities.is_some_and(|c| c.resources.is_some()),
            prompts: capabilities.is_some_and(|c| c.prompts.is_some()),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogItemKind {
    #[default]
    Tool,
    Resource,
    ResourceTemplate,
    Prompt,
}

impl CatalogItemKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tool => "tool",
            Self::Resource => "resource",
            Self::ResourceTemplate => "resource_template",
            Self::Prompt => "prompt",
        }
    }
}

impl Display for CatalogItemKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct CatalogItem {
    pub kind: CatalogItemKind,
    pub name: String,
    pub server: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub arguments: Option<Vec<PromptArgument>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audience: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub(crate) struct McpServersConfig {
    #[serde(rename = "mcpServers")]
    pub mcp_servers: IndexMap<String, McpServer>,
    /// Servers left out of `mcp_servers` because their entries reference
    /// secrets the vault does not have, with those secret names.
    #[serde(skip, default)]
    pub blocked: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) struct McpOAuthConfig {
    #[serde(rename = "clientId", skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(rename = "clientSecret", skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(rename = "callbackPort", skip_serializing_if = "Option::is_none")]
    pub callback_port: Option<u16>,
    #[serde(rename = "redirectHost", skip_serializing_if = "Option::is_none")]
    pub redirect_host: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(crate) struct McpServer {
    #[serde(rename = "type")]
    pub transport_type: McpTransportType,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub env: Option<IndexMap<String, JsonField>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub headers: Option<IndexMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<McpOAuthConfig>,
    #[serde(rename = "allowedTools", skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(rename = "initializeTimeout", skip_serializing_if = "Option::is_none")]
    pub initialize_timeout: Option<u64>,
}

impl McpServer {
    pub fn is_remote(&self) -> bool {
        matches!(
            self.transport_type,
            McpTransportType::Http | McpTransportType::Sse
        )
    }

    pub fn initialize_bound(&self) -> Option<Duration> {
        match self.initialize_timeout {
            Some(0) => None,
            Some(secs) => Some(Duration::from_secs(secs)),
            None => Some(DEFAULT_MCP_INITIALIZE_TIMEOUT),
        }
    }

    pub fn validate(&self, name: &str) -> Result<()> {
        if let Some(tools) = &self.allowed_tools
            && tools.is_empty()
        {
            let message = format!(
                "MCP server '{name}' has an empty \"allowedTools\" list, so none of its tools will be callable"
            );
            warn!("{message}");
            eprintln!("{}", dimmed_text(&message));
        }
        if self.is_remote() {
            let type_label = match self.transport_type {
                McpTransportType::Http => "http",
                McpTransportType::Sse => "sse",
                _ => unreachable!(),
            };
            if self.url.is_none() {
                return Err(anyhow!(
                    "MCP server '{name}' has type \"{type_label}\" but is missing a \"url\" field"
                ));
            }
            if self.command.is_some() || self.args.is_some() || self.cwd.is_some() {
                return Err(anyhow!(
                    "MCP server '{name}' has type \"{type_label}\" but also specifies stdio fields \
                     (command/args/cwd). Remove the stdio fields or change the type to \"stdio\"."
                ));
            }
        } else {
            if self.command.is_none() {
                return Err(anyhow!(
                    "MCP server '{name}' is missing a \"command\" field (required for stdio transport)"
                ));
            }
            if self.url.is_some() || self.headers.is_some() || self.oauth.is_some() {
                return Err(anyhow!(
                    "MCP server '{name}' has type \"stdio\" but also specifies remote fields \
                     (url/headers/oauth). Remove the remote fields or change the type to \"http\" or \"sse\"."
                ));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "lowercase")]
pub(crate) enum McpTransportType {
    Stdio,
    Http,
    Sse,
}

#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(untagged)]
pub(crate) enum JsonField {
    Str(String),
    Bool(bool),
    Int(i64),
}

#[derive(Debug, Clone, Default)]
pub struct McpRegistry {
    log_path: Option<PathBuf>,
    config: Option<McpServersConfig>,
    servers: HashMap<String, Arc<ConnectedServer>>,
}

impl McpRegistry {
    pub async fn init(
        log_path: Option<PathBuf>,
        start_mcp_servers: bool,
        enabled_mcp_servers: Option<Vec<String>>,
        abort_signal: AbortSignal,
        app_config: &AppConfig,
        vault: &Vault,
    ) -> Result<Self> {
        let mut registry = Self {
            log_path,
            ..Default::default()
        };
        if !paths::mcp_config_file().try_exists().with_context(|| {
            format!(
                "Failed to check MCP config file at {}",
                paths::mcp_config_file().display()
            )
        })? {
            debug!(
                "MCP config file does not exist at {}, skipping MCP initialization",
                paths::mcp_config_file().display()
            );
            return Ok(registry);
        }
        let config_file = paths::mcp_config_file();
        let err = || {
            format!(
                "Failed to load MCP config file at {}",
                config_file.display()
            )
        };
        let content = tokio::fs::read_to_string(&config_file)
            .await
            .with_context(err)?;

        if content.trim().is_empty() {
            debug!("MCP config file is empty, skipping MCP initialization");
            return Ok(registry);
        }

        let mcp_servers_config = load_mcp_servers_from(&content, vault, Some(&config_file))?;

        for (name, spec) in &mcp_servers_config.mcp_servers {
            spec.validate(name)?;
        }

        let mut merged = mcp_servers_config;
        if !app_config.no_workspace_mcp
            && let Some(ws_path) = paths::workspace_mcp_config_file()
        {
            match tokio::fs::read_to_string(&ws_path).await {
                Ok(ws_content) if !ws_content.trim().is_empty() => {
                    match load_mcp_servers(&ws_content, vault) {
                        Ok(ws_config) => {
                            let mut loaded = Vec::new();
                            for (name, spec) in ws_config.mcp_servers {
                                match spec.validate(&name) {
                                    Ok(_) => {
                                        loaded.push(name.clone());
                                        merged.blocked.remove(&name);
                                        merged.mcp_servers.insert(name, spec);
                                    }
                                    Err(e) => warn!(
                                        "Invalid workspace MCP server '{name}': {e}. Skipping."
                                    ),
                                }
                            }
                            for (name, missing) in ws_config.blocked {
                                merged.mcp_servers.shift_remove(&name);
                                merged.blocked.insert(name, missing);
                            }
                            if !loaded.is_empty() {
                                eprintln!("Loading workspace MCP servers: {}", loaded.join(", "));
                            }
                        }
                        Err(e) => {
                            warn!("Failed to process workspace MCP config: {e:#}. Skipping.")
                        }
                    }
                }
                _ => {}
            }
        }
        for (server, secrets) in &merged.blocked {
            warn!("{}", McpMissingSecrets::new(server, secrets));
        }
        registry.config = Some(merged);

        if start_mcp_servers && app_config.mcp_server_support {
            abortable_run_with_spinner(
                registry.start_select_mcp_servers(enabled_mcp_servers),
                "Loading MCP servers",
                abort_signal,
                UserInterrupt::Owned,
            )
            .await?;
        }

        Ok(registry)
    }

    async fn start_select_mcp_servers(
        &mut self,
        enabled_mcp_servers: Option<Vec<String>>,
    ) -> Result<()> {
        if self.config.is_none() {
            debug!(
                "MCP config is not present; assuming MCP servers are disabled globally. Skipping MCP initialization"
            );
            return Ok(());
        }

        let desired_ids = self.resolve_server_ids(enabled_mcp_servers);
        let ids_to_start: Vec<String> = desired_ids
            .into_iter()
            .filter(|id| !self.servers.contains_key(id))
            .collect();

        if ids_to_start.is_empty() {
            return Ok(());
        }

        debug!("Starting selected MCP servers: {:?}", ids_to_start);

        let results: Vec<Option<(String, Arc<ConnectedServer>)>> = stream::iter(
            ids_to_start
                .into_iter()
                .map(|id| async { self.start_server(id).await }),
        )
        .buffer_unordered(num_cpus::get())
        .try_collect()
        .await?;

        for (id, server) in results.into_iter().flatten() {
            self.servers.insert(id, server);
        }

        Ok(())
    }

    async fn start_server(&self, id: String) -> Result<Option<(String, Arc<ConnectedServer>)>> {
        let spec = self
            .config
            .as_ref()
            .and_then(|c| c.mcp_servers.get(&id))
            .with_context(|| format!("MCP server not found in config: {id}"))?;

        let (auth, auth_reason) = resolve_http_auth(&id, spec).await;

        let service = match spawn_mcp_server(spec, self.log_path.as_deref(), auth).await {
            Ok(s) => s,
            Err(e) if is_auth_required_error(&e) => {
                warn!("{}", McpAuthRequired::new(&id, auth_reason));
                return Ok(None);
            }
            Err(e) => return Err(e),
        };

        info!("Started MCP server: {id}");

        Ok(Some((id, service)))
    }

    fn resolve_server_ids(&self, enabled_mcp_servers: Option<Vec<String>>) -> Vec<String> {
        if let Some(config) = &self.config
            && let Some(servers) = enabled_mcp_servers
        {
            if servers.iter().any(|s| s.trim() == "all") {
                config.mcp_servers.keys().cloned().collect()
            } else {
                let enabled_servers: HashSet<String> =
                    servers.into_iter().map(|s| s.trim().to_string()).collect();
                config
                    .mcp_servers
                    .keys()
                    .filter(|id| enabled_servers.contains(*id))
                    .cloned()
                    .collect()
            }
        } else {
            vec![]
        }
    }

    pub fn running_servers(&self) -> &HashMap<String, Arc<ConnectedServer>> {
        &self.servers
    }

    pub fn server_features(&self) -> Vec<McpServerFeatures> {
        let mut features: Vec<McpServerFeatures> = self
            .servers
            .iter()
            .map(|(name, handle)| {
                let info = handle.peer_info();
                McpServerFeatures::from_capabilities(
                    name.as_str(),
                    info.as_ref().map(|info| &info.capabilities),
                )
            })
            .collect();

        features.sort_by(|a, b| a.name.cmp(&b.name));
        features
    }

    pub fn is_empty(&self) -> bool {
        self.servers.is_empty()
    }

    pub fn mcp_config(&self) -> Option<&McpServersConfig> {
        self.config.as_ref()
    }

    pub fn log_path(&self) -> Option<&PathBuf> {
        self.log_path.as_ref()
    }
}

/// Parses MCP config text, blocking each server whose entry references a
/// secret the vault does not have instead of failing the whole file. The
/// caller still validates the loaded servers.
pub(crate) fn load_mcp_servers(content: &str, vault: &Vault) -> Result<McpServersConfig> {
    load_mcp_servers_from(content, vault, None)
}

/// `load_mcp_servers`, adding the path of `source` as context to JSON parse
/// and typed-deserialize errors only; missing-secret and vault errors are
/// returned as they are.
fn load_mcp_servers_from(
    content: &str,
    vault: &Vault,
    source: Option<&Path>,
) -> Result<McpServersConfig> {
    let with_source = |e: serde_json::Error| -> Error {
        match source {
            Some(path) => anyhow!(e).context(format!(
                "Failed to load MCP config file at {}",
                path.display()
            )),
            None => e.into(),
        }
    };
    let mut sentinels = MissingSecretSentinels::default();
    let (parsed, missing) =
        interpolate_secrets_marking_missing(content, vault, |name, line, start| {
            sentinels.mark(name, line, start)
        })?;
    let missing_secrets_error = || {
        anyhow!(formatdoc!(
            "
            MCP config file references secrets that are missing from the vault: {:?}
            Please add these secrets to the vault and try again.",
            missing
        ))
    };

    if sentinels.is_empty() {
        return serde_json::from_str(&parsed).map_err(with_source);
    }

    let mut root: Value = match serde_json::from_str(&parsed) {
        Ok(root) => root,
        Err(_) => return Err(missing_secrets_error()),
    };

    let mut blocked = BTreeMap::new();
    if let Some(Value::Object(servers)) = root.get_mut("mcpServers") {
        // A sentinel in a server's name stays in the document and fails
        // the check below, since the entry cannot be attributed safely.
        servers.retain(|name, server| {
            if sentinels.names_in(name).next().is_some() {
                return true;
            }
            let mut names = Vec::new();
            collect_missing_secret_names(server, &sentinels, &mut names);
            if names.is_empty() {
                return true;
            }
            blocked.insert(name.clone(), names);
            false
        });
    }
    let mut stray = Vec::new();
    collect_missing_secret_names(&root, &sentinels, &mut stray);
    if !stray.is_empty() {
        return Err(missing_secrets_error());
    }

    let mut config: McpServersConfig = serde_json::from_value(root).map_err(with_source)?;
    config.blocked = blocked;
    Ok(config)
}

fn collect_missing_secret_names(
    value: &Value,
    sentinels: &MissingSecretSentinels,
    names: &mut Vec<String>,
) {
    match value {
        Value::String(text) => push_missing_secret_names(text, sentinels, names),
        Value::Array(items) => {
            for item in items {
                collect_missing_secret_names(item, sentinels, names);
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                push_missing_secret_names(key, sentinels, names);
                collect_missing_secret_names(item, sentinels, names);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn push_missing_secret_names(
    text: &str,
    sentinels: &MissingSecretSentinels,
    names: &mut Vec<String>,
) {
    for name in sentinels.names_in(text) {
        if !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
    }
}

/// How a remote MCP server authenticates outgoing requests.
pub(crate) enum HttpAuth {
    /// Only the static headers from the server spec; no OAuth token.
    StaticOnly,
    /// OAuth-managed: HTTP transports inject a fresh bearer token per request
    /// via [`McpOAuthClient`] (ignoring the carried token); SSE transports
    /// send the carried token as a static header.
    Managed { server: String, token: String },
}

impl fmt::Debug for HttpAuth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaticOnly => f.write_str("StaticOnly"),
            Self::Managed { server, token: _ } => f
                .debug_struct("Managed")
                .field("server", server)
                .field("token", &"<redacted>")
                .finish(),
        }
    }
}

impl HttpAuth {
    pub(crate) fn from_token_status(status: &oauth::McpTokenStatus, server: &str) -> Self {
        match status {
            oauth::McpTokenStatus::Token(token) => Self::Managed {
                server: server.to_string(),
                token: token.clone(),
            },
            oauth::McpTokenStatus::NotAuthenticated | oauth::McpTokenStatus::RefreshFailed => {
                Self::StaticOnly
            }
        }
    }
}

pub(crate) async fn resolve_http_auth(name: &str, spec: &McpServer) -> (HttpAuth, McpAuthReason) {
    let token_status = if spec.is_remote() {
        oauth::load_or_refresh_mcp_token(name).await
    } else {
        oauth::McpTokenStatus::NotAuthenticated
    };
    (
        HttpAuth::from_token_status(&token_status, name),
        McpAuthReason::from_token_status(&token_status),
    )
}

pub(crate) async fn spawn_mcp_server(
    spec: &McpServer,
    log_path: Option<&Path>,
    auth: HttpAuth,
) -> Result<Arc<ConnectedServer>> {
    let bound = spec.initialize_bound();
    match spec.transport_type {
        McpTransportType::Http => {
            let url = spec.url.as_deref().expect("validated: http spec has url");
            match auth {
                HttpAuth::Managed { server, token: _ } => {
                    spawn_oauth_http_mcp_server(url, &server, spec.headers.as_ref(), bound).await
                }
                HttpAuth::StaticOnly => {
                    spawn_http_mcp_server(url, spec.headers.as_ref(), bound).await
                }
            }
        }
        McpTransportType::Sse => {
            let url = spec.url.as_deref().expect("validated: sse spec has url");
            let bearer_token = match auth {
                HttpAuth::Managed { server: _, token } => Some(token),
                HttpAuth::StaticOnly => None,
            };
            let headers = merge_bearer_token(spec.headers.as_ref(), bearer_token);
            spawn_sse_mcp_server(url, headers.as_ref(), bound).await
        }
        McpTransportType::Stdio => {
            let command = spec
                .command
                .as_deref()
                .expect("validated: stdio spec has command");
            spawn_stdio_mcp_server(command, spec, log_path, bound).await
        }
    }
}

fn merge_bearer_token(
    headers: Option<&IndexMap<String, String>>,
    bearer_token: Option<String>,
) -> Option<IndexMap<String, String>> {
    match (headers, bearer_token) {
        (None, None) => None,
        (Some(h), None) => Some(h.clone()),
        (None, Some(token)) => {
            let mut m = IndexMap::new();
            m.insert("Authorization".to_string(), format!("Bearer {token}"));
            Some(m)
        }
        (Some(h), Some(token)) => {
            let mut m = h.clone();
            m.retain(|k, _| !k.eq_ignore_ascii_case("authorization"));
            m.insert("Authorization".to_string(), format!("Bearer {token}"));
            Some(m)
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum McpAuthReason {
    NotAuthenticated,
    RefreshFailed,
    TokenRejected,
}

impl McpAuthReason {
    pub(crate) fn from_token_status(status: &oauth::McpTokenStatus) -> Self {
        match status {
            oauth::McpTokenStatus::Token(_) => Self::TokenRejected,
            oauth::McpTokenStatus::NotAuthenticated => Self::NotAuthenticated,
            oauth::McpTokenStatus::RefreshFailed => Self::RefreshFailed,
        }
    }
}

#[derive(Debug)]
pub(crate) struct McpAuthRequired {
    pub server: String,
    pub reason: McpAuthReason,
    /// Inside a sandbox the token comes from the host, so every hint points
    /// at signing in there instead of `.mcp auth`.
    pub sandbox: bool,
}

impl McpAuthRequired {
    pub(crate) fn new(server: &str, reason: McpAuthReason) -> Self {
        Self {
            server: server.to_string(),
            reason,
            sandbox: env::var_os(SANDBOX_ENV_FLAG).is_some(),
        }
    }
}

impl Display for McpAuthRequired {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let server = &self.server;
        if self.sandbox {
            return match self.reason {
                McpAuthReason::NotAuthenticated => {
                    f.write_str(&oauth::sandbox_not_signed_in_hint(server))
                }
                McpAuthReason::RefreshFailed => write!(
                    f,
                    "MCP server '{server}' was not started: the OAuth token could not be \
                     refreshed. {}",
                    oauth::host_sign_in_hint(server)
                ),
                McpAuthReason::TokenRejected => write!(
                    f,
                    "MCP server '{server}' was not started: the server rejected the OAuth \
                     token. {}",
                    oauth::host_sign_in_hint(server)
                ),
            };
        }
        match self.reason {
            McpAuthReason::NotAuthenticated => write!(
                f,
                "MCP server '{server}' requires OAuth authentication and was not started \
                 (no stored credentials). Run `.mcp auth {server}` (or `coyote --auth-mcp \
                 {server}`) to authenticate and attach it."
            ),
            McpAuthReason::RefreshFailed => write!(
                f,
                "MCP server '{server}' was not started: stored OAuth token has expired and \
                 automatic refresh failed. Run `.mcp auth {server}` (or `coyote --auth-mcp \
                 {server}`) to re-authenticate and attach it."
            ),
            McpAuthReason::TokenRejected => write!(
                f,
                "MCP server '{server}' was not started: the server rejected the stored OAuth \
                 token. Run `.mcp auth {server}` (or `coyote --auth-mcp {server}`) to \
                 re-authenticate and attach it."
            ),
        }
    }
}

pub(crate) fn is_auth_required_error(e: &Error) -> bool {
    e.downcast_ref::<McpAuthRequired>().is_some()
        || e.chain()
            .any(|cause| cause.to_string().contains("Auth required"))
}

#[derive(Debug)]
pub(crate) struct McpMissingSecrets {
    pub server: String,
    pub secrets: Vec<String>,
    /// Inside a sandbox the vault cannot be changed; secrets are added on
    /// the host and reach the sandbox when it is re-created.
    pub sandbox: bool,
}

impl McpMissingSecrets {
    pub(crate) fn new(server: &str, secrets: &[String]) -> Self {
        Self {
            server: server.to_string(),
            secrets: secrets.to_vec(),
            sandbox: env::var_os(SANDBOX_ENV_FLAG).is_some(),
        }
    }

    /// The short form used beside a server name: "missing secret: A" or
    /// "missing secrets: A and B".
    pub(crate) fn missing_tag(&self) -> String {
        let noun = if self.secrets.len() == 1 {
            "secret"
        } else {
            "secrets"
        };
        format!("missing {noun}: {}", english_list(&self.secrets))
    }
}

/// `items` as an English list: "A", "A and B", "A, B and C".
fn english_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

impl Display for McpMissingSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let server = &self.server;
        let (secret_noun, pronoun) = if self.secrets.len() == 1 {
            ("secret", "it")
        } else {
            ("secrets", "them")
        };
        let quoted: Vec<String> = self
            .secrets
            .iter()
            .map(|name| format!("'{name}'"))
            .collect();
        let names = english_list(&quoted);
        let commands = |prefix: &str| {
            let commands: Vec<String> = self
                .secrets
                .iter()
                .map(|name| format!("`{prefix} {name}`"))
                .collect();
            english_list(&commands)
        };
        if self.sandbox {
            write!(
                f,
                "MCP server '{server}' was not started: the sandbox has no {secret_noun} named \
                 {names}. Add {pronoun} on the host with {} and re-create the sandbox.",
                commands("coyote --add-secret")
            )
        } else {
            write!(
                f,
                "MCP server '{server}' was not started: the vault has no {secret_noun} named \
                 {names}. Add {pronoun} to the vault with {} (or {}); the server starts the \
                 next time coyote does.",
                commands(".vault add"),
                commands("coyote --add-secret")
            )
        }
    }
}

async fn serve_bounded<T, E, A>(
    transport: T,
    bound: Option<Duration>,
    describe: impl FnOnce() -> String,
) -> Result<ConnectedServer>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    serve_bounded_offering(transport, ProtocolVersion::LATEST, bound, describe).await
}

async fn serve_bounded_offering<T, E, A>(
    transport: T,
    version: ProtocolVersion,
    bound: Option<Duration>,
    describe: impl FnOnce() -> String,
) -> Result<ConnectedServer>
where
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let client = ClientConfig::default().with_protocol_version(version);
    let handshake = Box::pin(client.serve(transport));
    let served = match bound {
        None => handshake.await,
        Some(timeout) => match tokio::time::timeout(timeout, handshake).await {
            Ok(served) => served,
            Err(_) => bail!(
                "{} did not finish initializing within {}s",
                describe(),
                timeout.as_secs_f64()
            ),
        },
    };
    served.with_context(|| format!("Failed to initialize {}", describe()))
}

/// Handshakes over a transport from `connect`, retrying once over a fresh
/// one with [`FALLBACK_PROTOCOL_VERSION`] when the server answers the
/// latest version with an invalid-request error. The spec has the server
/// reply with a version it supports instead, but some reject the request
/// outright. `bound` applies to each attempt. Only a structured JSON-RPC
/// -32600 triggers the retry; any other rejection, such as a bare
/// non-JSON HTTP 422, is deliberately not retried.
async fn serve_with_version_fallback<T, E, A, Fut>(
    mut connect: impl FnMut() -> Fut,
    bound: Option<Duration>,
    describe: impl Fn() -> String,
) -> Result<ConnectedServer>
where
    Fut: Future<Output = Result<T>>,
    T: IntoTransport<RoleClient, E, A>,
    E: std::error::Error + Send + Sync + 'static,
{
    let latest = ProtocolVersion::LATEST;
    match serve_bounded_offering(connect().await?, latest.clone(), bound, &describe).await {
        Err(err) if rejects_offered_version(&err) => {
            warn!(
                "{} rejected MCP protocol version {latest}. Retrying with {FALLBACK_PROTOCOL_VERSION}.",
                describe()
            );
            serve_bounded_offering(
                connect().await?,
                FALLBACK_PROTOCOL_VERSION,
                bound,
                &describe,
            )
            .await
        }
        served => served,
    }
}

fn rejects_offered_version(err: &Error) -> bool {
    matches!(
        err.downcast_ref::<ClientInitializeError>(),
        Some(ClientInitializeError::JsonRpcError(data)) if data.code == ErrorCode::INVALID_REQUEST
    )
}

async fn spawn_http_mcp_server(
    url: &str,
    headers: Option<&IndexMap<String, String>>,
    bound: Option<Duration>,
) -> Result<Arc<ConnectedServer>> {
    let config = if let Some(hdrs) = headers
        && !hdrs.is_empty()
    {
        let mut custom = HashMap::new();
        for (k, v) in hdrs {
            let name = k
                .parse::<HeaderName>()
                .with_context(|| format!("Invalid header name: {k}"))?;
            let value = v
                .parse::<HeaderValue>()
                .with_context(|| format!("Invalid header value for {k}"))?;
            custom.insert(name, value);
        }
        StreamableHttpClientTransportConfig::with_uri(url).custom_headers(custom)
    } else {
        StreamableHttpClientTransportConfig::with_uri(url)
    };
    let connect = || {
        std::future::ready(Ok(StreamableHttpClientTransport::from_config(
            config.clone(),
        )))
    };
    let service = Arc::new(
        serve_with_version_fallback(connect, bound, || format!("HTTP MCP server: {url}")).await?,
    );
    Ok(service)
}

/// Builds the custom-header map for an OAuth-managed HTTP transport, dropping
/// any static `Authorization` entry case-insensitively: [`McpOAuthClient`]
/// owns that header, and a stale configured value must not collide with the
/// per-request token.
fn oauth_custom_headers(
    headers: Option<&IndexMap<String, String>>,
) -> Result<HashMap<HeaderName, HeaderValue>> {
    let mut custom = HashMap::new();
    let Some(hdrs) = headers else {
        return Ok(custom);
    };

    for (k, v) in hdrs {
        if k.eq_ignore_ascii_case("authorization") {
            continue;
        }
        let name = k
            .parse::<HeaderName>()
            .with_context(|| format!("Invalid header name: {k}"))?;
        let value = v
            .parse::<HeaderValue>()
            .with_context(|| format!("Invalid header value for {k}"))?;
        custom.insert(name, value);
    }

    Ok(custom)
}

async fn spawn_oauth_http_mcp_server(
    url: &str,
    server: &str,
    headers: Option<&IndexMap<String, String>>,
    bound: Option<Duration>,
) -> Result<Arc<ConnectedServer>> {
    // Mirror rmcp's default_http_client, which `with_client` bypasses:
    // idle pooling off avoids a documented TCP delayed-ACK stall, and
    // redirects off keeps custom headers from being replayed to a redirect
    // target.
    let inner = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("Failed to build HTTP client for OAuth-managed MCP transport")?;
    // `auth_header` stays None so the wrapper injects a fresh token per
    // request; `reinit_on_expired_session` defaults to true in rmcp 3.1.2
    // but is pinned explicitly because transparent session re-init is
    // load-bearing for long-lived sessions.
    let config = StreamableHttpClientTransportConfig::with_uri(url)
        .custom_headers(oauth_custom_headers(headers)?)
        .reinit_on_expired_session(true);
    let connect = || {
        std::future::ready(Ok(StreamableHttpClientTransport::with_client(
            McpOAuthClient::new(inner.clone(), server),
            config.clone(),
        )))
    };
    let service = Arc::new(
        serve_with_version_fallback(connect, bound, || format!("HTTP MCP server: {url}")).await?,
    );

    Ok(service)
}

async fn spawn_sse_mcp_server(
    url: &str,
    headers: Option<&IndexMap<String, String>>,
    bound: Option<Duration>,
) -> Result<Arc<ConnectedServer>> {
    let connect = move || async move {
        let sse = LegacySseTransport::connect(url, headers)
            .await
            .with_context(|| format!("Failed to connect to SSE MCP server: {url}"))?;
        Ok(sse.into_parts())
    };
    let service = Arc::new(
        serve_with_version_fallback(connect, bound, || format!("SSE MCP server: {url}")).await?,
    );
    Ok(service)
}

async fn spawn_stdio_mcp_server(
    command: &str,
    spec: &McpServer,
    log_path: Option<&Path>,
    bound: Option<Duration>,
) -> Result<Arc<ConnectedServer>> {
    let mut cmd = Command::new(command);
    if let Some(args) = &spec.args {
        cmd.args(args);
    }
    if let Some(env) = &spec.env {
        let env: HashMap<String, String> = env
            .iter()
            .map(|(k, v)| match v {
                JsonField::Str(s) => (k.clone(), s.clone()),
                JsonField::Bool(b) => (k.clone(), b.to_string()),
                JsonField::Int(i) => (k.clone(), i.to_string()),
            })
            .collect();
        cmd.envs(env);
    }
    if let Some(cwd) = &spec.cwd {
        cmd.current_dir(cwd);
    }

    let transport = if let Some(log_path) = log_path {
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());

        let log_file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .with_context(|| format!("Failed to open MCP log file at '{}'", log_path.display()))?;
        let (transport, _) = TokioChildProcess::builder(cmd)
            .stderr(log_file)
            .spawn()
            .with_context(|| format!("Failed to spawn MCP server: {command}"))?;
        transport
    } else {
        TokioChildProcess::new(cmd)?
    };

    let service =
        Arc::new(serve_bounded(transport, bound, || format!("MCP server: {command}")).await?);
    Ok(service)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stdio_server(command: &str) -> McpServer {
        McpServer {
            transport_type: McpTransportType::Stdio,
            command: Some(command.to_string()),
            args: None,
            env: None,
            cwd: None,
            url: None,
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        }
    }

    fn http_server(url: &str) -> McpServer {
        McpServer {
            transport_type: McpTransportType::Http,
            command: None,
            args: None,
            env: None,
            cwd: None,
            url: Some(url.to_string()),
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        }
    }

    fn sse_server(url: &str) -> McpServer {
        McpServer {
            transport_type: McpTransportType::Sse,
            command: None,
            args: None,
            env: None,
            cwd: None,
            url: Some(url.to_string()),
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        }
    }

    fn make_registry_with_config(server_names: &[&str]) -> McpRegistry {
        let mut mcp_servers = IndexMap::new();
        for name in server_names {
            mcp_servers.insert(name.to_string(), stdio_server("echo"));
        }
        McpRegistry {
            config: Some(McpServersConfig {
                mcp_servers,
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn validate_stdio_with_command_succeeds() {
        let spec = stdio_server("npx");

        assert!(spec.validate("test").is_ok());
    }

    #[test]
    fn validate_stdio_missing_command_fails() {
        let spec = McpServer {
            transport_type: McpTransportType::Stdio,
            command: None,
            args: None,
            env: None,
            cwd: None,
            url: None,
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };

        let err = spec.validate("test").unwrap_err();

        assert!(err.to_string().contains("missing a \"command\" field"));
    }

    #[test]
    fn validate_stdio_with_url_fails() {
        let spec = McpServer {
            transport_type: McpTransportType::Stdio,
            command: Some("cmd".into()),
            args: None,
            env: None,
            cwd: None,
            url: Some("http://localhost".into()),
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };

        let err = spec.validate("test").unwrap_err();

        assert!(err.to_string().contains("remote fields"));
    }

    #[test]
    fn validate_stdio_with_headers_fails() {
        let mut headers = IndexMap::new();
        headers.insert("Auth".into(), "Bearer tok".into());
        let spec = McpServer {
            transport_type: McpTransportType::Stdio,
            command: Some("cmd".into()),
            args: None,
            env: None,
            cwd: None,
            url: None,
            headers: Some(headers),
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };

        let err = spec.validate("test").unwrap_err();

        assert!(err.to_string().contains("remote fields"));
    }

    #[test]
    fn validate_http_with_url_succeeds() {
        let spec = http_server("http://localhost:8080");

        assert!(spec.validate("test").is_ok());
    }

    #[test]
    fn validate_http_missing_url_fails() {
        let spec = McpServer {
            transport_type: McpTransportType::Http,
            command: None,
            args: None,
            env: None,
            cwd: None,
            url: None,
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };

        let err = spec.validate("test").unwrap_err();

        assert!(err.to_string().contains("missing a \"url\" field"));
    }

    #[test]
    fn validate_http_with_command_fails() {
        let spec = McpServer {
            transport_type: McpTransportType::Http,
            command: Some("npx".into()),
            args: None,
            env: None,
            cwd: None,
            url: Some("http://localhost".into()),
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };

        let err = spec.validate("test").unwrap_err();

        assert!(err.to_string().contains("stdio fields"));
    }

    #[test]
    fn validate_http_with_args_fails() {
        let spec = McpServer {
            transport_type: McpTransportType::Http,
            command: None,
            args: Some(vec!["--flag".into()]),
            env: None,
            cwd: None,
            url: Some("http://localhost".into()),
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };

        let err = spec.validate("test").unwrap_err();

        assert!(err.to_string().contains("stdio fields"));
    }

    #[test]
    fn validate_http_with_cwd_fails() {
        let spec = McpServer {
            transport_type: McpTransportType::Http,
            command: None,
            args: None,
            env: None,
            cwd: Some("/tmp".into()),
            url: Some("http://localhost".into()),
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };

        let err = spec.validate("test").unwrap_err();

        assert!(err.to_string().contains("stdio fields"));
    }

    #[test]
    fn validate_sse_with_url_succeeds() {
        let spec = sse_server("http://sse.example.com");

        assert!(spec.validate("test").is_ok());
    }

    #[test]
    fn validate_sse_missing_url_fails() {
        let spec = McpServer {
            transport_type: McpTransportType::Sse,
            command: None,
            args: None,
            env: None,
            cwd: None,
            url: None,
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        };

        let err = spec.validate("test").unwrap_err();

        assert!(err.to_string().contains("missing a \"url\" field"));
    }

    #[test]
    fn is_remote_true_for_http_and_sse() {
        assert!(http_server("http://x").is_remote());
        assert!(sse_server("http://x").is_remote());
    }

    #[test]
    fn is_remote_false_for_stdio() {
        assert!(!stdio_server("cmd").is_remote());
    }

    #[test]
    fn deserialize_stdio_server_from_json() {
        let json = r#"{
            "mcpServers": {
                "my-server": {
                    "type": "stdio",
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server"]
                }
            }
        }"#;

        let config: McpServersConfig = serde_json::from_str(json).unwrap();

        assert!(config.mcp_servers.contains_key("my-server"));

        let spec = &config.mcp_servers["my-server"];

        assert_eq!(spec.transport_type, McpTransportType::Stdio);
        assert_eq!(spec.command.as_deref(), Some("npx"));
        assert_eq!(
            spec.args.as_ref().unwrap(),
            &["-y", "@modelcontextprotocol/server"]
        );
    }

    #[test]
    fn deserialize_http_server_from_json() {
        let json = r#"{
            "mcpServers": {
                "remote": {
                    "type": "http",
                    "url": "http://localhost:8080/mcp",
                    "headers": {"Authorization": "Bearer tok"}
                }
            }
        }"#;
        let config: McpServersConfig = serde_json::from_str(json).unwrap();

        let spec = &config.mcp_servers["remote"];

        assert_eq!(spec.transport_type, McpTransportType::Http);
        assert_eq!(spec.url.as_deref(), Some("http://localhost:8080/mcp"));
        assert_eq!(
            spec.headers.as_ref().unwrap()["Authorization"],
            "Bearer tok"
        );
    }

    #[test]
    fn deserialize_env_with_mixed_types() {
        let json = r#"{
            "mcpServers": {
                "s": {
                    "type": "stdio",
                    "command": "cmd",
                    "env": {
                        "STR_VAR": "hello",
                        "BOOL_VAR": true,
                        "INT_VAR": 42
                    }
                }
            }
        }"#;
        let config: McpServersConfig = serde_json::from_str(json).unwrap();

        let env = config.mcp_servers["s"].env.as_ref().unwrap();

        assert!(matches!(env["STR_VAR"], JsonField::Str(ref s) if s == "hello"));
        assert!(matches!(env["BOOL_VAR"], JsonField::Bool(true)));
        assert!(matches!(env["INT_VAR"], JsonField::Int(42)));
    }

    #[test]
    fn deserialize_multiple_servers() {
        let json = r#"{
            "mcpServers": {
                "github": { "type": "stdio", "command": "gh-mcp" },
                "remote-api": { "type": "http", "url": "http://api.example.com" }
            }
        }"#;

        let config: McpServersConfig = serde_json::from_str(json).unwrap();

        assert_eq!(config.mcp_servers.len(), 2);
        assert!(config.mcp_servers.contains_key("github"));
        assert!(config.mcp_servers.contains_key("remote-api"));
    }

    #[test]
    fn deserialize_empty_servers_map() {
        let json = r#"{ "mcpServers": {} }"#;

        let config: McpServersConfig = serde_json::from_str(json).unwrap();

        assert!(config.mcp_servers.is_empty());
    }

    #[test]
    fn deserialize_server_with_cwd() {
        let json = r#"{
            "mcpServers": {
                "s": {
                    "type": "stdio",
                    "command": "cmd",
                    "cwd": "/tmp/work"
                }
            }
        }"#;

        let config: McpServersConfig = serde_json::from_str(json).unwrap();

        assert_eq!(config.mcp_servers["s"].cwd.as_deref(), Some("/tmp/work"));
    }

    #[test]
    fn initialize_timeout_deserializes_and_round_trips() {
        let parse = |fields: &str| -> McpServer {
            let json = format!(r#"{{"type": "stdio", "command": "cmd"{fields}}}"#);
            serde_json::from_str(&json).unwrap()
        };
        let zero = parse(r#", "initializeTimeout": 0"#);
        let forty_five = parse(r#", "initializeTimeout": 45"#);
        let absent = parse("");

        assert_eq!(zero.initialize_timeout, Some(0));
        assert_eq!(forty_five.initialize_timeout, Some(45));
        assert_eq!(absent.initialize_timeout, None);
        for spec in [zero, forty_five, absent] {
            let json = serde_json::to_string(&spec).unwrap();
            let back: McpServer = serde_json::from_str(&json).unwrap();
            assert_eq!(back, spec, "{json}");
        }
    }

    #[test]
    fn initialize_bound_treats_zero_as_unbounded_and_absent_as_default() {
        let mut spec = stdio_server("cmd");

        assert_eq!(spec.initialize_bound(), Some(Duration::from_secs(300)));
        spec.initialize_timeout = Some(45);
        assert_eq!(spec.initialize_bound(), Some(Duration::from_secs(45)));
        spec.initialize_timeout = Some(0);
        assert_eq!(spec.initialize_bound(), None);
    }

    #[test]
    fn resolve_all_returns_all_configured_servers() {
        let registry = make_registry_with_config(&["github", "slack", "jira"]);

        let mut ids = registry.resolve_server_ids(Some(vec!["all".to_string()]));
        ids.sort();

        assert_eq!(ids, vec!["github", "jira", "slack"]);
    }

    #[test]
    fn resolve_comma_separated_returns_matching_servers() {
        let registry = make_registry_with_config(&["github", "slack", "jira"]);

        let mut ids =
            registry.resolve_server_ids(Some(vec!["github".to_string(), "jira".to_string()]));
        ids.sort();

        assert_eq!(ids, vec!["github", "jira"]);
    }

    #[test]
    fn resolve_single_server_name() {
        let registry = make_registry_with_config(&["github", "slack"]);

        let ids = registry.resolve_server_ids(Some(vec!["slack".to_string()]));

        assert_eq!(ids, vec!["slack"]);
    }

    #[test]
    fn resolve_none_returns_empty() {
        let registry = make_registry_with_config(&["github"]);

        let ids = registry.resolve_server_ids(None);

        assert!(ids.is_empty());
    }

    #[test]
    fn resolve_no_config_returns_empty() {
        let registry = McpRegistry::default();

        let ids = registry.resolve_server_ids(Some(vec!["all".to_string()]));

        assert!(ids.is_empty());
    }

    #[test]
    fn resolve_nonexistent_server_filtered_out() {
        let registry = make_registry_with_config(&["github"]);

        let ids = registry
            .resolve_server_ids(Some(vec!["github".to_string(), "nonexistent".to_string()]));

        assert_eq!(ids, vec!["github"]);
    }

    #[test]
    fn resolve_all_nonexistent_returns_empty() {
        let registry = make_registry_with_config(&["github"]);

        let ids = registry.resolve_server_ids(Some(vec!["foo".to_string(), "bar".to_string()]));

        assert!(ids.is_empty());
    }

    #[test]
    fn resolve_trims_whitespace() {
        let registry = make_registry_with_config(&["github", "slack"]);

        let mut ids = registry.resolve_server_ids(Some(vec![
            "  github  ".to_string(),
            "  slack  ".to_string(),
        ]));
        ids.sort();

        assert_eq!(ids, vec!["github", "slack"]);
    }

    #[test]
    fn registry_default_is_empty() {
        let registry = McpRegistry::default();

        assert!(registry.is_empty());
        assert!(registry.server_features().is_empty());
        assert!(registry.mcp_config().is_none());
        assert!(registry.log_path().is_none());
    }

    #[test]
    fn registry_with_config_reports_config() {
        let registry = make_registry_with_config(&["github"]);

        assert!(registry.mcp_config().is_some());
        assert!(
            registry
                .mcp_config()
                .unwrap()
                .mcp_servers
                .contains_key("github")
        );
    }

    #[test]
    fn meta_function_prefixes_are_correct() {
        assert_eq!(MCP_INVOKE_META_FUNCTION_NAME_PREFIX, "mcp_invoke");
        assert_eq!(MCP_SEARCH_META_FUNCTION_NAME_PREFIX, "mcp_search");
        assert_eq!(MCP_DESCRIBE_META_FUNCTION_NAME_PREFIX, "mcp_describe");
        assert_eq!(MCP_READ_META_FUNCTION_NAME_PREFIX, "mcp_read");
        assert_eq!(MCP_PROMPT_META_FUNCTION_NAME_PREFIX, "mcp_prompt");
    }

    #[test]
    fn is_mcp_meta_function_classifies_names() {
        assert!(is_mcp_meta_function("mcp_invoke_github"));
        assert!(is_mcp_meta_function("mcp_search_github"));
        assert!(is_mcp_meta_function("mcp_describe_github"));
        assert!(is_mcp_meta_function("mcp_read_github"));
        assert!(is_mcp_meta_function("mcp_prompt_github"));
        assert!(!is_mcp_meta_function("mcp_gateway_tool"));
        assert!(!is_mcp_meta_function("fs_read"));
        assert!(!is_mcp_meta_function(""));
        assert!(!is_mcp_meta_function("mcp_"));
    }

    #[test]
    fn meta_function_prefixes_are_not_prefixes_of_each_other() {
        for (i, a) in MCP_META_FUNCTION_PREFIXES.iter().enumerate() {
            for (j, b) in MCP_META_FUNCTION_PREFIXES.iter().enumerate() {
                if i != j {
                    assert!(!b.starts_with(a), "{a} is a prefix of {b}");
                }
            }
        }
    }

    #[test]
    fn is_mcp_meta_function_preserves_lax_prefix_matching() {
        assert!(is_mcp_meta_function("mcp_invoker_x"));
    }

    #[test]
    fn mcp_meta_function_names_returns_all_prefixes_in_order() {
        assert_eq!(
            mcp_meta_function_names("github"),
            vec![
                "mcp_invoke_github",
                "mcp_search_github",
                "mcp_describe_github",
                "mcp_read_github",
                "mcp_prompt_github",
            ]
        );
    }

    #[test]
    fn merge_bearer_token_both_none_returns_none() {
        assert!(merge_bearer_token(None, None).is_none());
    }

    #[test]
    fn merge_bearer_token_headers_only_passes_through() {
        let mut h = IndexMap::new();
        h.insert("X-Key".to_string(), "val".to_string());

        let result = merge_bearer_token(Some(&h), None).unwrap();

        assert_eq!(result["X-Key"], "val");
        assert!(!result.contains_key("Authorization"));
    }

    #[test]
    fn merge_bearer_token_token_only_injects_bearer() {
        let result = merge_bearer_token(None, Some("tok123".to_string())).unwrap();

        assert_eq!(result["Authorization"], "Bearer tok123");
    }

    #[test]
    fn merge_bearer_token_both_merges_and_overrides_authorization() {
        let mut h = IndexMap::new();
        h.insert("Authorization".to_string(), "old".to_string());
        h.insert("X-Custom".to_string(), "keep".to_string());

        let result = merge_bearer_token(Some(&h), Some("newtoken".to_string())).unwrap();

        assert_eq!(result["Authorization"], "Bearer newtoken");
        assert_eq!(result["X-Custom"], "keep");
    }

    #[test]
    fn merge_bearer_token_replaces_authorization_case_insensitively() {
        let mut h = IndexMap::new();
        h.insert("authorization".to_string(), "Bearer stale-1".to_string());
        h.insert("AUTHORIZATION".to_string(), "Bearer stale-2".to_string());
        h.insert("X-Custom".to_string(), "keep".to_string());

        let result = merge_bearer_token(Some(&h), Some("newtoken".to_string())).unwrap();

        assert_eq!(result.len(), 2);
        assert_eq!(result["Authorization"], "Bearer newtoken");
        assert_eq!(result["X-Custom"], "keep");
        assert!(!result.contains_key("authorization"));
        assert!(!result.contains_key("AUTHORIZATION"));
    }

    #[test]
    fn http_auth_from_token_status_maps_token_to_managed() {
        assert!(matches!(
            HttpAuth::from_token_status(&oauth::McpTokenStatus::Token("tok".into()), "srv"),
            HttpAuth::Managed { server, token } if server == "srv" && token == "tok"
        ));
        assert!(matches!(
            HttpAuth::from_token_status(&oauth::McpTokenStatus::NotAuthenticated, "srv"),
            HttpAuth::StaticOnly
        ));
        assert!(matches!(
            HttpAuth::from_token_status(&oauth::McpTokenStatus::RefreshFailed, "srv"),
            HttpAuth::StaticOnly
        ));
    }

    #[test]
    fn http_auth_debug_redacts_token() {
        let auth = HttpAuth::Managed {
            server: "srv".into(),
            token: "live-secret".into(),
        };

        let debug = format!("{auth:?}");

        assert!(debug.contains("srv"));
        assert!(debug.contains("<redacted>"));
        assert!(!debug.contains("live-secret"));
    }

    #[test]
    fn oauth_custom_headers_strips_authorization_case_insensitively() {
        let mut h = IndexMap::new();
        h.insert("Authorization".to_string(), "Bearer stale-1".to_string());
        h.insert("authorization".to_string(), "Bearer stale-2".to_string());
        h.insert("AUTHORIZATION".to_string(), "Bearer stale-3".to_string());
        h.insert("X-Custom".to_string(), "keep".to_string());

        let custom = oauth_custom_headers(Some(&h)).unwrap();

        assert_eq!(custom.len(), 1);
        assert_eq!(custom[&HeaderName::from_static("x-custom")], "keep");
    }

    #[test]
    fn oauth_custom_headers_none_is_empty() {
        assert!(oauth_custom_headers(None).unwrap().is_empty());
    }

    #[test]
    fn oauth_custom_headers_rejects_invalid_header_name() {
        let mut h = IndexMap::new();
        h.insert("bad header".to_string(), "v".to_string());

        assert!(oauth_custom_headers(Some(&h)).is_err());
    }

    #[test]
    fn oauth_custom_headers_keeps_non_authorization_headers() {
        let mut h = IndexMap::new();
        h.insert("X-Api-Key".to_string(), "k".to_string());
        h.insert("X-Trace".to_string(), "t".to_string());

        let custom = oauth_custom_headers(Some(&h)).unwrap();

        assert_eq!(custom.len(), 2);
        assert_eq!(custom[&HeaderName::from_static("x-api-key")], "k");
        assert_eq!(custom[&HeaderName::from_static("x-trace")], "t");
    }

    #[test]
    fn is_auth_required_error_matches_rmcp_message() {
        let e = anyhow!("Auth required, when send initialize request");

        assert!(is_auth_required_error(&e));
    }

    #[test]
    fn is_auth_required_error_does_not_match_unrelated() {
        let e = anyhow!("Connection refused");

        assert!(!is_auth_required_error(&e));
    }

    #[test]
    fn is_auth_required_error_survives_context_wrapping() {
        let e = anyhow!("Auth required, when send initialize request").context(
            "MCP server 'github' requires OAuth authentication. \
             Run `coyote --auth-mcp github` or `.mcp auth github` in the REPL to authenticate.",
        );

        assert!(is_auth_required_error(&e));
    }

    #[test]
    fn auth_reason_maps_token_status() {
        assert_eq!(
            McpAuthReason::from_token_status(&oauth::McpTokenStatus::Token("tok".into())),
            McpAuthReason::TokenRejected
        );
        assert_eq!(
            McpAuthReason::from_token_status(&oauth::McpTokenStatus::NotAuthenticated),
            McpAuthReason::NotAuthenticated
        );
        assert_eq!(
            McpAuthReason::from_token_status(&oauth::McpTokenStatus::RefreshFailed),
            McpAuthReason::RefreshFailed
        );
    }

    #[test]
    fn mcp_auth_required_context_downcasts_with_reason() {
        let e = anyhow!("Auth required, when send initialize request")
            .context(McpAuthRequired::new("github", McpAuthReason::RefreshFailed));

        assert!(is_auth_required_error(&e));
        let ctx = e.downcast_ref::<McpAuthRequired>().unwrap();
        assert_eq!(ctx.server, "github");
        assert_eq!(ctx.reason, McpAuthReason::RefreshFailed);
    }

    #[test]
    #[serial_test::serial]
    fn mcp_auth_required_display_is_reason_specific() {
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let msg = |reason| McpAuthRequired::new("github", reason).to_string();

        assert_eq!(
            msg(McpAuthReason::NotAuthenticated),
            "MCP server 'github' requires OAuth authentication and was not started (no stored credentials). Run `.mcp auth github` (or `coyote --auth-mcp github`) to authenticate and attach it."
        );
        assert_eq!(
            msg(McpAuthReason::RefreshFailed),
            "MCP server 'github' was not started: stored OAuth token has expired and automatic refresh failed. Run `.mcp auth github` (or `coyote --auth-mcp github`) to re-authenticate and attach it."
        );
        assert_eq!(
            msg(McpAuthReason::TokenRejected),
            "MCP server 'github' was not started: the server rejected the stored OAuth token. Run `.mcp auth github` (or `coyote --auth-mcp github`) to re-authenticate and attach it."
        );
    }

    #[test]
    #[serial_test::serial]
    fn mcp_auth_required_display_inside_a_sandbox_points_at_the_host() {
        let _sandbox = crate::testing::EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let msg = |reason| McpAuthRequired::new("github", reason).to_string();

        assert_eq!(
            msg(McpAuthReason::NotAuthenticated),
            oauth::sandbox_not_signed_in_hint("github")
        );
        for (reason, clause) in [
            (McpAuthReason::RefreshFailed, "could not be refreshed"),
            (McpAuthReason::TokenRejected, "rejected the OAuth token"),
        ] {
            let message = msg(reason);
            assert!(
                message.starts_with("MCP server 'github' was not started: "),
                "{message}"
            );
            assert!(message.contains(clause), "{message}");
            assert!(
                message.contains(&oauth::host_sign_in_hint("github")),
                "{message}"
            );
            assert!(!message.contains(".mcp auth"), "{message}");
        }
    }

    #[cfg(unix)]
    fn process_alive(pid: u32) -> bool {
        // Signal 0 performs the permission and existence checks only; a
        // reaped child answers ESRCH.
        unsafe { libc::kill(pid as libc::pid_t, 0) == 0 }
    }

    /// A stdio server that holds the pipe open and never answers; `exec`
    /// keeps the shell from leaving a `sleep` grandchild behind when the
    /// dropped transport kills the pid we know.
    #[cfg(unix)]
    fn silent_stdio_server() -> TokioChildProcess {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg("exec sleep 30");
        TokioChildProcess::new(cmd).unwrap()
    }

    /// A stdio server that accepts the pipe but never answers `initialize`
    /// is given up on at the bound, and the child goes with the dropped
    /// transport instead of lingering as an orphan.
    #[cfg(unix)]
    #[tokio::test]
    async fn serve_bounded_gives_up_on_a_server_that_never_initializes() {
        let transport = silent_stdio_server();
        let pid = transport.id().unwrap();
        assert!(process_alive(pid));

        let started = std::time::Instant::now();
        let err = serve_bounded(transport, Some(Duration::from_millis(200)), || {
            "MCP server: sh".to_string()
        })
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "MCP server: sh did not finish initializing within 0.2s"
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        for _ in 0..100 {
            if !process_alive(pid) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("child {pid} outlived the dropped transport");
    }

    /// Without a bound the handshake simply waits on the server.
    #[cfg(unix)]
    #[tokio::test]
    async fn serve_bounded_without_a_bound_waits_on_the_server() {
        let transport = silent_stdio_server();

        let handshake = serve_bounded(transport, None, || "MCP server: sh".to_string());
        let still_pending = tokio::time::timeout(Duration::from_millis(300), handshake)
            .await
            .is_err();

        assert!(still_pending);
    }

    /// A server that exits before answering fails the handshake itself, as
    /// opposed to running out the bound, and the error names the server.
    #[cfg(unix)]
    #[tokio::test]
    async fn serve_bounded_reports_a_handshake_failure_under_the_server_name() {
        let transport = TokioChildProcess::new(Command::new("true")).unwrap();

        let err = serve_bounded(transport, Some(Duration::from_secs(30)), || {
            "MCP server: true".to_string()
        })
        .await
        .unwrap_err();

        let message = err.to_string();
        assert!(
            message.starts_with("Failed to initialize MCP server: true"),
            "{message}"
        );
    }

    /// An isolated config dir, workspace dir and local vault, with the
    /// sandbox flag cleared so secrets come from the vault even when the
    /// suite itself runs inside a sandbox.
    struct RegistryFixture {
        store: crate::testing::TempLocalVault,
        _sandbox: crate::testing::EnvVarGuard,
        _config: crate::testing::TestConfigDirGuard,
    }

    impl RegistryFixture {
        fn new(label: &str) -> Self {
            Self {
                _config: crate::testing::TestConfigDirGuard::new(label),
                _sandbox: crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG),
                store: crate::testing::TempLocalVault::new(label),
            }
        }

        fn add_secret(&self, name: &str, value: &str) {
            let _tui_on = crate::tui::OwnerGuard::tui_for_test();
            let prompter =
                crate::prompt::ScriptedPrompter::new(vec![crate::prompt::PromptAnswer::Text(
                    value.to_string(),
                )]);
            self.store.vault.add_secret(name, &prompter).unwrap();
        }

        fn write_global(&self, content: &str) {
            std::fs::write(paths::mcp_config_file(), content).unwrap();
        }

        fn write_workspace(&self, content: &str) {
            std::fs::write(paths::workspace_config_dir().join("mcp.json"), content).unwrap();
        }

        async fn init(&self, use_workspace: bool) -> Result<McpRegistry> {
            let app_config = AppConfig {
                no_workspace_mcp: !use_workspace,
                ..AppConfig::default()
            };
            McpRegistry::init(
                None,
                false,
                None,
                crate::utils::create_abort_signal(),
                &app_config,
                &self.store.vault,
            )
            .await
        }
    }

    fn server_names(config: &McpServersConfig) -> Vec<&str> {
        config.mcp_servers.keys().map(String::as_str).collect()
    }

    fn blocked(entries: &[(&str, &[&str])]) -> BTreeMap<String, Vec<String>> {
        entries
            .iter()
            .map(|(server, secrets)| {
                (
                    server.to_string(),
                    secrets.iter().map(|s| s.to_string()).collect(),
                )
            })
            .collect()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn missing_secret_in_a_string_blocks_only_its_server() {
        crate::testing::install_log_collector();
        let fixture = RegistryFixture::new("mcp-block-string");
        fixture.add_secret("PRESENT_KEY", "present");
        fixture.write_global(
            r#"{
  "mcpServers": {
    "needs-key": {"type": "stdio", "command": "echo", "env": {"K": "{{MISSING_STRING_KEY}}"}},
    "fine": {"type": "stdio", "command": "echo", "env": {"K": "{{PRESENT_KEY}}"}}
  }
}"#,
        );

        let registry = fixture.init(false).await.unwrap();

        let config = registry.mcp_config().unwrap();
        assert_eq!(server_names(config), ["fine"]);
        assert_eq!(
            config.mcp_servers["fine"].env.as_ref().unwrap()["K"],
            JsonField::Str("present".to_string())
        );
        assert_eq!(
            config.blocked,
            blocked(&[("needs-key", &["MISSING_STRING_KEY"])])
        );
        assert!(
            crate::testing::warn_snapshot().iter().any(|w| w.contains(
                "MCP server 'needs-key' was not started: the vault has no secret named 'MISSING_STRING_KEY'"
            )),
            "{:?}",
            crate::testing::warn_snapshot()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn several_missing_secrets_in_one_header_are_all_named() {
        let fixture = RegistryFixture::new("mcp-block-bearer");
        fixture.write_global(
            r#"{"mcpServers": {
  "remote": {"type": "http", "url": "https://example.test", "headers": {"Authorization": "Bearer {{TOKEN_A}} {{TOKEN_B}} {{TOKEN_A}}"}}
}}"#,
        );

        let registry = fixture.init(false).await.unwrap();

        let config = registry.mcp_config().unwrap();
        assert!(config.mcp_servers.is_empty());
        assert_eq!(
            config.blocked,
            blocked(&[("remote", &["TOKEN_A", "TOKEN_B"])])
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn missing_secret_in_a_number_position_blocks_only_its_server() {
        let fixture = RegistryFixture::new("mcp-block-number");
        fixture.write_global(
            r#"{"mcpServers": {
  "slow": {"type": "stdio", "command": "echo", "initializeTimeout": {{MISSING_TIMEOUT}}},
  "fine": {"type": "stdio", "command": "echo"}
}}"#,
        );

        let registry = fixture.init(false).await.unwrap();

        let config = registry.mcp_config().unwrap();
        assert_eq!(server_names(config), ["fine"]);
        assert_eq!(config.blocked, blocked(&[("slow", &["MISSING_TIMEOUT"])]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn present_secret_in_a_number_position_still_interpolates() {
        let fixture = RegistryFixture::new("mcp-present-number");
        fixture.add_secret("INIT_TIMEOUT", "30");
        fixture.write_global(
            r#"{"mcpServers": {
  "slow": {"type": "stdio", "command": "echo", "initializeTimeout": {{INIT_TIMEOUT}}}
}}"#,
        );

        let registry = fixture.init(false).await.unwrap();

        let config = registry.mcp_config().unwrap();
        assert_eq!(config.mcp_servers["slow"].initialize_timeout, Some(30));
        assert!(config.blocked.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn glued_placeholder_with_a_missing_secret_is_the_missing_secrets_error() {
        let fixture = RegistryFixture::new("mcp-glued");
        fixture.write_global(
            r#"{"mcpServers": {
  "slow": {"type": "stdio", "command": "echo", "initializeTimeout": {{GLUED_TIMEOUT}}000}
}}"#,
        );

        let err = fixture.init(false).await.unwrap_err();

        let message = format!("{err:#}");
        assert!(
            message.contains(
                "references secrets that are missing from the vault: [\"GLUED_TIMEOUT\"]"
            ),
            "{message}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn missing_secret_outside_every_server_is_the_missing_secrets_error() {
        let fixture = RegistryFixture::new("mcp-stray");
        fixture.write_global(
            r#"{
  "note": "{{STRAY_SECRET}}",
  "mcpServers": {"fine": {"type": "stdio", "command": "echo"}}
}"#,
        );

        let err = fixture.init(false).await.unwrap_err();

        let message = format!("{err:#}");
        assert!(
            message
                .contains("references secrets that are missing from the vault: [\"STRAY_SECRET\"]"),
            "{message}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn missing_secret_in_a_server_name_is_the_missing_secrets_error() {
        let fixture = RegistryFixture::new("mcp-name-secret");
        fixture.write_global(
            r#"{"mcpServers": {
  "{{NAME_SECRET}}": {"type": "stdio", "command": "echo"},
  "fine": {"type": "stdio", "command": "echo"}
}}"#,
        );

        let err = fixture.init(false).await.unwrap_err();

        let message = err.to_string();
        assert!(
            message
                .contains("references secrets that are missing from the vault: [\"NAME_SECRET\"]"),
            "{message}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn missing_secret_when_mcp_servers_is_not_an_object_is_the_missing_secrets_error() {
        let fixture = RegistryFixture::new("mcp-servers-not-object");
        fixture.write_global(r#"{"mcpServers": "{{WHOLE_SECRET}}"}"#);

        let err = fixture.init(false).await.unwrap_err();

        let message = err.to_string();
        assert!(
            message
                .contains("references secrets that are missing from the vault: [\"WHOLE_SECRET\"]"),
            "{message}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn global_parse_error_names_the_file_and_position() {
        let fixture = RegistryFixture::new("mcp-parse-error");
        fixture.write_global("{\"mcpServers\": {\n  \"broken\": {\"type\": \"stdio\",}\n}}");

        let err = fixture.init(false).await.unwrap_err();

        assert!(
            err.to_string()
                .starts_with("Failed to load MCP config file at "),
            "{err:#}"
        );
        assert!(format!("{err:#}").contains("line 2"), "{err:#}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn blocked_workspace_entry_replaces_a_loaded_global_one() {
        let fixture = RegistryFixture::new("mcp-ws-blocks");
        fixture.write_global(
            r#"{"mcpServers": {
  "shared": {"type": "stdio", "command": "echo"},
  "other": {"type": "stdio", "command": "echo"}
}}"#,
        );
        fixture.write_workspace(
            r#"{"mcpServers": {
  "shared": {"type": "stdio", "command": "echo", "env": {"K": "{{WS_MISSING}}"}}
}}"#,
        );

        let registry = fixture.init(true).await.unwrap();

        let config = registry.mcp_config().unwrap();
        assert_eq!(server_names(config), ["other"]);
        assert_eq!(config.blocked, blocked(&[("shared", &["WS_MISSING"])]));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn loaded_workspace_entry_replaces_a_blocked_global_one() {
        let fixture = RegistryFixture::new("mcp-ws-unblocks");
        fixture.write_global(
            r#"{"mcpServers": {
  "shared": {"type": "stdio", "command": "echo", "env": {"K": "{{GLOBAL_MISSING}}"}}
}}"#,
        );
        fixture.write_workspace(
            r#"{"mcpServers": {
  "shared": {"type": "stdio", "command": "workspace-echo"}
}}"#,
        );

        let registry = fixture.init(true).await.unwrap();

        let config = registry.mcp_config().unwrap();
        assert_eq!(server_names(config), ["shared"]);
        assert_eq!(
            config.mcp_servers["shared"].command.as_deref(),
            Some("workspace-echo")
        );
        assert!(config.blocked.is_empty());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn workspace_file_that_cannot_be_attributed_is_skipped() {
        crate::testing::install_log_collector();
        let fixture = RegistryFixture::new("mcp-ws-skip");
        fixture.write_global(r#"{"mcpServers": {"global": {"type": "stdio", "command": "echo"}}}"#);
        fixture.write_workspace(
            r#"{"mcpServers": {
  "local": {"type": "stdio", "command": "echo", "initializeTimeout": {{WS_GLUED}}000}
}}"#,
        );

        let registry = fixture.init(true).await.unwrap();

        let config = registry.mcp_config().unwrap();
        assert_eq!(server_names(config), ["global"]);
        assert!(config.blocked.is_empty());
        assert!(
            crate::testing::warn_snapshot().iter().any(|w| {
                w.starts_with("Failed to process workspace MCP config:") && w.contains("WS_GLUED")
            }),
            "{:?}",
            crate::testing::warn_snapshot()
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn inside_a_sandbox_secrets_come_from_env_vars() {
        let fixture = RegistryFixture::new("mcp-sandbox");
        let _flag = crate::testing::EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let _present = crate::testing::EnvVarGuard::set(
            crate::sandbox::sandbox_secret_env_var("SANDBOX_PRESENT"),
            "from-env",
        );
        let _absent = crate::testing::EnvVarGuard::unset(crate::sandbox::sandbox_secret_env_var(
            "SANDBOX_ABSENT",
        ));
        fixture.write_global(
            r#"{"mcpServers": {
  "has-env": {"type": "stdio", "command": "echo", "env": {"K": "{{SANDBOX_PRESENT}}"}},
  "lacks-env": {"type": "stdio", "command": "echo", "env": {"K": "{{SANDBOX_ABSENT}}"}}
}}"#,
        );

        let registry = fixture.init(false).await.unwrap();

        let config = registry.mcp_config().unwrap();
        assert_eq!(server_names(config), ["has-env"]);
        assert_eq!(
            config.mcp_servers["has-env"].env.as_ref().unwrap()["K"],
            JsonField::Str("from-env".to_string())
        );
        assert_eq!(
            config.blocked,
            blocked(&[("lacks-env", &["SANDBOX_ABSENT"])])
        );
        let message = McpMissingSecrets::new("lacks-env", &config.blocked["lacks-env"]);
        assert!(message.sandbox);
    }

    #[test]
    fn missing_secrets_message_names_the_secret_and_how_to_add_it() {
        let message = McpMissingSecrets {
            server: "github".to_string(),
            secrets: vec!["GITHUB_TOKEN".to_string()],
            sandbox: false,
        };

        assert_eq!(
            message.to_string(),
            "MCP server 'github' was not started: the vault has no secret named 'GITHUB_TOKEN'. \
             Add it to the vault with `.vault add GITHUB_TOKEN` (or `coyote --add-secret \
             GITHUB_TOKEN`); the server starts the next time coyote does."
        );
    }

    #[test]
    fn missing_secrets_message_lists_several_secrets() {
        let message = McpMissingSecrets {
            server: "api".to_string(),
            secrets: vec!["A".to_string(), "B".to_string(), "C".to_string()],
            sandbox: false,
        };

        assert_eq!(
            message.to_string(),
            "MCP server 'api' was not started: the vault has no secrets named 'A', 'B' and 'C'. \
             Add them to the vault with `.vault add A`, `.vault add B` and `.vault add C` (or \
             `coyote --add-secret A`, `coyote --add-secret B` and `coyote --add-secret \
             C`); the server starts the next time coyote does."
        );
    }

    #[test]
    fn missing_secrets_message_in_a_sandbox_points_at_the_host() {
        let message = McpMissingSecrets {
            server: "github".to_string(),
            secrets: vec!["GITHUB_TOKEN".to_string()],
            sandbox: true,
        };

        assert_eq!(
            message.to_string(),
            "MCP server 'github' was not started: the sandbox has no secret named 'GITHUB_TOKEN'. \
             Add it on the host with `coyote --add-secret GITHUB_TOKEN` and re-create the \
             sandbox."
        );
    }

    #[test]
    fn missing_tag_lists_one_two_and_three_secrets() {
        let tag = |secrets: &[&str]| {
            let secrets: Vec<String> = secrets.iter().map(|s| s.to_string()).collect();
            McpMissingSecrets {
                server: "api".to_string(),
                secrets,
                sandbox: false,
            }
            .missing_tag()
        };

        assert_eq!(tag(&["A"]), "missing secret: A");
        assert_eq!(tag(&["A", "B"]), "missing secrets: A and B");
        assert_eq!(tag(&["A", "B", "C"]), "missing secrets: A, B and C");
    }
}
