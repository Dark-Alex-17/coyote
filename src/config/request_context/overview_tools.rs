//! What the tools pop-up lists, read from the context.

use super::RequestContext;
use anyhow::Result;
use std::collections::HashSet;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ToolSource {
    /// An alias in `mapping_tools`, with the tools it lists that `.tool`
    /// can toggle.
    Alias(Vec<String>),
    BuiltIn,
    /// A tool the running MCP server of this name serves.
    Mcp(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolRow {
    pub(crate) name: String,
    pub(crate) source: ToolSource,
    /// Whether the next request declares it; an alias is on when every
    /// tool it lists is.
    pub(crate) enabled: bool,
    /// The first line of the tool's description.
    pub(crate) description: String,
    /// The alias that turns the tool on, when the write layer's list does
    /// not name the tool itself.
    pub(crate) via_alias: Option<String>,
    /// What `.tool disable` answers for a tool turned on only through an
    /// alias.
    pub(crate) alias_refusal: Option<String>,
}

impl RequestContext {
    /// The aliases, then the built-in tools `.tool` can toggle, on or off
    /// as `.info tools` reports them.
    pub(crate) fn tools_overview(&self) -> Result<Vec<ToolRow>> {
        let selected: HashSet<String> = self
            .next_request_tools()?
            .unwrap_or_default()
            .into_iter()
            .map(|function| function.name)
            .collect();
        let mut pool = self.concrete_tool_names();
        pool.sort_unstable();
        pool.dedup();
        let list = self.layer_enabled_tools().unwrap_or_default();

        let mut rows = Vec::new();
        for (alias, values) in &self.app.config.mapping_tools {
            if pool.contains(alias) {
                continue;
            }
            let tools: Vec<String> = values
                .split(',')
                .map(str::trim)
                .filter(|tool| pool.iter().any(|name| name == tool))
                .map(str::to_string)
                .collect();
            if tools.is_empty() {
                continue;
            }
            rows.push(ToolRow {
                name: alias.clone(),
                enabled: tools.iter().all(|tool| selected.contains(tool)),
                source: ToolSource::Alias(tools),
                description: String::new(),
                via_alias: None,
                alias_refusal: None,
            });
        }
        for name in pool {
            let alias_refusal = self.tool_alias_refusal(&list, &name);
            rows.push(ToolRow {
                enabled: selected.contains(&name),
                source: ToolSource::BuiltIn,
                description: self.tool_description(&name),
                via_alias: alias_refusal
                    .is_some()
                    .then(|| self.covering_alias(&list, &name))
                    .flatten(),
                alias_refusal,
                name,
            });
        }
        Ok(rows)
    }

    /// Where `.tool enable` and `.tool disable` write, named for the user.
    pub(crate) fn tools_scope_label(&self) -> String {
        let name = if let Some(session) = &self.session {
            Some(session.name())
        } else if let Some(agent) = &self.agent {
            Some(agent.name())
        } else {
            self.role.as_ref().map(|role| role.name())
        };
        let layer = self.write_layer_label();
        match name {
            Some(name) => format!("{layer} '{name}'"),
            None => layer.to_string(),
        }
    }

    fn tool_description(&self, name: &str) -> String {
        self.tool_scope
            .functions
            .find(name)
            .or_else(|| {
                self.agent
                    .as_ref()
                    .and_then(|agent| agent.functions().find(name))
            })
            .and_then(|function| function.description.lines().next())
            .unwrap_or_default()
            .trim()
            .to_string()
    }

    /// The first alias in `list` that lists `name`.
    fn covering_alias(&self, list: &[String], name: &str) -> Option<String> {
        list.iter().map(|item| item.trim()).find_map(|item| {
            let values = self.app.config.mapping_tools.get(item)?;
            values
                .split(',')
                .any(|value| value.trim() == name)
                .then(|| item.to_string())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppConfig, AppState, Role, RoleLike, WorkingMode};
    use crate::function::FunctionDeclaration;
    use indexmap::IndexMap;
    use std::sync::Arc;

    fn declaration(name: &str, description: &str) -> FunctionDeclaration {
        FunctionDeclaration {
            name: name.to_string(),
            description: description.to_string(),
            parameters: Default::default(),
            agent: false,
        }
    }

    fn ctx(enabled: &[&str]) -> RequestContext {
        let mapping_tools: IndexMap<String, String> = [
            ("fs", "fs_read,fs_write,fs_ls"),
            ("web", "web_search,missing"),
            ("ghost", "not_declared"),
        ]
        .into_iter()
        .map(|(alias, tools)| (alias.to_string(), tools.to_string()))
        .collect();
        let app = AppState {
            config: Arc::new(AppConfig {
                mapping_tools,
                ..AppConfig::default()
            }),
            ..AppState::test_default()
        };
        let mut ctx = RequestContext::new(Arc::new(app), WorkingMode::Repl);
        for (name, about) in [
            ("fs_write", "Write a file\nwith more detail"),
            ("fs_read", "Read a file from disk"),
            ("fs_ls", ""),
            ("web_search", "Search the web"),
            ("execute_command", "Run a shell command"),
        ] {
            ctx.tool_scope
                .functions
                .append_declaration(declaration(name, about));
        }
        let mut role = Role::new("coder", "p");
        role.set_enabled_tools(Some(enabled.iter().map(|s| s.to_string()).collect()));
        ctx.role = Some(role);
        ctx
    }

    fn row<'a>(rows: &'a [ToolRow], name: &str) -> &'a ToolRow {
        rows.iter().find(|row| row.name == name).unwrap()
    }

    #[test]
    fn aliases_come_first_then_the_built_in_tools_by_name() {
        let rows = ctx(&["fs"]).tools_overview().unwrap();
        let names: Vec<&str> = rows.iter().map(|row| row.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "fs",
                "web",
                "execute_command",
                "fs_ls",
                "fs_read",
                "fs_write",
                "web_search"
            ]
        );
        assert_eq!(
            row(&rows, "web").source,
            ToolSource::Alias(vec!["web_search".to_string()])
        );
        assert_eq!(row(&rows, "fs_write").description, "Write a file");
    }

    #[test]
    fn a_tool_on_only_through_an_alias_carries_the_toggle_refusal() {
        let mut ctx = ctx(&["fs", "web_search"]);
        let rows = ctx.tools_overview().unwrap();
        let fs_read = row(&rows, "fs_read");
        assert!(fs_read.enabled);
        assert_eq!(fs_read.via_alias.as_deref(), Some("fs"));
        let refusal = ctx.toggle_tool_message("disable", "fs_read").unwrap_err();
        assert_eq!(fs_read.alias_refusal, Some(refusal.to_string()));

        let named = row(&rows, "web_search");
        assert!(named.enabled);
        assert_eq!((&named.via_alias, &named.alias_refusal), (&None, &None));
        assert!(!row(&rows, "execute_command").enabled);
        assert!(row(&rows, "fs").enabled);
        assert!(row(&rows, "web").enabled);
    }

    #[test]
    fn on_and_off_agree_with_the_next_request() {
        let ctx = ctx(&["fs_read", "execute_command"]);
        let declared = ctx.tools_info().unwrap();
        for row in ctx.tools_overview().unwrap() {
            if row.source == ToolSource::BuiltIn {
                let listed = declared.lines().any(|line| line.trim() == row.name);
                assert_eq!(row.enabled, listed, "{}", row.name);
            }
        }
        assert!(!row(&ctx.tools_overview().unwrap(), "fs").enabled);
    }

    #[test]
    fn the_scope_names_the_layer_and_what_it_is_called() {
        let mut ctx = ctx(&[]);
        assert_eq!(ctx.tools_scope_label(), "role 'coder'");
        ctx.role = None;
        assert_eq!(ctx.tools_scope_label(), "global, in-memory");
    }
}
