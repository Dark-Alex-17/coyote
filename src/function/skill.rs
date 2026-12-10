use super::{FunctionDeclaration, JsonSchema};
use crate::config::{
    Agent, RequestContext, Skill, SkillPolicy, paths, skill_instructions_block,
    skill_unloaded_block,
};
use crate::utils::muted_warning_text;

use anyhow::{Result, bail};
use indexmap::IndexMap;
use log::warn;
use serde_json::{Value, json};

pub const SKILL_FUNCTION_PREFIX: &str = "skill__";

pub fn skill_function_declarations() -> Vec<FunctionDeclaration> {
    vec![
        FunctionDeclaration {
            name: format!("{SKILL_FUNCTION_PREFIX}list"),
            description:
                "List skills available in this context. Call this early in any non-trivial task to \
                 discover specialized skills that may apply to the work before deciding on an \
                 approach. Returns each skill's name, description, what tools and MCP servers it \
                 grants on load, and whether it is currently loaded. Pair with `skill__load` to \
                 activate the skills you choose."
                    .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::new()),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{SKILL_FUNCTION_PREFIX}load"),
            description:
                "Load a skill module into the current context after confirming via `skill__list` \
                 that it applies to the task at hand. The result carries the skill's \
                 instructions; follow them for the rest of the task. Any tools or MCP servers \
                 the skill grants become callable once it is loaded. Loading a skill that is \
                 already loaded returns a short notice, as its instructions are already in \
                 the conversation. Call `skill__unload` when the skill's work is complete."
                    .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "name".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some("Name of the skill to load.".into()),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["name".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{SKILL_FUNCTION_PREFIX}unload"),
            description:
                "Unload a previously loaded skill. Its instructions stop applying and the tools \
                 and MCP servers it grants are no longer callable; the earlier load result \
                 stays in the conversation. Call this when the skill's work is complete."
                    .to_string(),
            parameters: JsonSchema {
                type_value: Some("object".to_string()),
                properties: Some(IndexMap::from([(
                    "name".to_string(),
                    JsonSchema {
                        type_value: Some("string".to_string()),
                        description: Some("Name of the skill to unload.".into()),
                        ..Default::default()
                    },
                )])),
                required: Some(vec!["name".to_string()]),
                ..Default::default()
            },
            agent: false,
        },
    ]
}

pub async fn handle_skill_tool(
    ctx: &mut RequestContext,
    cmd_name: &str,
    args: &Value,
) -> Result<Value> {
    let action = cmd_name
        .strip_prefix(SKILL_FUNCTION_PREFIX)
        .unwrap_or(cmd_name);

    if ctx.agent.as_ref().is_some_and(Agent::is_builtin) {
        return Ok(json!({
            "status": "error",
            "message": "Skill tools are never available to a built-in agent.",
        }));
    }

    let policy = SkillPolicy::effective(
        &ctx.app.config,
        ctx.role.as_ref(),
        ctx.agent.as_ref(),
        ctx.session.as_ref(),
    )?;

    if !policy.skills_enabled {
        return Ok(json!({
            "error": "Skills are disabled in this context"
        }));
    }

    match action {
        "list" => handle_list(ctx, &policy),
        "load" => handle_load(ctx, args, &policy).await,
        "unload" => handle_unload(ctx, args).await,
        _ => bail!("Unknown skill action: {action}"),
    }
}

fn handle_list(ctx: &RequestContext, policy: &SkillPolicy) -> Result<Value> {
    let visible_names: Vec<String> = match ctx.app.config.visible_skills.as_deref() {
        Some(list) => list.to_vec(),
        None => paths::list_skills(),
    };

    let mut entries = Vec::new();
    for name in visible_names {
        if !policy.compatible_enabled.contains(&name) {
            continue;
        }

        let skill = match Skill::load(&name) {
            Ok(s) => s,
            Err(e) => {
                warn!("Failed to load skill '{name}' for listing: {e}");
                continue;
            }
        };

        entries.push(json!({
            "name": skill.name(),
            "description": skill.description(),
            "grants_tools": skill.enabled_tools().unwrap_or_default(),
            "grants_mcp_servers": skill.enabled_mcp_servers().unwrap_or_default(),
            "loaded": ctx.skill_registry.is_loaded(skill.name()),
        }));
    }

    Ok(json!({"skills": entries}))
}

