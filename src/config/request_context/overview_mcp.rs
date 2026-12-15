//! What the MCP servers pop-up lists, read from the context.

use super::{RequestContext, configured_mcp_server_ids};
use crate::config::RoleLike;
use crate::mcp::{McpServerFeatures, McpTransportType, oauth};
use anyhow::{Context, Result, bail};
use chrono::Utc;

/// A configured MCP server as the context sees it now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct McpServerRow {
    pub(crate) name: String,
    pub(crate) enabled_here: bool,
    /// `None` for a server left out for missing secrets, whose entry is
    /// not loaded.
    pub(crate) transport: Option<&'static str>,
    /// The command line of a stdio server, or the URL of a remote one.
    pub(crate) target: Option<String>,
    pub(crate) running: bool,
    /// Tools the running server lists; `None` when it is not running or
    /// the listing failed.
    pub(crate) tool_count: Option<usize>,
    pub(crate) missing_secrets: Vec<String>,
    pub(crate) needs_sign_in: bool,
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
    /// Callable; the first pattern each filter layer matched it with, by
    /// layer label, empty when the server is not filtered.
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

/// No token saved, or one that has expired with nothing to refresh it.
fn needs_sign_in(server: &str) -> bool {
    oauth::saved_mcp_token(server).is_none_or(|token| {
        token.expires_at <= Utc::now().timestamp() && token.refresh_token.is_none()
    })
}

impl RequestContext {
    /// Every configured server, loaded or left out for missing secrets,
    /// by name. A running server is asked for its tools; a saved sign-in
    /// is read as it is on disk, never refreshed.
    pub(crate) async fn mcp_overview(&self) -> Vec<McpServerRow> {
        let Some(mcp_config) = &self.app.mcp_config else {
            return Vec::new();
        };
        let mut names = configured_mcp_server_ids(mcp_config);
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
        let mut rows = Vec::with_capacity(names.len());
        for name in names {
            let enabled_here = skill_mcps.contains(name.as_str())
                || enabled.as_ref().is_some_and(|list| {
                    list.iter().any(|s| s.trim() == "all") || self.mcp_list_covers(list, &name)
                });
            let spec = mcp_config.mcp_servers.get(&name);
            let target = spec.and_then(|spec| {
                if spec.is_remote() {
                    spec.url.clone()
                } else {
                    let args = spec.args.iter().flatten().map(String::as_str);
                    let words: Vec<&str> =
                        spec.command.as_deref().into_iter().chain(args).collect();
                    Some(words.join(" "))
                }
            });
            let handle = self.tool_scope.mcp_runtime.servers.get(&name);
            let tool_count = match handle {
                Some(handle) => handle.list_all_tools().await.ok().map(|tools| tools.len()),
                None => None,
            };
            rows.push(McpServerRow {
                enabled_here,
                transport: spec.map(|spec| transport_label(&spec.transport_type)),
                target,
                running: handle.is_some(),
                tool_count,
                missing_secrets: mcp_config.blocked.get(&name).cloned().unwrap_or_default(),
                needs_sign_in: spec.is_some_and(|spec| spec.is_remote()) && needs_sign_in(&name),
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
