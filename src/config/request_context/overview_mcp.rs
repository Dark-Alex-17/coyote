//! What the MCP servers pop-up lists, read from the context.

use super::{RequestContext, configured_mcp_server_ids, is_configured_mcp_server};
use crate::client::oauth::OAuthTokens;
use crate::config::{RoleLike, paths};
use crate::mcp::{McpServer, McpServerFeatures, McpTransportType, oauth};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use serde_json::{Map, Value};
use std::fs;

/// A configured MCP server as the context sees it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpServerRow {
    pub(crate) name: String,
    pub(crate) enabled_here: bool,
    /// Taken from the written mcp.json entry for a server left out for
    /// missing secrets; `None` when neither names a known transport.
    pub(crate) transport: Option<&'static str>,
    /// The command line of a stdio server, or the URL of a remote one, as
    /// written in mcp.json, so a vault placeholder is never resolved.
    pub(crate) target: Option<String>,
    pub(crate) running: bool,
    /// Tools the running server lists; `None` until its detail is listed,
    /// and when it is not running or the listing failed.
    pub(crate) tool_count: Option<usize>,
    pub(crate) missing_secrets: Vec<String>,
    pub(crate) needs_sign_in: bool,
    /// In mcp.json but not loaded by this session.
    pub(crate) restart_needed: bool,
}

/// What a running server answered when asked to list something.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum McpListing {
    NotDeclared,
    Failed,
    Listed(usize),
}

impl McpListing {
    fn of<T, E>(listing: std::result::Result<Vec<T>, E>) -> Self {
        listing.map_or(McpListing::Failed, |items| McpListing::Listed(items.len()))
    }