async fn handle_load(
    ctx: &mut RequestContext,
    args: &Value,
    policy: &SkillPolicy,
) -> Result<Value> {
    let name = match args.get("name").and_then(Value::as_str) {
        Some(n) if !n.is_empty() => n,
        _ => return Ok(json!({"error": "name is required"})),
    };

    if !policy.allows(name) {
        return Ok(json!({
            "error": format!("Skill '{name}' is not enabled in this context")
        }));
    }

    if ctx.skill_registry.is_loaded(name) {
        // Loaded outside a tool call and not yet delivered: this result is
        // where its instructions reach the model. An llm node already has
        // them in its system prompt.
        let undelivered = match ctx.session.as_mut() {
            Some(session) if !ctx.in_graph_llm_node => session.take_skill_instructions(name),
            _ => None,
        };
        if let Some(instructions) = undelivered {
            return Ok(json!({
                "status": "ok",
                "loaded": name,
                "instructions": instructions,
            }));
        }
        return Ok(json!({
            "status": "ok",
            "loaded": name,
            "message": format!(
                "Skill '{name}' is already loaded; its instructions are earlier in this conversation and still apply"
            )
        }));
    }

    let skill = match Skill::load(name) {
        Ok(s) => s,
        Err(e) => {
            return Ok(json!({
                "error": format!("Failed to load skill '{name}': {e}")
            }));
        }
    };

    let function_calling_on = ctx.app.config.function_calling_support;
    let mcp_on = ctx.app.config.mcp_server_support;

    let tools_declared = skill
        .enabled_tools()
        .map(|v| !v.is_empty())
        .unwrap_or(false);
    let mcps_declared = skill
        .enabled_mcp_servers()
        .map(|v| !v.is_empty())
        .unwrap_or(false);

    if tools_declared && !function_calling_on {
        return Ok(json!({
            "error": format!(
                "Skill '{name}' requires function calling, which is disabled in this context"
            )
        }));
    }
    if mcps_declared && !mcp_on {
        return Ok(json!({
            "error": format!(
                "Skill '{name}' requires MCP servers, which are disabled in this context"
            )
        }));
    }

    let warnings = ctx
        .agent_tool_gate(&ctx.app.config)
        .map(|gate| gate.warnings(&skill))
        .unwrap_or_default();
    let instructions = skill_instructions_block(&skill);
    if let Err(e) = ctx.skill_registry.insert(skill) {
        return Ok(json!({"error": e.to_string()}));
    }

    if let Err(e) = ctx.refresh_tool_scope(ctx.work_abort()).await {
        if let Err(unload_err) = ctx.skill_registry.unload(name) {
            warn!("Failed to unload skill '{name}' during error recovery: {unload_err}");
        }

        return Ok(json!({
            "error": format!("Loaded skill '{name}' but failed to refresh tool scope: {e}")
        }));
    }
    ctx.sync_session_loaded_skills();

    report_withheld_tools(&warnings, ctx.current_depth == 0);
    let mut result = json!({
        "status": "ok",
        "loaded": name,
        "instructions": instructions,
    });
    if !warnings.is_empty() {
        result["message"] = json!(format!(
            "Skill '{name}' loaded, but some of the tools it grants are not enabled for this agent and are not available; do not call them"
        ));
        result["warnings"] = json!(warnings);
    }
    Ok(result)
}

pub(crate) fn report_withheld_tools(warnings: &[String], to_stderr: bool) {
    for warning in warnings {
        warn!("{warning}");
        if to_stderr {
            eprintln!("{}", muted_warning_text(warning));
        }
    }
}