    pub(crate) fn count(self) -> usize {
        match self {
            McpListing::Listed(count) => count,
            McpListing::NotDeclared | McpListing::Failed => 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum McpToolAccess {
    /// Callable; (pattern, layer label) pairs, the first pattern each
    /// filter layer matched it with, empty when the server is not filtered.
    Allowed(Vec<(String, &'static str)>),
    /// Left out by the layer with this label.
    Hidden(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpToolDetail {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) access: McpToolAccess,
}

/// A running server's capabilities, filter layers and tools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpServerDetail {
    pub(crate) name: String,
    pub(crate) transport: &'static str,
    pub(crate) serves_tools: bool,
    pub(crate) resources: McpListing,
    pub(crate) resource_templates: McpListing,
    pub(crate) prompts: McpListing,
    /// Each filter layer's source and its patterns.
    pub(crate) filter_layers: Vec<(String, Vec<String>)>,
    /// Sorted by name.
    pub(crate) tools: Vec<McpToolDetail>,
    /// Patterns a context layer holds that match no allowed tool, by
    /// layer label.
    pub(crate) dead_patterns: Vec<(&'static str, String)>,
}

fn transport_label(transport: &McpTransportType) -> &'static str {
    match transport {
        McpTransportType::Stdio => "stdio",
        McpTransportType::Http => "http",
        McpTransportType::Sse => "sse",
    }
}

/// The `mcpServers` entries of the user's and the workspace's mcp.json as
/// written, before vault secrets are put in. A workspace entry replaces a
/// user entry of the same name even when the loader would reject it and
/// keep the user one. A file that cannot be read adds nothing.
fn written_servers(no_workspace_mcp: bool) -> Map<String, Value> {
    let workspace = (!no_workspace_mcp)
        .then(paths::workspace_mcp_config_file)
        .flatten();
    let mut servers = Map::new();
    for path in std::iter::once(paths::mcp_config_file()).chain(workspace) {
        let entries = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(
                |mut root| match root.get_mut("mcpServers").map(Value::take) {
                    Some(Value::Object(entries)) => Some(entries),
                    _ => None,
                },
            );
        servers.extend(entries.into_iter().flatten());
    }
    servers
}

/// The names in mcp.json a restart would load, by the startup loader's
/// rules: valid user entries, then valid workspace entries, read only when
/// the user file exists and is not blank. Secrets are not checked.
fn loadable_servers(no_workspace_mcp: bool) -> Vec<String> {
    let Some(user) = fs::read_to_string(paths::mcp_config_file())
        .ok()
        .filter(|raw| !raw.trim().is_empty())
    else {
        return Vec::new();
    };
    let workspace = (!no_workspace_mcp)
        .then(paths::workspace_mcp_config_file)
        .flatten()
        .and_then(|path| fs::read_to_string(path).ok());
    let mut names = Vec::new();
    for raw in std::iter::once(user).chain(workspace) {
        let Some(Value::Object(entries)) = serde_json::from_str::<Value>(&raw)
            .ok()
            .and_then(|mut root| root.get_mut("mcpServers").map(Value::take))
        else {
            continue;
        };
        for (name, entry) in entries {
            let valid = serde_json::from_value::<McpServer>(entry).is_ok_and(|mut spec| {
                // `validate` prints a warning for an empty `allowedTools`, which
                // would land on the TUI's screen; it does not affect validity.
                spec.allowed_tools = None;
                spec.validate(&name).is_ok()
            });
            if valid {
                names.push(name);
            }
        }
    }
    names
}

fn written_transport(entry: &Value) -> Option<McpTransportType> {
    let transport = entry.get("type")?;
    serde_json::from_value(transport.clone()).ok()
}

fn written_target(entry: &Value, remote: bool) -> Option<String> {
    if remote {
        return entry.get("url")?.as_str().map(str::to_string);
    }
    let command = entry.get("command").and_then(Value::as_str);
    let args = entry
        .get("args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str);
    let words: Vec<&str> = command.into_iter().chain(args).collect();
    Some(words.join(" "))
}

/// A stopped remote server with no `Authorization` header needs sign-in
/// when its saved token has expired with no refresh token, or when it has
/// no token and either has an `oauth` entry or is enabled here (it failed
/// to start). A server that is running, local, header-authenticated or
/// holding a usable or refreshable token does not.
fn needs_sign_in(
    spec: &McpServer,
    enabled_here: bool,
    running: bool,
    token: Option<&OAuthTokens>,
    now: i64,
) -> bool {
    if !spec.is_remote() || running {
        return false;
    }
    let header_auth = spec.headers.as_ref().is_some_and(|headers| {
        headers
            .keys()
            .any(|key| key.eq_ignore_ascii_case("authorization"))
    });
    if header_auth {
        return false;
    }
    match token {
        Some(token) => token.expires_at <= now && token.refresh_token.is_none(),
        None => spec.oauth.is_some() || enabled_here,
    }
}

impl RequestContext {
    /// Every configured server, loaded, left out for missing secrets, or in
    /// mcp.json but not loaded when a restart would load it, by name. A saved
    /// sign-in is read as it is on disk, never refreshed.
    pub(crate) fn mcp_overview(&self) -> Vec<McpServerRow> {
        let mcp_config = self.app.mcp_config.as_ref();
        let no_workspace_mcp = self.app.config.no_workspace_mcp;
        let written = written_servers(no_workspace_mcp);
        let mut names = mcp_config
            .map(configured_mcp_server_ids)
            .unwrap_or_default();
        names.extend(loadable_servers(no_workspace_mcp));
        names.sort_unstable();
        names.dedup();
        let enabled = if self.agent_accepting_mcp_additions().is_some() {
            self.agent_effective_mcp_servers()
        } else if let Some(session) = &self.session {
            session.enabled_mcp_servers()
        } else if let Some(role) = &self.role {
            role.enabled_mcp_servers()
        } else {
            self.app.config.enabled_mcp_servers.clone()
        };
        let skill_mcps = self.skill_mcp_servers();
        let now = Utc::now().timestamp();
        let mut rows = Vec::with_capacity(names.len());
        for name in names {
            let enabled_here = skill_mcps.contains(name.as_str())
                || enabled.as_ref().is_some_and(|list| {
                    list.iter().any(|s| s.trim() == "all") || self.mcp_list_covers(list, &name)
                });
            let restart_needed =
                !mcp_config.is_some_and(|config| is_configured_mcp_server(config, &name));
            let spec = mcp_config.and_then(|config| config.mcp_servers.get(&name));
            let entry = written.get(&name);
            let transport = spec
                .map(|spec| spec.transport_type.clone())
                .or_else(|| entry.and_then(written_transport));
            let target = transport
                .as_ref()
                .zip(entry)
                .and_then(|(transport, entry)| {
                    written_target(entry, *transport != McpTransportType::Stdio)
                });
            let running = self.mcp_server_running(&name);
            let needs_sign_in = spec.is_some_and(|spec| {
                needs_sign_in(
                    spec,
                    enabled_here,
                    running,
                    oauth::saved_mcp_token(&name).as_ref(),
                    now,
                )
            });
            rows.push(McpServerRow {
                enabled_here,
                transport: transport.as_ref().map(transport_label),
                target,
                running,
                tool_count: None,
                missing_secrets: mcp_config
                    .and_then(|config| config.blocked.get(&name).cloned())
                    .unwrap_or_default(),
                needs_sign_in,
                restart_needed,
                name,
            });
        }
        rows
    }

    /// Where `.mcp enable` and `.mcp disable` write, named for the user;
    /// `None` for the global settings.
    pub(crate) fn mcp_scope_label(&self) -> Option<String> {
        if let Some(agent) = self.agent_accepting_mcp_additions() {
            Some(format!("agent '{}'", agent.name()))
        } else if let Some(session) = &self.session {
            Some(format!("session '{}'", session.name()))
        } else {
            self.role
                .as_ref()
                .map(|role| format!("role '{}'", role.name()))
        }
    }

    /// Whether the MCP server `name` is connected in this context.
    pub(crate) fn mcp_server_running(&self, name: &str) -> bool {
        self.tool_scope.mcp_runtime.servers.contains_key(name)
    }

    /// What the running server `name` serves and which of its tools the
    /// filter layers let through.
    pub(crate) async fn mcp_server_detail(&self, name: &str) -> Result<McpServerDetail> {
        if let Some(secrets) = self
            .app
            .mcp_config
            .as_ref()
            .and_then(|config| config.blocked.get(name))
        {
            bail!("{}", self.mcp_missing_secrets_message(name, secrets));
        }
        let Some(spec) = self
            .app
            .mcp_config
            .as_ref()
            .and_then(|config| config.mcp_servers.get(name))
        else {
            bail!(
                "MCP server '{name}' is not configured. Run `{}` to see what's available",
                self.render_hints(".list mcp-servers")
            );
        };
        let Some(handle) = self.tool_scope.mcp_runtime.servers.get(name).cloned() else {
            bail!(
                "MCP server '{name}' is not running. Enable it with `{} {name}`.",
                self.render_hints(".mcp enable")
            );
        };

        let info = handle.peer_info();
        let features =
            McpServerFeatures::from_capabilities(name, info.as_ref().map(|i| &i.capabilities));
        let (resources, resource_templates) = if features.resources {
            (
                McpListing::of(handle.list_all_resources().await),
                McpListing::of(handle.list_all_resource_templates().await),
            )
        } else {
            (McpListing::NotDeclared, McpListing::NotDeclared)
        };
        let prompts = if features.prompts {
            McpListing::of(handle.list_all_prompts().await)
        } else {
            McpListing::NotDeclared
        };

        let filter = self.tool_scope.mcp_runtime.tool_filters.get(name);
        let filter_layers = filter
            .map(|f| {
                f.layers()
                    .map(|(source, patterns)| (source.to_string(), patterns.to_vec()))
                    .collect()
            })
            .unwrap_or_default();

        let listed = handle
            .list_all_tools()
            .await
            .with_context(|| format!("Failed to list tools on MCP server '{name}'"))?;
        let mut tools: Vec<McpToolDetail> = listed
            .iter()
            .map(|tool| {
                let name = tool.name.to_string();
                let access = match filter.map(|f| f.allows_explain(&name)) {
                    None => McpToolAccess::Allowed(Vec::new()),
                    Some(Ok(matches)) => McpToolAccess::Allowed(
                        matches
                            .into_iter()
                            .map(|(source, pattern)| (pattern.to_string(), source.short_label()))
                            .collect(),
                    ),
                    Some(Err(source)) => McpToolAccess::Hidden(source.short_label()),
                };
                McpToolDetail {
                    description: tool.description.as_deref().unwrap_or_default().to_string(),
                    name,
                    access,
                }
            })
            .collect();
        tools.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let dead_patterns = filter
            .map(|f| {
                let names: Vec<String> = tools.iter().map(|tool| tool.name.clone()).collect();
                f.dead_context_patterns(&names)
                    .into_iter()
                    .map(|(source, pattern)| (source.short_label(), pattern.to_string()))
                    .collect()
            })
            .unwrap_or_default();

        Ok(McpServerDetail {
            name: name.to_string(),
            transport: transport_label(&spec.transport_type),
            serves_tools: features.tools,
            resources,
            resource_templates,
            prompts,
            filter_layers,
            tools,
            dead_patterns,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WORKSPACE_COYOTE_DIR_NAME, WorkingMode};
    use crate::mcp::{McpOAuthConfig, McpServersConfig};
    use crate::testing::TestConfigDirGuard;
    use indexmap::IndexMap;
    use serial_test::serial;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const NOW: i64 = 1_000_000;

    fn server(transport_type: McpTransportType) -> McpServer {
        McpServer {
            transport_type,
            command: None,
            args: None,
            env: None,
            cwd: None,
            url: Some("https://mcp.example.com".to_string()),
            headers: None,
            oauth: None,
            allowed_tools: None,
            initialize_timeout: None,
        }
    }

    fn with_oauth(mut spec: McpServer) -> McpServer {
        spec.oauth = Some(McpOAuthConfig {
            client_id: Some("client".to_string()),
            client_secret: None,
            callback_port: None,
            redirect_host: None,
        });
        spec
    }

    fn token(expires_at: i64, refresh_token: Option<&str>) -> OAuthTokens {
        OAuthTokens {
            access_token: "access".to_string(),
            refresh_token: refresh_token.map(str::to_string),
            expires_at,
            account_id: None,
            issuer: None,
        }
    }

    #[test]
    fn an_authorization_header_never_needs_sign_in() {
        for key in ["Authorization", "authorization"] {
            let mut spec = with_oauth(server(McpTransportType::Http));
            spec.headers = Some(IndexMap::from([(key.to_string(), "Bearer x".to_string())]));
            assert!(!needs_sign_in(&spec, true, false, None, NOW), "{key}");
        }
    }

    #[test]
    fn an_enabled_stopped_remote_server_without_a_token_needs_sign_in() {
        let spec = server(McpTransportType::Http);
        assert!(needs_sign_in(&spec, true, false, None, NOW));
    }

    #[test]
    fn a_remote_server_not_enabled_without_oauth_or_token_does_not() {
        let spec = server(McpTransportType::Sse);
        assert!(!needs_sign_in(&spec, false, false, None, NOW));
    }

    #[test]
    fn an_expired_token_needs_sign_in_unless_it_can_refresh() {
        let spec = with_oauth(server(McpTransportType::Http));
        let expired = token(NOW - 1, None);
        assert!(needs_sign_in(&spec, false, false, Some(&expired), NOW));
        let refreshable = token(NOW - 1, Some("refresh"));
        assert!(!needs_sign_in(&spec, false, false, Some(&refreshable), NOW));
        let live = token(NOW + 60, None);
        assert!(!needs_sign_in(&spec, false, false, Some(&live), NOW));
    }

    #[test]
    fn a_running_or_stdio_server_never_needs_sign_in() {
        let remote = with_oauth(server(McpTransportType::Http));
        assert!(!needs_sign_in(&remote, true, true, None, NOW));
        let stdio = with_oauth(server(McpTransportType::Stdio));
        assert!(!needs_sign_in(&stdio, true, false, None, NOW));
    }

    #[test]
    #[serial]
    fn a_target_shows_the_vault_placeholder_never_the_secret() {
        const SECRET: &str = "s3cr3t-value";
        let guard = TestConfigDirGuard::new("mcp-overview-target");
        fs::write(
            guard.path.join("mcp.json"),
            r#"{"mcpServers":{"db":{"command":"db-mcp","args":["--token","{{DB_TOKEN}}"]}}}"#,
        )
        .unwrap();
        let mut spec = server(McpTransportType::Stdio);
        spec.url = None;
        spec.command = Some("db-mcp".to_string());
        spec.args = Some(vec!["--token".to_string(), SECRET.to_string()]);
        let app = AppState {
            mcp_config: Some(McpServersConfig {
                mcp_servers: IndexMap::from([("db".to_string(), spec)]),
                ..McpServersConfig::default()
            }),
            ..AppState::test_default()
        };
        let ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);

        let rows = ctx.mcp_overview();

        assert_eq!(
            rows[0].target.as_deref(),
            Some("db-mcp --token {{DB_TOKEN}}")
        );
    }

    #[test]
    #[serial]
    fn a_server_left_out_for_missing_secrets_shows_its_written_kind_and_command() {
        let guard = TestConfigDirGuard::new("mcp-overview-blocked");
        fs::write(
            guard.path.join("mcp.json"),
            r#"{"mcpServers":{"sqlite":{"type":"stdio","command":"mcp-sqlite","args":["--db","{{SQLITE_DB_PATH}}"]}}}"#,
        )
        .unwrap();
        let app = AppState {
            mcp_config: Some(McpServersConfig {
                blocked: BTreeMap::from([(
                    "sqlite".to_string(),
                    vec!["SQLITE_DB_PATH".to_string()],
                )]),
                ..McpServersConfig::default()
            }),
            ..AppState::test_default()
        };
        let ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);

        let rows = ctx.mcp_overview();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "sqlite");
        assert!(!rows[0].restart_needed);
        assert_eq!(rows[0].transport, Some("stdio"));
        assert_eq!(
            rows[0].target.as_deref(),
            Some("mcp-sqlite --db {{SQLITE_DB_PATH}}")
        );
    }

    #[test]
    #[serial]
    fn a_server_written_after_startup_is_listed_as_needing_a_restart() {
        let guard = TestConfigDirGuard::new("mcp-overview-written");
        fs::write(
            guard.path.join("mcp.json"),
            r#"{"mcpServers":{"alpha":{"type":"stdio","command":"echo"},"beta":{"type":"http","url":"https://beta.example.com"}}}"#,
        )
        .unwrap();
        let mut alpha = server(McpTransportType::Stdio);
        alpha.url = None;
        alpha.command = Some("echo".to_string());
        let loaded = AppState {
            mcp_config: Some(McpServersConfig {
                mcp_servers: IndexMap::from([("alpha".to_string(), alpha)]),
                ..McpServersConfig::default()
            }),
            ..AppState::test_default()
        };
        let ctx = RequestContext::new(Arc::new(loaded), WorkingMode::Repl);

        let rows = ctx.mcp_overview();

        assert_eq!(rows.len(), 2);
        assert!(!rows[0].restart_needed);
        assert_eq!(rows[1].name, "beta");
        assert!(rows[1].restart_needed);
        assert!(!rows[1].running);
        assert_eq!(rows[1].transport, Some("http"));
        assert_eq!(rows[1].target.as_deref(), Some("https://beta.example.com"));
    }

    #[test]
    #[serial]
    fn with_no_servers_loaded_the_written_ones_need_a_restart() {
        let guard = TestConfigDirGuard::new("mcp-overview-none-loaded");
        fs::write(
            guard.path.join("mcp.json"),
            r#"{"mcpServers":{"alpha":{"type":"stdio","command":"echo","args":["hi"]}}}"#,
        )
        .unwrap();
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);

        let rows = ctx.mcp_overview();

        assert_eq!(rows.len(), 1);
        assert!(rows[0].restart_needed);
        assert_eq!(rows[0].target.as_deref(), Some("echo hi"));
    }

    #[test]
    #[serial]
    fn an_entry_a_restart_would_reject_is_not_listed() {
        let guard = TestConfigDirGuard::new("mcp-overview-invalid");
        fs::write(
            guard.path.join("mcp.json"),
            r#"{"mcpServers":{"nocmd":{"type":"stdio"},"untyped":{"command":"echo"},"ok":{"type":"stdio","command":"echo","allowedTools":[]}}}"#,
        )
        .unwrap();
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);

        let names: Vec<String> = ctx.mcp_overview().into_iter().map(|row| row.name).collect();

        assert_eq!(names, ["ok"]);
    }

    #[test]
    #[serial]
    fn a_workspace_entry_without_a_user_mcp_json_is_not_listed() {
        let guard = TestConfigDirGuard::new("mcp-overview-ws-only");
        fs::write(
            guard
                .workspace_root()
                .join(WORKSPACE_COYOTE_DIR_NAME)
                .join("mcp.json"),
            r#"{"mcpServers":{"ws":{"type":"stdio","command":"echo"}}}"#,
        )
        .unwrap();
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);

        assert!(ctx.mcp_overview().is_empty());
    }

    #[test]
    #[serial]
    fn a_workspace_entry_beside_a_user_mcp_json_needs_a_restart() {
        let guard = TestConfigDirGuard::new("mcp-overview-ws-and-user");
        fs::write(guard.path.join("mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        fs::write(
            guard
                .workspace_root()
                .join(WORKSPACE_COYOTE_DIR_NAME)
                .join("mcp.json"),
            r#"{"mcpServers":{"ws":{"type":"stdio","command":"echo"}}}"#,
        )
        .unwrap();
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);

        let rows = ctx.mcp_overview();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].name, "ws");
        assert!(rows[0].restart_needed);
    }
}