async fn handle_unload(ctx: &mut RequestContext, args: &Value) -> Result<Value> {
    let name = match args.get("name").and_then(Value::as_str) {
        Some(n) if !n.is_empty() => n,
        _ => return Ok(json!({"error": "name is required"})),
    };

    if let Err(e) = paths::validate_skill_name(name) {
        return Ok(json!({"error": e.to_string()}));
    }

    let skill = match ctx.skill_registry.unload(name) {
        Ok(s) => s,
        Err(e) => return Ok(json!({"error": e.to_string()})),
    };

    if let Err(e) = ctx.refresh_tool_scope(ctx.work_abort()).await {
        if let Err(insert_err) = ctx.skill_registry.insert(skill) {
            warn!("Failed to restore skill '{name}' after unload recovery: {insert_err}");
        }

        return Ok(json!({
            "error": format!(
                "Unloaded skill '{name}' but failed to refresh tool scope; restored: {e}"
            )
        }));
    }
    ctx.sync_session_loaded_skills();

    Ok(json!({
        "status": "ok",
        "unloaded": name,
        "message": skill_unloaded_block(name),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AgentConfig, AppState, WorkingMode};
    use std::sync::Arc;

    #[test]
    fn declarations_have_three_entries() {
        let decls = skill_function_declarations();
        assert_eq!(decls.len(), 3);
    }

    #[test]
    fn declaration_names_use_skill_prefix() {
        let decls = skill_function_declarations();

        let names: Vec<&str> = decls.iter().map(|d| d.name.as_str()).collect();

        assert!(names.contains(&"skill__list"));
        assert!(names.contains(&"skill__load"));
        assert!(names.contains(&"skill__unload"));
    }

    #[test]
    fn load_and_unload_require_name_parameter() {
        let decls = skill_function_declarations();
        for action in ["load", "unload"] {
            let decl = decls
                .iter()
                .find(|d| d.name == format!("skill__{action}"))
                .expect("missing declaration");

            let required = decl
                .parameters
                .required
                .as_ref()
                .expect("required field missing");

            assert!(required.contains(&"name".to_string()));
        }
    }

    #[test]
    fn list_has_no_required_parameters() {
        let decls = skill_function_declarations();
        let list_decl = decls
            .iter()
            .find(|d| d.name == "skill__list")
            .expect("skill__list missing");

        let required = list_decl
            .parameters
            .required
            .as_ref()
            .map(|v| v.is_empty())
            .unwrap_or(true);

        assert!(required, "skill__list should have no required parameters");
    }

    #[test]
    fn handle_skill_tool_refuses_a_builtin_agent_before_dispatch() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "envoy".into(),
            skills_enabled: Some(true),
            ..Default::default()
        }));
        assert!(ctx.agent.as_ref().unwrap().is_builtin());

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        for action in ["list", "load", "unload", "nosuch"] {
            let result = runtime
                .block_on(handle_skill_tool(
                    &mut ctx,
                    &format!("{SKILL_FUNCTION_PREFIX}{action}"),
                    &json!({"name": "code-review"}),
                ))
                .unwrap();
            assert_eq!(result["status"], "error", "{action}: {result}");
            assert_eq!(
                result["message"], "Skill tools are never available to a built-in agent.",
                "{action}: {result}"
            );
        }
    }

    /// Both refreshes run under the ctx's work signal, never a fresh one: in
    /// a background child the spinner carries no SIGINT listener, so a
    /// signal nobody sets would leave a hung MCP initialize unreachable by
    /// `agent__cancel` and the idle-prompt Ctrl-C alike. The spinner consults
    /// the signal only when stdout is a terminal; headless runs (`-e`, ACP,
    /// non-TTY parents) are bounded by the MCP initialize bound instead.
    /// Pinned by source scrape because the refresh sits behind a live MCP
    /// acquisition.
    #[test]
    fn both_tool_scope_refreshes_run_under_the_ctx_work_signal() {
        let source = include_str!("skill.rs").replace("\r\n", "\n");
        let production = &source[..source.find("\n#[cfg(test)]\nmod tests").unwrap()];
        assert_eq!(production.matches("refresh_tool_scope(").count(), 2);
        assert_eq!(
            production
                .matches("ctx.refresh_tool_scope(ctx.work_abort())")
                .count(),
            2
        );
        assert!(!production.contains("create_abort_signal"));
    }
}
