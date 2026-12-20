use super::*;

use crate::hooks::{HooksMap, RagSyncHooks};
use crate::{
    client::Model,
    config::memory,
    function::{
        FunctionDeclaration, Functions, ToolAgent, ToolIo,
        jobs::{DEFAULT_MAX_CONCURRENT_JOBS, JOB_FUNCTION_PREFIX},
        run_llm_function,
    },
    graph, rag,
};

use super::rag_cache::RagKey;
use crate::config::builtin_manifest;
use crate::config::conflict::{self, InstallMode, StickyMode};
use crate::config::paths;
use crate::config::prompts::{
    DEFAULT_JOB_INSTRUCTIONS, DEFAULT_SPAWN_INSTRUCTIONS, DEFAULT_TEAMMATE_INSTRUCTIONS,
    DEFAULT_TODO_INSTRUCTIONS, DEFAULT_USER_INTERACTION_INSTRUCTIONS,
};
use crate::config::reserved_agents::{ENVOY_AGENT_NAME, ReservedAgentFilter};
use crate::config::{
    BuiltinAgentUnavailable, RESERVED_AGENT_NAMES, UnavailableReason, builtin_agent_description,
    builtin_agent_dir, builtin_agent_unavailable_reason, builtin_default_description,
    reserved_agent,
};
use crate::function::agents::TEAMMATE_ROSTER_HEADING;
use crate::function::write_file_atomic;
use crate::graph::session_turn::chat_tool_pool;
use crate::graph::types::{RagNode, SessionBlock};
use crate::graph::{Graph, GraphParser, NodeType};
use crate::mcp::McpServerFeatures;
use crate::prompt::{
    NeedsHuman, Prompter, Reach, can_ask, confirm, require_human, required_sensitive_input,
};
use crate::rag::{RagInitConfig, RagInitRun};
use crate::turn::SilentSink;
use crate::vault::SECRET_RE;
use anyhow::{Context, Result};
use fancy_regex::Captures;
use rust_embed::Embed;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;
use std::{env, path::Path};

const DEFAULT_AGENT_NAME: &str = "rag";

const AGENT_DEFINITION_FILES: [&str; 6] = [
    "config.yaml",
    "graph.yaml",
    "tools.sh",
    "tools.py",
    "tools.ts",
    "tools.js",
];

pub type AgentVariables = IndexMap<String, String>;

#[derive(Embed)]
#[folder = "assets/agents/"]
#[exclude = "**/__pycache__/*"]
struct AgentAssets;

/// Splits an embedded asset path of the form `<agent>/hooks/<file>` into
/// its agent and hook-file names. Only direct children of `hooks/` count:
/// they are the only shape the builtin manifest tracks.
fn parse_direct_hook_path(path: &str) -> Option<(&str, &str)> {
    let (agent, rest) = path.split_once('/')?;
    let hook = direct_hook_name(rest)?;
    Some((agent, hook))
}

fn direct_hook_name(rest: &str) -> Option<&str> {
    let name = rest.strip_prefix("hooks/")?;
    (!name.is_empty() && !name.contains('/')).then_some(name)
}

fn bundled_agent_assets() -> Result<Vec<(String, Vec<u8>)>> {
    AgentAssets::iter()
        .map(|file| {
            let embedded = AgentAssets::get(&file)
                .ok_or_else(|| anyhow!("Failed to load embedded agent file: {}", file.as_ref()))?;
            Ok((file.as_ref().to_string(), embedded.data.into_owned()))
        })
        .collect()
}

/// Drops every file whose top-level segment is a reserved agent name (both
/// `<agent>/<rest>` and a bare `<agent>` entry), warning once per canonical
/// name. The built-in never lives at `agents/<name>`, so no installer may
/// create or touch that path.
fn drop_reserved_agent_files(
    files: impl IntoIterator<Item = (String, Vec<u8>)>,
) -> Vec<(String, Vec<u8>)> {
    let mut reserved_agents = ReservedAgentFilter::new();
    files
        .into_iter()
        .filter(|(file, _)| {
            let agent = file.split_once('/').map_or(file.as_str(), |(a, _)| a);
            reserved_agents.admits(agent, |canonical| {
                warn!(
                    "Ignoring bundled agent file {file}: the agent name '{agent}' is \
                     reserved for the built-in agent '{canonical}'"
                );
            })
        })
        .collect()
}

/// Installs one bundled agent's hook scripts under `<agent>/hooks/` and
/// reconciles that directory through its builtin manifest, mirroring the
/// role-side hook installer.
pub(crate) fn install_and_reconcile_agent_hooks(
    agent: &str,
    shipped: &[(String, String)],
    mode: InstallMode,
    sticky: &mut StickyMode,
    prompter: &dyn Prompter,
) -> Result<()> {
    let dir = paths::agents_data_dir().join(agent).join("hooks");
    let mut written = BTreeSet::new();
    for (name, content) in shipped {
        let path = dir.join(name);
        if path.exists()
            && !conflict::should_replace_existing(&path, content, "agents", mode, sticky, prompter)?
        {
            debug!(
                "Agent hook file already exists, skipping: {}",
                path.display()
            );
            continue;
        }
        ensure_parent_exists(&path)?;
        info!("Creating agent hook file: {}", path.display());
        write_file_atomic(&path, content, None)?;
        set_executable_bit_if_script(&path)?;
        written.insert(name.clone());
    }

    let names: BTreeSet<String> = shipped.iter().map(|(name, _)| name.clone()).collect();
    // Reconciliation is best-effort housekeeping: a failure here must not
    // abort the install, matching the role-side policy.
    if let Err(err) = builtin_manifest::reconcile_builtin_dir(&dir, &names, &written) {
        warn!("Failed to reconcile builtin hooks for agent '{agent}': {err}");
    }
    Ok(())
}

/// Installs the `<agent>/hooks/*` files of every bundled agent and
/// reconciles each hooks directory, including those of hookless agents.
fn install_agent_hook_files(
    files: impl IntoIterator<Item = (String, Vec<u8>)>,
    mode: InstallMode,
    sticky: &mut StickyMode,
    prompter: &dyn Prompter,
) -> Result<()> {
    let mut shipped: BTreeMap<String, Vec<(String, String)>> = BTreeMap::new();
    for (file, data) in drop_reserved_agent_files(files) {
        let Some((agent, rest)) = file.split_once('/') else {
            continue;
        };
        let hooks = shipped.entry(agent.to_string()).or_default();
        let Some(hook) = direct_hook_name(rest) else {
            continue;
        };
        let content =
            std::str::from_utf8(&data).expect("bundled agent hook asset is not valid UTF-8");
        hooks.push((hook.to_string(), content.to_string()));
    }

    for (agent, files) in &shipped {
        install_and_reconcile_agent_hooks(agent, files, mode, sticky, prompter)?;
    }

    Ok(())
}

/// An agent the embed stopped bundling is never visited by the per-agent
/// reconcile loop, so its installed hooks and manifest would orphan forever.
/// Any agent directory that carries a builtin hooks manifest but is absent
/// from the current embed gets its manifest-owned hooks removed, each
/// deletion logged individually by the reconcile. Only the installer writes
/// manifests, but a manual copy of a builtin agent directory carries the
/// hidden manifest along: files it lists are treated as installer-owned and
/// swept, while files absent from the manifest always survive.
/// Best-effort: a failure here must not abort the install.
fn sweep_removed_agent_hooks(bundled_files: &HashMap<String, HashSet<String>>) {
    let entries = match read_dir(paths::agents_data_dir()) {
        Ok(entries) => entries,
        Err(err) => {
            warn!("Failed to scan agents dir for removed-agent hooks: {err}");
            return;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if bundled_files.contains_key(name) {
            continue;
        }
        // A symlinked agent dir is user-arranged: never follow it into a
        // hooks tree that lives somewhere else.
        if !entry
            .path()
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.is_dir())
        {
            continue;
        }
        let hooks_dir = entry.path().join("hooks");
        if !hooks_dir
            .join(builtin_manifest::BUILTIN_MANIFEST_FILE)
            .is_file()
        {
            continue;
        }
        info!(
            "Removing hooks shipped by removed built-in agent '{name}' in {}",
            hooks_dir.display()
        );
        if let Err(err) =
            builtin_manifest::reconcile_builtin_dir(&hooks_dir, &BTreeSet::new(), &BTreeSet::new())
        {
            warn!("Failed to reconcile builtin hooks for removed agent '{name}': {err}");
            continue;
        }
        // remove_dir only succeeds on an empty directory, so a user file
        // left behind keeps the directory in place.
        let _ = fs::remove_dir(&hooks_dir);
    }
}

/// Installs bundled agent files (`<agent>/<rest>` paths) under the agents
/// data dir and reconciles stale definition files and hook manifests for
/// every agent in the bundle.
fn install_agent_files(
    files: impl IntoIterator<Item = (String, Vec<u8>)>,
    mode: InstallMode,
    prompter: &dyn Prompter,
) -> Result<()> {
    let mut sticky = StickyMode::None;
    let mut written_hooks: HashMap<String, BTreeSet<String>> = HashMap::new();
    let mut bundled_files: HashMap<String, HashSet<String>> = HashMap::new();
    for (file, data) in drop_reserved_agent_files(files) {
        debug!("Processing agent file: {file}");

        if let Some((agent, rest)) = file.split_once('/') {
            bundled_files
                .entry(agent.to_string())
                .or_default()
                .insert(rest.to_string());
        }

        let content = std::str::from_utf8(&data).expect("bundled agent asset is not valid UTF-8");
        let file_path = paths::agents_data_dir().join(&file);

        if file_path.exists()
            && !conflict::should_replace_existing(
                &file_path,
                content,
                "agents",
                mode,
                &mut sticky,
                prompter,
            )?
        {
            debug!(
                "Agent file already exists, skipping: {}",
                file_path.display()
            );
            continue;
        }

        ensure_parent_exists(&file_path)?;
        info!("Creating agent file: {}", file_path.display());
        let mut agent_file = File::create(&file_path)?;
        agent_file.write_all(content.as_bytes())?;
        set_executable_bit_if_script(&file_path)?;
        if let Some((agent, hook)) = parse_direct_hook_path(&file) {
            written_hooks
                .entry(agent.to_string())
                .or_default()
                .insert(hook.to_string());
        }
    }

    for (agent, files) in &bundled_files {
        for candidate in AGENT_DEFINITION_FILES {
            if files.contains(candidate) {
                continue;
            }
            let stale_path = paths::agents_data_dir().join(agent).join(candidate);
            if stale_path.exists() {
                info!(
                    "Removing stale file no longer shipped by built-in agent '{agent}': {}",
                    stale_path.display()
                );
                if let Err(err) = std::fs::remove_file(&stale_path) {
                    warn!(
                        "Failed to remove stale agent file {}: {err}",
                        stale_path.display()
                    );
                }
            }
        }
    }

    // Hook filenames are open-ended (unlike AGENT_DEFINITION_FILES), so
    // each bundled agent's hooks/ directory reconciles through its
    // builtin manifest: only files the installer previously shipped are
    // removal candidates, and user-created files in the same directory
    // are never touched. Only direct children of hooks/ are tracked;
    // nested shipped files install but are not reconciled.
    for (agent, files) in &bundled_files {
        let shipped: BTreeSet<String> = files
            .iter()
            .filter_map(|rest| direct_hook_name(rest))
            .map(str::to_string)
            .collect();
        let written = written_hooks.remove(agent.as_str()).unwrap_or_default();
        let hooks_dir = paths::agents_data_dir().join(agent).join("hooks");
        if let Err(err) = builtin_manifest::reconcile_builtin_dir(&hooks_dir, &shipped, &written) {
            warn!("Failed to reconcile builtin hooks for agent '{agent}': {err}");
        }
    }

    sweep_removed_agent_hooks(&bundled_files);

    Ok(())
}

#[derive(Debug, Clone)]
pub struct Agent {
    name: String,
    config: AgentConfig,
    shared_variables: AgentVariables,
    session_variables: Option<AgentVariables>,
    shared_dynamic_instructions: Option<String>,
    session_dynamic_instructions: Option<String>,
    instructions_appendix: Option<String>,
    functions: Functions,
    rag: Option<Arc<Rag>>,
    graph_rags: HashMap<String, Arc<Rag>>,
    model: Model,
    vault: GlobalVault,
    is_graph: bool,
    graph_session: Option<Box<SessionBlock>>,
    graph_carries: bool,
    enabled_tools: Option<Vec<String>>,
}

impl Agent {
    pub fn install_builtin_agents(mode: InstallMode, prompter: &dyn Prompter) -> Result<()> {
        info!(
            "Installing built-in agents in {}",
            paths::agents_data_dir().display()
        );
        install_agent_files(bundled_agent_assets()?, mode, prompter)
    }

    pub fn install_builtin_agent_hooks(
        mode: InstallMode,
        sticky: &mut StickyMode,
        prompter: &dyn Prompter,
    ) -> Result<()> {
        install_agent_hook_files(bundled_agent_assets()?, mode, sticky, prompter)
    }

    /// The prompter arrives as an `Arc` because the RAG build runs inside
    /// the owning `rag_cache.load_with` future, which captures by move and
    /// cannot borrow from this frame; a clone of the handle goes in.
    pub async fn init(
        app: &AppConfig,
        app_state: &AppState,
        current_model: &Model,
        info_flag: bool,
        name: &str,
        abort_signal: AbortSignal,
        prompter: Arc<dyn Prompter>,
    ) -> Result<Self> {
        validate_agent_name(name)?;
        let reserved = reserved_agent(name);
        let builtin = reserved.is_some();
        let (name, agent_data_dir, config_path, graph_path) = if let Some(canonical) = reserved {
            let dir = builtin_agent_dir(canonical).ok_or_else(|| BuiltinAgentUnavailable {
                name: canonical.to_string(),
                reason: builtin_agent_unavailable_reason(canonical)
                    .unwrap_or(UnavailableReason::NoSource),
            })?;
            let user_agents_dir = paths::agents_data_dir();
            if dir.starts_with(&user_agents_dir) {
                bail!(
                    "Agent '{canonical}' is built in but its registered dir '{}' is inside \
                         the user agents dir '{}'",
                    dir.display(),
                    user_agents_dir.display()
                );
            }
            let config_path = dir.join(CONFIG_FILE_NAME);
            let graph_path = dir.join(AGENT_GRAPH_FILE_NAME);
            (canonical, dir, config_path, graph_path)
        } else {
            (
                name,
                paths::agent_data_dir(name),
                paths::agent_config_file(name),
                paths::agent_graph_file(name),
            )
        };
        let loaders = app.document_loaders.clone();
        let rag_path = paths::agent_rag_file(name, DEFAULT_AGENT_NAME);
        let mut graph_for_rag: Option<Graph> = None;
        let mut graph_session: Option<Box<SessionBlock>> = None;
        let mut graph_carries = false;
        let mut agent_config = match (config_path.exists(), graph_path.exists()) {
            (true, true) => bail!(
                "Agent '{name}' has both config.yaml and graph.yaml. A graph agent \
                 is defined by graph.yaml alone; a normal agent by config.yaml alone. \
                 Remove one of the two files."
            ),
            (true, false) => AgentConfig::load(&config_path)?,
            (false, true) => {
                let parser = GraphParser::new(&agent_data_dir);
                let graph = parser
                    .load_from_file(&graph_path)
                    .with_context(|| format!("Failed to load graph.yaml for agent '{name}'"))?;
                let config = AgentConfig::from_graph(name, &graph);
                graph_session = graph.session.clone().map(Box::new);
                graph_carries = !graph.carry.is_empty();
                graph_for_rag = Some(graph);
                config
            }
            (false, false) => bail!(
                "Agent '{name}' has neither a config.yaml nor a graph.yaml at '{}'",
                agent_data_dir.display()
            ),
        };
        let mut functions = Functions::init_agent(name, &agent_config.global_tools)?;

        if !builtin {
            agent_config.load_envs(app);
        }

        let model = match agent_config.model_id.as_ref() {
            Some(model_id) => Model::retrieve_model(app, model_id, ModelType::Chat)?,
            None => {
                if agent_config.temperature.is_none() {
                    agent_config.temperature = app.temperature;
                }
                if agent_config.top_p.is_none() {
                    agent_config.top_p = app.top_p;
                }
                current_model.clone()
            }
        };

        let rag_sync_hooks = RagSyncHooks::resolve_for_agent(
            &app.hooks,
            &agent_config.global_hooks,
            &agent_config.hooks,
            name,
        );

        let rag = if builtin {
            None
        } else if rag_path.exists() {
            let key = RagKey::Agent(name.to_string());
            let app_clone = app.clone();
            let vault_clone = app_state.vault.clone();
            let rag_path_clone = rag_path.clone();
            let rag = app_state
                .rag_cache
                .load_with(key, || async move {
                    Rag::load_async(
                        &app_clone,
                        &vault_clone,
                        DEFAULT_AGENT_NAME,
                        &rag_path_clone,
                    )
                    .await
                })
                .await?;
            Some(rag)
        } else if !agent_config.documents.is_empty() && !info_flag {
            let mut ans = false;
            if can_ask(prompter.as_ref()) {
                // The knowledge base is optional, so a run with no human
                // to ask declines it instead of failing. Closing the
                // question still cancels the agent init.
                ans = match confirm(
                    prompter.as_ref(),
                    "The agent has documents attached, init RAG?",
                    true,
                ) {
                    Ok(answer) => answer,
                    Err(e) if NeedsHuman::caused(&e) => {
                        debug!(
                            "Agent '{name}' has documents but no human to ask about RAG; starting without it"
                        );
                        false
                    }
                    Err(e) => return Err(e),
                };
            } else {
                debug!(
                    "Agent '{name}' has documents but no terminal to ask about RAG; starting without it"
                );
            }
            if ans {
                let document_paths =
                    resolve_document_paths(&agent_config.documents, &loaders, &agent_data_dir)?;
                let key = RagKey::Agent(name.to_string());
                let app_clone = app.clone();
                let rag_path_clone = rag_path.clone();
                let abort = abort_signal.clone();
                let sync_hooks = rag_sync_hooks.clone();
                let prompter = Arc::clone(&prompter);
                let rag = app_state
                    .rag_cache
                    .load_with(key, || async move {
                        Rag::init(
                            &app_clone,
                            "rag",
                            &rag_path_clone,
                            &document_paths,
                            true,
                            RagInitRun {
                                abort_signal: abort,
                                sync_hooks,
                                prompter: prompter.as_ref(),
                            },
                        )
                        .await
                    })
                    .await?;
                Some(rag)
            } else {
                None
            }
        } else {
            None
        };

        let graph_rags = match &graph_for_rag {
            Some(graph) => {
                init_graph_rags(
                    app,
                    app_state,
                    name,
                    graph,
                    &agent_data_dir,
                    &loaders,
                    info_flag,
                    abort_signal.clone(),
                    &rag_sync_hooks,
                    &prompter,
                )
                .await?
            }
            None => HashMap::new(),
        };

        if !builtin && agent_config.auto_continue {
            functions.append_todo_functions();
        }

        if !builtin && agent_config.can_spawn_agents {
            functions.append_supervisor_functions();
        }

        if !builtin
            && app.function_calling_support
            && agent_config
                .max_concurrent_jobs
                .or(app.max_concurrent_jobs)
                .unwrap_or(DEFAULT_MAX_CONCURRENT_JOBS)
                > 0
        {
            functions.append_job_functions();
        }
        // A built-in agent is fed peer-controlled text, so it never gets the
        // mesh tools or the teammate channel, however the top level is set up.
        if !builtin && mesh_tools_available(app, &app_state.mesh) {
            functions.append_mesh_functions();
        }

        if !builtin {
            functions.append_teammate_functions();
        }
        functions.append_user_interaction_functions();
        if name == ENVOY_AGENT_NAME {
            functions.append_envoy_refuse_function();
        }

        if !builtin
            && app.function_calling_support
            && app.skills_enabled
            && !matches!(agent_config.skills_enabled, Some(false))
        {
            functions.append_skill_functions();
        }

        if !builtin
            && app.function_calling_support
            && !matches!(agent_config.memory, Some(false))
            && !matches!(app.memory, Some(false))
            && memory::memory_index_exists(env::current_dir().ok().as_deref())
        {
            functions.append_memory_functions();
        }

        if !builtin && rag.is_some() && app.function_calling_support && graph_for_rag.is_none() {
            functions.append_rag_query_functions();
        }

        let prompt_tools = prompt_tool_declarations(graph_session.as_deref(), &functions);
        agent_config.replace_tools_placeholder(&prompt_tools);

        Ok(Self {
            name: name.to_string(),
            config: agent_config,
            shared_variables: Default::default(),
            session_variables: None,
            shared_dynamic_instructions: None,
            session_dynamic_instructions: None,
            instructions_appendix: None,
            functions,
            rag,
            graph_rags,
            model,
            vault: app_state.vault.clone(),
            is_graph: graph_for_rag.is_some(),
            graph_session,
            graph_carries,
            enabled_tools: None,
        })
    }

    pub fn init_agent_variables(
        agent_variables: &[AgentVariable],
        pre_set_variables: Option<&AgentVariables>,
        no_interaction: bool,
        interactive: bool,
        prompter: &dyn Prompter,
    ) -> Result<AgentVariables> {
        let unset_variables = Self::required_unset(agent_variables, pre_set_variables);
        let mut asked = HashMap::new();
        if !no_interaction && !unset_variables.is_empty() {
            if !may_ask_human(interactive, prompter) {
                bail!(
                    "The following agent variables are required:\n{}",
                    unset_variables
                        .iter()
                        .map(|v| format!("  - {}: {}", v.name, v.description))
                        .collect::<Vec<_>>()
                        .join("\n")
                )
            }
            println!("⚙ Init agent variables...");
            for agent_variable in unset_variables {
                let value = ask_required_variable(
                    prompter,
                    &agent_variable.name,
                    &agent_variable.description,
                )?;
                asked.insert(agent_variable.name.as_str(), value);
            }
        }
        Ok(agent_variables
            .iter()
            .filter_map(|agent_variable| {
                let key = agent_variable.name.as_str();
                let value = pre_set_variables
                    .and_then(|v| v.get(key))
                    .or(agent_variable.default.as_ref())
                    .or(asked.get(key))?;
                Some((key.to_string(), value.clone()))
            })
            .collect())
    }

    /// The variables `.agent` needs a value for: those `provided` leaves
    /// out that have no default either.
    pub(crate) fn required_unset<'a>(
        vars: &'a [AgentVariable],
        provided: Option<&AgentVariables>,
    ) -> Vec<&'a AgentVariable> {
        vars.iter()
            .filter(|var| {
                var.default.is_none()
                    && !provided.is_some_and(|values| values.contains_key(&var.name))
            })
            .collect()
    }

    pub fn export(&self) -> Result<String> {
        let mut value = json!({});
        value["name"] = json!(self.name());
        let variables = self.variables();
        if !variables.is_empty() {
            value["variables"] = serde_json::to_value(variables)?;
        }
        value["config"] = json!(self.config);
        let mut config = self.config.clone();
        config.instructions = self.interpolated_instructions();
        value["definition"] = json!(config);
        value["data_dir"] = paths::agent_data_dir(&self.name)
            .display()
            .to_string()
            .into();
        let config_path = paths::agent_config_file(&self.name);
        let definition_file = if config_path.exists() {
            config_path
        } else {
            paths::agent_graph_file(&self.name)
        };
        value["config_file"] = definition_file.display().to_string().into();
        let data = serde_yaml::to_string(&value)?;
        Ok(data)
    }

    pub fn banner(&self) -> String {
        self.config.banner(&self.conversation_starters())
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_builtin(&self) -> bool {
        reserved_agent(&self.name).is_some()
    }

    pub fn is_graph(&self) -> bool {
        self.is_graph
    }

    pub fn graph_session(&self) -> Option<&SessionBlock> {
        self.graph_session.as_deref()
    }

    /// Whether the graph declares `carry:` keys, session block or not.
    pub fn graph_carries(&self) -> bool {
        self.graph_carries
    }

    pub fn functions(&self) -> &Functions {
        &self.functions
    }

    pub fn rag(&self) -> Option<Arc<Rag>> {
        self.rag.clone()
    }

    pub fn graph_rag(&self, node_id: &str) -> Option<Arc<Rag>> {
        self.graph_rags.get(node_id).cloned()
    }

    pub fn append_mcp_meta_functions(&mut self, mcp_servers: Vec<McpServerFeatures>) {
        self.functions.append_mcp_meta_functions(mcp_servers);
    }

    pub fn mcp_server_names(&self) -> &[String] {
        if self.is_builtin() {
            return &[];
        }
        &self.config.mcp_servers
    }

    pub fn spawnable_agents(&self) -> Option<&[String]> {
        self.config.spawnable_agents.as_deref()
    }

    pub fn skills_enabled(&self) -> Option<bool> {
        if self.is_builtin() {
            return Some(false);
        }
        self.config.skills_enabled
    }

    pub fn enabled_skills(&self) -> Option<&[String]> {
        self.config.enabled_skills.as_deref()
    }

    pub fn enabled_macros(&self) -> Option<&[String]> {
        self.config.enabled_macros.as_deref()
    }

    pub fn memory(&self) -> Option<bool> {
        if self.is_builtin() {
            return Some(false);
        }
        self.config.memory
    }

    pub fn child_sessions(&self) -> Option<bool> {
        self.config.child_sessions
    }

    pub fn set_skills_enabled(&mut self, value: Option<bool>) {
        self.config.skills_enabled = value;
    }

    pub fn set_enabled_skills(&mut self, value: Option<Vec<String>>) {
        self.config.enabled_skills = value;
    }

    pub fn conversation_starters(&self) -> Vec<String> {
        self.config
            .conversation_starters
            .iter()
            .map(|starter| self.interpolate_text(starter))
            .collect()
    }

    /// The instructions the model is sent: the session's dynamic render,
    /// else the shared one, else the configured text, followed by the
    /// appendix when one is set. A teammate's roster is that appendix, so
    /// it rides the system prompt whatever instruction source the agent
    /// uses. A prompt resumed from an `agent_session` re-enters as the
    /// session's dynamic text and still carries the previous run's roster;
    /// peer ids are minted per run, so a roster section at the tail of that
    /// text is cut whether or not this run appends a fresh one. The
    /// configured text is the operator's own and is only cut when an
    /// appendix replaces the section.
    pub fn interpolated_instructions(&self) -> String {
        let mut output = match (
            &self.session_dynamic_instructions,
            &self.shared_dynamic_instructions,
        ) {
            (Some(session), _) => without_roster(session).to_string(),
            (None, Some(shared)) => shared.clone(),
            (None, None) => self.config.instructions.clone(),
        };
        if let Some(appendix) = &self.instructions_appendix {
            output = append_replacing_roster(&output, appendix);
        }

        if self.graph_session.is_none() {
            self.push_builtin_tool_guidance(&mut output);
        }

        let tools = prompt_tool_declarations(self.graph_session.as_deref(), &self.functions);
        let output = render_tools_placeholder(&output, &tools);

        self.interpolate_text(&output)
    }

    /// Runtime text `interpolated_instructions` appends behind the
    /// instructions. It is not config, so it is never exported or stored
    /// as the agent's definition.
    pub fn set_instructions_appendix(&mut self, text: impl Into<String>) {
        self.instructions_appendix = Some(text.into());
    }

    fn push_builtin_tool_guidance(&self, output: &mut String) {
        if self.auto_continue_enabled() && self.inject_todo_instructions() {
            output.push_str(DEFAULT_TODO_INSTRUCTIONS);
        }

        if self.can_spawn_agents() && self.config.inject_spawn_instructions {
            output.push_str(DEFAULT_SPAWN_INSTRUCTIONS);
        }

        if self
            .functions
            .declarations()
            .iter()
            .any(|f| f.name.starts_with(JOB_FUNCTION_PREFIX))
        {
            if !output.ends_with('\n') {
                output.push('\n');
            }
            output.push_str(DEFAULT_JOB_INSTRUCTIONS);
        }

        if !self.is_builtin() {
            output.push_str(DEFAULT_TEAMMATE_INSTRUCTIONS);
        }
        output.push_str(DEFAULT_USER_INTERACTION_INSTRUCTIONS);
    }

    fn interpolate_text(&self, text: &str) -> String {
        let mut output = text.to_string();
        for (k, v) in self.variables() {
            output = output.replace(&format!("{{{{{k}}}}}"), v)
        }
        interpolate_variables(&mut output);
        output
    }

    pub fn agent_session(&self) -> Option<&str> {
        self.config.agent_session.as_deref()
    }

    pub fn variables(&self) -> &AgentVariables {
        match &self.session_variables {
            Some(variables) => variables,
            None => &self.shared_variables,
        }
    }

    pub fn variable_envs(&self) -> HashMap<String, String> {
        self.variables()
            .iter()
            .map(|(k, v)| {
                (
                    format!("LLM_AGENT_VAR_{}", normalize_env_name(k)),
                    SECRET_RE
                        .replace(v, |caps: &Captures| {
                            self.vault
                                .get_secret(caps[1].trim(), false)
                                .unwrap_or(v.clone())
                        })
                        .to_string(),
                )
            })
            .collect()
    }

    pub fn shared_variables(&self) -> &AgentVariables {
        &self.shared_variables
    }

    pub fn set_shared_variables(&mut self, shared_variables: AgentVariables) {
        self.shared_variables = shared_variables;
    }

    pub fn set_session_variables(&mut self, session_variables: AgentVariables) {
        self.session_variables = Some(session_variables);
    }

    pub fn defined_variables(&self) -> &[AgentVariable] {
        &self.config.variables
    }

    pub fn exit_session(&mut self) {
        self.session_variables = None;
        self.session_dynamic_instructions = None;
    }

    pub fn auto_continue_enabled(&self) -> bool {
        !self.is_builtin() && self.config.auto_continue
    }

    pub fn max_auto_continues(&self) -> usize {
        self.config.max_auto_continues
    }

    pub fn inject_todo_instructions(&self) -> bool {
        !self.is_builtin() && self.config.inject_todo_instructions
    }

    pub fn continuation_prompt_value(&self) -> Option<String> {
        self.config.continuation_prompt.clone()
    }

    pub fn inject_skill_instructions(&self) -> bool {
        !self.is_builtin() && self.config.inject_skill_instructions
    }

    pub fn skill_instructions_value(&self) -> Option<String> {
        self.config.skill_instructions.clone()
    }

    pub fn can_spawn_agents(&self) -> bool {
        !self.is_builtin() && self.config.can_spawn_agents
    }

    pub fn max_concurrent_agents(&self) -> usize {
        if self.is_builtin() {
            return 0;
        }
        self.config.max_concurrent_agents
    }

    pub fn max_agent_depth(&self) -> usize {
        self.config.max_agent_depth
    }

    pub fn summarization_model(&self) -> Option<&str> {
        self.config.summarization_model.as_deref()
    }

    pub fn summarization_threshold(&self) -> usize {
        self.config.summarization_threshold
    }

    pub fn escalation_timeout(&self) -> u64 {
        self.config.escalation_timeout
    }

    pub fn compression_threshold(&self) -> Option<usize> {
        self.config.compression_threshold
    }

    pub fn max_tool_result_chars(&self) -> Option<usize> {
        self.config.max_tool_result_chars
    }

    pub fn prompt_cache_ttl(&self) -> Option<&str> {
        self.config.prompt_cache_ttl.as_deref()
    }

    pub fn loop_guard_exempt_tools(&self) -> &[String] {
        &self.config.loop_guard_exempt_tools
    }

    pub fn max_tool_result_chars_by_tool(&self) -> Option<&IndexMap<String, usize>> {
        self.config.max_tool_result_chars_by_tool.as_ref()
    }

    pub fn max_concurrent_jobs(&self) -> Option<usize> {
        if self.is_builtin() {
            return Some(0);
        }
        self.config.max_concurrent_jobs
    }

    pub fn compression_keep_last(&self) -> Option<usize> {
        self.config.compression_keep_last
    }

    pub fn compression_model(&self) -> Option<&str> {
        self.config.compression_model.as_deref()
    }

    pub fn brief_model(&self) -> Option<&str> {
        self.config.brief_model.as_deref()
    }

    pub fn hooks(&self) -> &HooksMap {
        static NONE: LazyLock<HooksMap> = LazyLock::new(HooksMap::default);
        if self.is_builtin() {
            &NONE
        } else {
            &self.config.hooks
        }
    }

    pub fn global_hooks(&self) -> &[String] {
        if self.is_builtin() {
            &[]
        } else {
            &self.config.global_hooks
        }
    }

    pub fn is_dynamic_instructions(&self) -> bool {
        !self.is_builtin() && self.config.dynamic_instructions
    }

    pub fn update_shared_dynamic_instructions(
        &mut self,
        force: bool,
        tool_timeout: Option<u64>,
    ) -> Result<()> {
        if self.is_dynamic_instructions() && (force || self.shared_dynamic_instructions.is_none()) {
            self.shared_dynamic_instructions = Some(self.run_instructions_fn(tool_timeout)?);
        }
        Ok(())
    }

    pub fn update_session_dynamic_instructions(
        &mut self,
        value: Option<String>,
        tool_timeout: Option<u64>,
    ) -> Result<()> {
        if self.is_dynamic_instructions() {
            let value = match value {
                Some(v) => v,
                None => self.run_instructions_fn(tool_timeout)?,
            };
            self.session_dynamic_instructions = Some(value);
        }
        Ok(())
    }

    fn run_instructions_fn(&self, tool_timeout: Option<u64>) -> Result<String> {
        let run = || {
            run_llm_function(
                self.name().to_string(),
                vec!["_instructions".into(), "{}".into()],
                self.variable_envs(),
                Some(ToolAgent {
                    name: self.name().to_string(),
                    script: true,
                }),
                tool_timeout,
                ToolIo::new(Arc::new(SilentSink), None, 0),
                None,
            )
        };
        // The tool blocks its thread until it exits; on a multi-thread
        // worker that would strand the runtime's drivers. block_in_place
        // panics on a current-thread runtime, so it is used only on the
        // multi-thread flavour.
        let on_multi_thread = tokio::runtime::Handle::try_current().is_ok_and(|handle| {
            handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
        });
        let value = if on_multi_thread {
            tokio::task::block_in_place(run)
        } else {
            run()
        }?;
        instructions_from_tool_output(value.output)
    }

    #[cfg(test)]
    pub fn test_new(config: AgentConfig) -> Self {
        Self {
            name: config.name.clone(),
            config,
            shared_variables: Default::default(),
            session_variables: None,
            shared_dynamic_instructions: None,
            session_dynamic_instructions: None,
            instructions_appendix: None,
            functions: Functions::default(),
            rag: None,
            graph_rags: Default::default(),
            model: Model::default(),
            vault: std::sync::Arc::new(Vault::default()),
            is_graph: false,
            graph_session: None,
            graph_carries: false,
            enabled_tools: None,
        }
    }

    pub fn functions_mut(&mut self) -> &mut Functions {
        &mut self.functions
    }

    #[cfg(test)]
    pub fn set_graph_session(&mut self, block: Option<SessionBlock>) {
        self.graph_session = block.map(Box::new);
    }
}

impl RoleLike for Agent {
    fn to_role(&self) -> Role {
        let prompt = self.interpolated_instructions();
        let mut role = Role::new("", &prompt);
        role.sync(self);
        role
    }

    fn model(&self) -> &Model {
        &self.model
    }

    fn temperature(&self) -> Option<f64> {
        self.config.temperature
    }

    fn top_p(&self) -> Option<f64> {
        self.config.top_p
    }

    fn reasoning_effort(&self) -> Option<String> {
        self.config.reasoning_effort.clone()
    }

    fn enabled_tools(&self) -> Option<Vec<String>> {
        self.enabled_tools.clone()
    }

    fn enabled_mcp_servers(&self) -> Option<Vec<String>> {
        if self.is_builtin() {
            return None;
        }
        Some(self.config.mcp_servers.clone())
    }

    fn mcp_tools(&self) -> Option<IndexMap<String, Vec<String>>> {
        self.config.mcp_tools.clone()
    }

    fn set_model(&mut self, model: Model) {
        self.config.model_id = Some(model.id());
        self.model = model;
    }

    fn set_temperature(&mut self, value: Option<f64>) {
        self.config.temperature = value;
    }

    fn set_top_p(&mut self, value: Option<f64>) {
        self.config.top_p = value;
    }

    fn set_reasoning_effort(&mut self, value: Option<String>) {
        self.config.reasoning_effort = value;
    }

    fn set_enabled_tools(&mut self, value: Option<Vec<String>>) {
        self.enabled_tools = value.map(|tools| {
            tools
                .into_iter()
                .map(|v| v.trim().to_string())
                .filter(|v| !v.is_empty())
                .collect::<Vec<_>>()
        });
    }

    fn set_enabled_mcp_servers(&mut self, value: Option<Vec<String>>) {
        match value {
            Some(servers) => {
                self.config.mcp_servers = servers
                    .into_iter()
                    .map(|v| v.trim().to_string())
                    .filter(|v| !v.is_empty())
                    .collect::<Vec<_>>();
            }
            None => {
                self.config.mcp_servers.clear();
            }
        }
    }

    fn set_mcp_tools(&mut self, value: Option<IndexMap<String, Vec<String>>>) {
        self.config.mcp_tools = value;
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AgentConfig {
    pub name: String,
    #[serde(rename(serialize = "model", deserialize = "model"))]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<String>,
    #[serde(default)]
    pub auto_continue: bool,
    #[serde(default)]
    pub can_spawn_agents: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spawnable_agents: Option<Vec<String>>,
    #[serde(default = "default_max_concurrent_agents")]
    pub max_concurrent_agents: usize,
    #[serde(default = "default_max_agent_depth")]
    pub max_agent_depth: usize,
    #[serde(default = "default_max_auto_continues")]
    pub max_auto_continues: usize,
    #[serde(default = "default_true")]
    pub inject_todo_instructions: bool,
    #[serde(default = "default_true")]
    pub inject_spawn_instructions: bool,
    #[serde(default = "default_true")]
    pub inject_skill_instructions: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skill_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_sessions: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression_threshold: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_result_chars: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_ttl: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub loop_guard_exempt_tools: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tool_result_chars_by_tool: Option<IndexMap<String, usize>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrent_jobs: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compression_keep_last: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compression_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brief_model: Option<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub mcp_servers: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_tools: Option<IndexMap<String, Vec<String>>>,
    #[serde(default)]
    pub global_tools: Vec<String>,
    #[serde(default)]
    pub hooks: HooksMap,
    #[serde(default)]
    pub global_hooks: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub skills_enabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled_skills: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled_macros: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub continuation_prompt: Option<String>,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub dynamic_instructions: bool,
    #[serde(default)]
    pub variables: Vec<AgentVariable>,
    #[serde(default)]
    pub conversation_starters: Vec<String>,
    #[serde(default)]
    pub documents: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summarization_model: Option<String>,
    #[serde(default = "default_summarization_threshold")]
    pub summarization_threshold: usize,
    #[serde(default = "default_escalation_timeout")]
    pub escalation_timeout: u64,
}

fn default_max_auto_continues() -> usize {
    10
}

fn default_max_concurrent_agents() -> usize {
    4
}

pub(crate) fn default_max_agent_depth() -> usize {
    3
}

fn default_true() -> bool {
    true
}

fn default_summarization_threshold() -> usize {
    4000
}

fn default_escalation_timeout() -> u64 {
    0
}

impl AgentConfig {
    pub fn load(path: &Path) -> Result<Self> {
        let contents = read_to_string(path)
            .with_context(|| format!("Failed to read agent config file at '{}'", path.display()))?;
        let agent_config: Self = serde_yaml::from_str(&contents)
            .with_context(|| format!("Failed to load agent config at '{}'", path.display()))?;
        if let Some(ttl) = agent_config.prompt_cache_ttl.as_deref()
            && !PROMPT_CACHE_TTLS.contains(&ttl)
        {
            bail!(
                "Invalid prompt_cache_ttl '{ttl}' in agent config at '{}': expected one of {}",
                path.display(),
                PROMPT_CACHE_TTLS.join(", ")
            );
        }

        Ok(agent_config)
    }

    pub fn from_graph(dir_name: &str, graph: &Graph) -> Self {
        AgentConfig {
            name: dir_name.to_string(),
            model_id: graph.model.clone(),
            temperature: graph.temperature,
            top_p: graph.top_p,
            reasoning_effort: graph.reasoning_effort.clone(),
            description: graph.description.clone(),
            global_tools: graph.global_tools.clone(),
            hooks: graph.hooks.clone(),
            global_hooks: graph.global_hooks.clone(),
            mcp_servers: graph.mcp_servers.clone(),
            mcp_tools: graph.mcp_tools.clone(),
            skills_enabled: graph.skills_enabled,
            enabled_skills: graph.enabled_skills.clone(),
            inject_skill_instructions: graph.inject_skill_instructions.unwrap_or(true),
            skill_instructions: graph.skill_instructions.clone(),
            conversation_starters: graph.conversation_starters.clone(),
            variables: graph.variables.clone(),
            can_spawn_agents: graph
                .can_spawn_agents
                .unwrap_or_else(|| graph.has_agent_node()),
            max_concurrent_agents: graph
                .max_concurrent_agents
                .unwrap_or_else(default_max_concurrent_agents),
            max_concurrent_jobs: graph.max_concurrent_jobs,
            max_agent_depth: graph
                .max_agent_depth
                .unwrap_or_else(default_max_agent_depth),
            escalation_timeout: default_escalation_timeout(),
            instructions: graph
                .session
                .as_ref()
                .and_then(|s| s.chat.instructions.clone())
                .unwrap_or_default(),
            ..AgentConfig::default()
        }
    }

    fn load_envs(&mut self, app: &AppConfig) {
        let name = &self.name;
        let with_prefix = |v: &str| normalize_env_name(&format!("{name}_{v}"));

        if self.agent_session.is_none() {
            self.agent_session = app.agent_session.clone();
        }

        if let Some(v) = read_env_value::<String>(&with_prefix("model")) {
            self.model_id = v;
        }
        if let Some(v) = read_env_value::<f64>(&with_prefix("temperature")) {
            self.temperature = v;
        }
        if let Some(v) = read_env_value::<f64>(&with_prefix("top_p")) {
            self.top_p = v;
        }
        if let Some(v) = read_env_value::<String>(&with_prefix("reasoning_effort")) {
            self.reasoning_effort = v;
        }
        if let Ok(v) = env::var(with_prefix("global_tools")) {
            match serde_json::from_str(&v) {
                Ok(v) => self.global_tools = v,
                Err(err) => {
                    debug!("Ignoring malformed global_tools env override for agent '{name}': {err}")
                }
            }
        }
        if let Ok(v) = env::var(with_prefix("global_hooks")) {
            match serde_json::from_str(&v) {
                Ok(v) => self.global_hooks = v,
                Err(err) => {
                    debug!("Ignoring malformed global_hooks env override for agent '{name}': {err}")
                }
            }
        }
        if let Ok(v) = env::var(with_prefix("mcp_servers"))
            && let Ok(v) = serde_json::from_str(&v)
        {
            self.mcp_servers = v;
        }
        if let Ok(v) = env::var(with_prefix("spawnable_agents"))
            && let Ok(v) = serde_json::from_str(&v)
        {
            self.spawnable_agents = Some(v);
        }
        if let Some(v) = read_env_value::<String>(&with_prefix("agent_session")) {
            self.agent_session = v;
        }
        if let Ok(v) = env::var(with_prefix("variables"))
            && let Ok(v) = serde_json::from_str(&v)
        {
            self.variables = v;
        }
    }

    fn banner(&self, conversation_starters: &[String]) -> String {
        let AgentConfig {
            name,
            description,
            version,
            ..
        } = self;
        let starters = if conversation_starters.is_empty() {
            String::new()
        } else {
            let starters = conversation_starters
                .iter()
                .map(|v| format!("- {v}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                r#"

## Conversation Starters
{starters}"#
            )
        };
        format!(
            r#"# {name} {version}
{description}{starters}"#
        )
    }

    fn replace_tools_placeholder(&mut self, declarations: &[FunctionDeclaration]) {
        self.instructions = render_tools_placeholder(&self.instructions, declarations);
    }
}

fn prompt_tool_declarations<'a>(
    graph_session: Option<&SessionBlock>,
    functions: &'a Functions,
) -> Cow<'a, [FunctionDeclaration]> {
    match graph_session {
        // The pool holds the mesh tools only while the mesh is on for this
        // agent, so every one it holds is the chat turn's.
        Some(block) => Cow::Owned(chat_tool_pool(
            block,
            functions.declarations(),
            block.chat.memory,
            true,
        )),
        None => Cow::Borrowed(functions.declarations()),
    }
}

fn render_tools_placeholder(text: &str, declarations: &[FunctionDeclaration]) -> String {
    let tools_placeholder: &str = "{{__tools__}}";
    if !text.contains(tools_placeholder) {
        return text.to_string();
    }
    let tools = declarations
        .iter()
        .filter(|v| v.name != "_instructions")
        .enumerate()
        .map(|(i, v)| {
            let description = match v.description.split_once('\n') {
                Some((v, _)) => v,
                None => &v.description,
            };
            format!("{}. {}: {description}", i + 1, v.name)
        })
        .collect::<Vec<String>>()
        .join("\n");
    text.replace(tools_placeholder, &tools)
}

/// `base` with `appendix` behind a blank line, any roster section already
/// at the tail of `base` cut first. The roster is always the trailing
/// section, so the cut runs from its heading (at the start of the text or
/// behind a blank line) to the end.
fn append_replacing_roster(base: &str, appendix: &str) -> String {
    let base = without_roster(base);
    if base.is_empty() {
        appendix.to_string()
    } else {
        format!("{base}\n\n{appendix}")
    }
}

/// `text` up to its trailing roster section, trailing whitespace trimmed.
fn without_roster(text: &str) -> &str {
    roster_line(text)
        .map_or(text, |start| &text[..start])
        .trim_end()
}

/// Where the first roster heading line of `text` starts, if it has one.
/// The heading counts only as a whole line: at the start of the text or
/// behind a blank line, and ending the line.
pub(crate) fn roster_line(text: &str) -> Option<usize> {
    text.match_indices(TEAMMATE_ROSTER_HEADING)
        .map(|(start, _)| start)
        .find(|&start| {
            let tail = &text[start + TEAMMATE_ROSTER_HEADING.len()..];
            (start == 0 || text[..start].ends_with("\n\n"))
                && (tail.is_empty() || tail.starts_with('\n'))
        })
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct AgentVariable {
    pub name: String,
    pub description: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    #[serde(skip_deserializing, default)]
    pub value: String,
}

fn resolve_document_paths(
    documents: &[String],
    loaders: &HashMap<String, String>,
    agent_data_dir: &Path,
) -> Result<Vec<String>> {
    let mut document_paths = vec![];
    for path in documents {
        if is_url(path) {
            document_paths.push(path.to_string());
        } else if is_loader_protocol(loaders, path) {
            let (protocol, document_path) = path
                .split_once(':')
                .with_context(|| "Invalid loader protocol path")?;
            let resolved_path = resolve_home_dir(document_path);
            let new_path = if Path::new(&resolved_path).is_relative() {
                safe_join_path(agent_data_dir, resolved_path)
                    .ok_or_else(|| anyhow!("Invalid document path: '{path}'"))?
            } else {
                PathBuf::from(&resolved_path)
            };

            document_paths.push(format!("{}:{}", protocol, new_path.display()));
        } else if Path::new(&resolve_home_dir(path)).is_relative() {
            let new_path = safe_join_path(agent_data_dir, path)
                .ok_or_else(|| anyhow!("Invalid document path: '{path}'"))?;
            document_paths.push(new_path.display().to_string())
        } else {
            document_paths.push(path.to_string())
        }
    }
    Ok(document_paths)
}

/// How a graph rag node describes the knowledge base it wants built.
///
/// `driver` is forwarded as-is: `None` means the node did not ask for one, which
/// `RagInitConfig` resolves to yaml, so workflows written before drivers existed
/// keep their current storage.
///
/// Every field is now named explicitly, so adding one to `RagInitConfig` breaks
/// this literal. That is deliberate: the new field then gets a decision about
/// whether a rag node can drive it, instead of silently taking its default.
fn rag_init_config(rag_node: &RagNode) -> RagInitConfig {
    RagInitConfig {
        embedding_model: rag_node.embedding_model.clone(),
        chunk_size: rag_node.chunk_size,
        chunk_overlap: rag_node.chunk_overlap,
        reranker_model: rag_node.reranker_model.clone(),
        top_k: rag_node.top_k,
        batch_size: rag_node.batch_size,
        extractor_model: rag_node.extractor_model.clone(),
        extractor_prompt: rag_node.extractor_prompt.clone(),
        graph_hops: rag_node.graph_hops,
        driver: rag_node.driver.clone(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn init_graph_rags(
    app: &AppConfig,
    app_state: &AppState,
    agent_name: &str,
    graph: &Graph,
    agent_data_dir: &Path,
    loaders: &HashMap<String, String>,
    info_flag: bool,
    abort_signal: AbortSignal,
    sync_hooks: &RagSyncHooks,
    prompter: &Arc<dyn Prompter>,
) -> Result<HashMap<String, Arc<Rag>>> {
    let mut rags = HashMap::new();
    if info_flag {
        return Ok(rags);
    }

    for (node_id, node) in &graph.nodes {
        let NodeType::Rag(rag_node) = &node.node_type else {
            continue;
        };
        let rag_path = paths::agent_rag_file(agent_name, node_id);
        let key = RagKey::GraphNode {
            agent: agent_name.to_string(),
            node: node_id.clone(),
        };
        let rag = if rag_path.exists() {
            let app_clone = app.clone();
            let vault_clone = app_state.vault.clone();
            let path_clone = rag_path.clone();
            let name_clone = node_id.clone();
            app_state
                .rag_cache
                .load_with(key, || async move {
                    Rag::load_async(&app_clone, &vault_clone, &name_clone, &path_clone).await
                })
                .await?
        } else {
            // Checked before anything is built: an unknown driver would otherwise
            // fall through `Rag::create`'s catch-all to a yaml store, embed every
            // document, and persist the bogus driver string. The RAG would then be
            // rejected on every subsequent load, leaving the agent unstartable.
            // Graph validation catches this too, but it is skipped when
            // `validate_before_run` is off, so this guard is the load-bearing one.
            if let Some(driver) = &rag_node.driver
                && let Some(message) = graph::validator::rag_driver_error(driver)
            {
                bail!("rag node '{node_id}': {message}");
            }
            let mut config = rag_init_config(rag_node);
            let fully_specified = config.embedding_model.is_some()
                && config.chunk_size.is_some()
                && config.chunk_overlap.is_some();
            if !fully_specified {
                require_human(
                    prompter.as_ref(),
                    format_args!(
                        "build the knowledge base for rag node '{node_id}' of agent '{agent_name}'"
                    ),
                    ", or set `embedding_model`, `chunk_size`, and `chunk_overlap` on the node.",
                )?;

                let ans = confirm(
                    prompter.as_ref(),
                    format!("Initialize RAG knowledge base for rag node '{node_id}'?"),
                    true,
                )
                .with_context(|| {
                    format!("rag node '{node_id}' of agent '{agent_name}' needs its knowledge base built")
                })?;

                if !ans {
                    bail!(
                        "Agent '{agent_name}' has rag node '{node_id}' but its RAG was not \
                         initialized. RAG initialization is required for this agent."
                    );
                }

                if config.driver.is_none() {
                    config.driver = Some(rag::select_rag_driver(prompter.as_ref())?);
                }
            }

            let document_paths =
                resolve_document_paths(&rag_node.documents, loaders, agent_data_dir)?;
            let app_clone = app.clone();
            let path_clone = rag_path.clone();
            let name_clone = node_id.clone();
            let abort = abort_signal.clone();
            let sync_hooks = sync_hooks.clone();
            let prompter = Arc::clone(prompter);
            app_state
                .rag_cache
                .load_with(key, || async move {
                    Rag::init_with_config(
                        &app_clone,
                        &name_clone,
                        &path_clone,
                        &document_paths,
                        &config,
                        RagInitRun {
                            abort_signal: abort,
                            sync_hooks,
                            prompter: prompter.as_ref(),
                        },
                    )
                    .await
                })
                .await?
        };
        rags.insert(node_id.clone(), rag);
    }
    Ok(rags)
}

/// Lists user agents on disk. Directories carrying a reserved name are
/// skipped so a shadow `agents/envoy/` never reaches the LLM-facing
/// listing; the built-in is surfaced to humans by `list_agents_for_humans`.
pub fn list_agents() -> Vec<String> {
    let agents_data_dir = paths::agents_data_dir();
    if !agents_data_dir.exists() {
        return vec![];
    }

    let mut agents = Vec::new();
    if let Ok(entries) = read_dir(agents_data_dir) {
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let file_name = entry.file_name();
            let Some(name) = file_name.to_str() else {
                continue;
            };
            if name.starts_with('.') {
                continue;
            }
            if validate_agent_name(name).is_err() {
                continue;
            }
            if let Some(canonical) = reserved_agent(name) {
                debug!(
                    "Skipping agent directory {}: the name is reserved for the built-in agent '{canonical}'",
                    entry.path().display()
                );
                continue;
            }
            agents.push(name.to_string());
        }
    }

    agents
}

pub fn list_agents_with_descriptions() -> Vec<(String, String)> {
    list_agents()
        .into_iter()
        .map(|name| {
            let description = load_agent_description(&name);
            (name, description)
        })
        .collect()
}

pub struct AgentListing {
    pub name: String,
    pub description: String,
    pub builtin: bool,
}

impl AgentListing {
    pub fn help_text(&self) -> String {
        match (self.builtin, self.description.is_empty()) {
            (true, true) => "(built-in)".to_string(),
            (true, false) => format!("(built-in) {}", self.description),
            (false, _) => self.description.clone(),
        }
    }

    pub fn help_option(&self) -> Option<String> {
        Some(self.help_text()).filter(|help| !help.is_empty())
    }

    pub fn list_line(&self) -> String {
        if self.builtin {
            format!("{}  (built-in)", self.name)
        } else {
            self.name.clone()
        }
    }
}

pub fn list_agents_for_humans() -> Vec<AgentListing> {
    let mut listings: Vec<AgentListing> = list_agents_with_descriptions()
        .into_iter()
        .map(|(name, description)| AgentListing {
            name,
            description,
            builtin: false,
        })
        .collect();
    listings.extend(RESERVED_AGENT_NAMES.iter().map(|name| AgentListing {
        name: name.to_string(),
        description: load_agent_description(name),
        builtin: true,
    }));
    listings
}

/// Agent names are joined onto `paths::agents_data_dir()`, so anything that
/// is not a single normal path component (`./envoy`, `envoy/`, `x/../envoy`)
/// could escape the directory or slip past `reserved_agent`.
pub fn validate_agent_name(name: &str) -> Result<()> {
    let mut components = Path::new(name).components();
    let single_normal = matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none();
    if name.is_empty() || !single_normal || name.contains(['/', '\\']) {
        bail!(
            "Agent name '{name}' is invalid: it must be a single path component \
             (no '/', '\\', '.' or '..')"
        );
    }
    Ok(())
}

#[derive(Deserialize)]
struct AgentMetadataStub {
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
struct AgentVariablesStub {
    #[serde(default)]
    variables: Vec<AgentVariable>,
}

fn load_agent_description(name: &str) -> String {
    if let Some(canonical) = reserved_agent(name) {
        return builtin_agent_description(canonical)
            .unwrap_or_else(|| builtin_default_description(canonical).to_string());
    }

    if let Ok(config) = AgentConfig::load(&paths::agent_config_file(name)) {
        return config.description;
    }

    if let Ok(contents) = read_to_string(paths::agent_graph_file(name))
        && let Ok(meta) = serde_yaml::from_str::<AgentMetadataStub>(&contents)
    {
        return meta.description;
    }

    String::new()
}

pub fn load_agent_variables(name: &str) -> Vec<AgentVariable> {
    try_load_agent_variables(name).unwrap_or_default()
}

/// The variables agent `name` declares in its config.yaml, else in its
/// graph.yaml, else none. Unlike `load_agent_variables`, a definition file
/// that exists but cannot be read or parsed is an error, so a caller can
/// tell a broken agent from one that declares nothing.
pub fn try_load_agent_variables(name: &str) -> Result<Vec<AgentVariable>> {
    if let Some(canonical) = reserved_agent(name) {
        let Some(dir) = builtin_agent_dir(canonical) else {
            return Ok(Vec::new());
        };
        let config_path = dir.join(CONFIG_FILE_NAME);
        if !config_path.exists() {
            return Ok(Vec::new());
        }
        return Ok(AgentConfig::load(&config_path)?.variables);
    }

    let config_path = paths::agent_config_file(name);
    if config_path.exists() {
        return Ok(AgentConfig::load(&config_path)?.variables);
    }

    let graph_path = paths::agent_graph_file(name);
    if !graph_path.exists() {
        return Ok(Vec::new());
    }
    let contents = read_to_string(&graph_path)
        .with_context(|| format!("Failed to read agent graph at '{}'", graph_path.display()))?;
    let stub: AgentVariablesStub = serde_yaml::from_str(&contents)
        .with_context(|| format!("Failed to load agent graph at '{}'", graph_path.display()))?;
    Ok(stub.variables)
}

pub fn complete_agent_variables(
    agent_name: &str,
) -> Vec<(String, Option<String>, Option<&'static str>)> {
    load_agent_variables(agent_name)
        .iter()
        .map(|v| {
            let description = match &v.default {
                Some(default) => format!("{} [default: {default}]", v.description),
                None => v.description.clone(),
            };
            (format!("{}=", v.name), Some(description), Some("variable"))
        })
        .collect()
}

/// Turns the `_instructions` function's output into the agent's instructions.
/// A tool failure comes back as a `{"tool_call_error": ..}` payload rather
/// than an error, and must not become the prompt the agent runs on; the
/// tool's stderr, stdout and partial output ride along so the failure can be read.
fn instructions_from_tool_output(value: Option<String>) -> Result<String> {
    let Some(value) = value else {
        bail!("No return value from '_instructions' function");
    };
    let Ok(payload) = serde_json::from_str::<serde_json::Value>(&value) else {
        return Ok(value);
    };
    let Some(error) = payload.get("tool_call_error") else {
        return Ok(value);
    };
    let error = error
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| error.to_string());
    let mut message = format!("'_instructions' function failed: {error}");
    for key in ["stderr", "stdout", "output"] {
        if let Some(detail) = payload.get(key).and_then(serde_json::Value::as_str)
            && !detail.trim().is_empty()
        {
            message.push_str(&format!("\n{key}:\n{}", detail.trim_end()));
        }
    }
    bail!("{message}")
}

fn ask_required_variable(prompter: &dyn Prompter, name: &str, description: &str) -> Result<String> {
    required_sensitive_input(prompter, &format!("{name} ({description}):"))
}

/// Whether a required agent variable may be asked for rather than
/// reported as missing. The prompter would refuse the question on its
/// own without a human, but failing on the first refusal would name one
/// variable; gating here lets the loop collect every unset variable and
/// report them all in one bail.
fn may_ask_human(interactive: bool, prompter: &dyn Prompter) -> bool {
    interactive && prompter.reach() == Reach::Human
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::conflict::prompt_script::Scripted;
    use crate::events::{Event, RecordingSink};
    use crate::prompt::{
        HeadlessPrompter, PromptAction, PromptAnswer, ScriptedPrompter, prompt_events,
    };
    use crate::testing::{self, AtomicFlagGuard};
    use crate::utils::{ACP_SERVER, HEADLESS};
    use serial_test::serial;

    /// A blank answer is asked again with the reason in front of the
    /// label, so the modal says why it is back; the first non-blank one
    /// lands.
    #[test]
    #[serial]
    fn a_blank_required_variable_is_asked_again_with_the_reason() {
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text(String::new()),
            PromptAnswer::Text("  ".to_string()),
            PromptAnswer::Text("value-7p".to_string()),
        ]);

        let value = ask_required_variable(&prompter, "region", "Deployment region").unwrap();

        assert_eq!(value, "value-7p");
        let questions: Vec<String> = prompter
            .requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(
            questions,
            vec![
                "region (Deployment region):",
                "This field is required. region (Deployment region):",
                "This field is required. region (Deployment region):",
            ]
        );
        assert!(
            prompter
                .requests()
                .iter()
                .all(|req| req.action == PromptAction::Input)
        );
    }

    /// A variable can hold a key or token, so the value typed for it
    /// stays off the event bus.
    #[test]
    #[serial]
    fn a_required_variable_value_is_never_published() {
        let sink = RecordingSink::install();
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text(String::new()),
            PromptAnswer::Text("key-2h9d".to_string()),
        ]);

        let value = ask_required_variable(&prompter, "api_key", "Service key av-2h9d").unwrap();

        assert_eq!(value, "key-2h9d");
        let asked = prompter.requests();
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked.iter().all(|req| req.sensitive), "{asked:?}");
        let events = sink.drain();
        for req in &asked {
            let (requested, answered) = prompt_events(events.clone(), &req.question);
            assert_eq!(requested.len(), 1, "{requested:?}");
            assert!(
                matches!(answered.as_slice(), [Event::PromptAnswered { answer, .. }] if answer == "<redacted>"),
                "{answered:?}"
            );
        }
        let published = format!("{events:?}");
        assert!(!published.contains("key-2h9d"), "{published}");
    }

    #[test]
    fn init_agent_variables_does_not_prompt_for_a_preset_variable() {
        let variables = vec![AgentVariable {
            name: "region".to_string(),
            description: "Deployment region".to_string(),
            default: None,
            value: String::new(),
        }];
        let preset = IndexMap::from([("region".to_string(), "preset-3k".to_string())]);

        let seeded = Agent::init_agent_variables(
            &variables,
            Some(&preset),
            false,
            true,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        assert_eq!(seeded.get("region").map(String::as_str), Some("preset-3k"));
    }

    /// Only a variable with neither a default nor a provided value is
    /// unset; a provided empty value counts as given.
    #[test]
    fn required_unset_leaves_out_defaulted_and_provided_variables() {
        let variable = |name: &str, default: Option<&str>| AgentVariable {
            name: name.to_string(),
            description: String::new(),
            default: default.map(str::to_string),
            value: String::new(),
        };
        let variables = vec![
            variable("region", None),
            variable("tone", Some("dry")),
            variable("audience", None),
            variable("notes", None),
        ];
        let provided = IndexMap::from([("notes".to_string(), String::new())]);
        let names = |unset: Vec<&AgentVariable>| -> Vec<String> {
            unset.into_iter().map(|v| v.name.clone()).collect()
        };
        assert_eq!(
            names(Agent::required_unset(&variables, Some(&provided))),
            ["region", "audience"]
        );
        assert_eq!(
            names(Agent::required_unset(&variables, None)),
            ["region", "audience", "notes"]
        );
    }

    /// A headless run has nobody to ask, so a required variable fails closed
    /// instead of storing whatever the prompter hands back.
    #[test]
    #[serial]
    fn init_agent_variables_fails_closed_without_a_human() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, true);
        let variables = vec![AgentVariable {
            name: "region".to_string(),
            description: "Deployment region".to_string(),
            default: None,
            value: String::new(),
        }];

        let err = Agent::init_agent_variables(
            &variables,
            None,
            false,
            true,
            &ScriptedPrompter::refusing(),
        )
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("The following agent variables are required"),
            "{err}"
        );
        assert!(
            err.to_string().contains("region: Deployment region"),
            "{err}"
        );
    }

    /// With a human but no terminal there is nowhere to draw the
    /// question, so the variable is reported missing and nothing is asked.
    #[test]
    #[serial]
    fn without_a_tty_a_missing_required_variable_is_reported_not_asked() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _acp = AtomicFlagGuard::set(&ACP_SERVER, false);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let prompter = ScriptedPrompter::refusing();
        let variables = vec![AgentVariable {
            name: "region".to_string(),
            description: "Deployment region".to_string(),
            default: None,
            value: String::new(),
        }];

        let err =
            Agent::init_agent_variables(&variables, None, false, true, &prompter).unwrap_err();

        assert!(
            err.to_string().contains(
                "The following agent variables are required:\n  - region: Deployment region"
            ),
            "{err}"
        );
        assert!(prompter.requests().is_empty());
    }

    #[test]
    #[serial]
    fn may_ask_human_needs_an_interactive_run_and_a_human_at_a_terminal() {
        let _acp = AtomicFlagGuard::set(&ACP_SERVER, false);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let prompter = ScriptedPrompter::refusing();
        let tty = crate::config::conflict::prompt_script::install(&[]);
        let headless = AtomicFlagGuard::set(&HEADLESS, true);
        assert!(!may_ask_human(true, &prompter));
        drop(headless);

        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        assert!(may_ask_human(true, &prompter));
        assert!(!may_ask_human(false, &prompter));
        assert!(!may_ask_human(true, &HeadlessPrompter));
        drop(tty);

        let _no_tty = crate::config::conflict::prompt_script::install_non_interactive();
        assert!(!may_ask_human(true, &prompter));
    }

    #[test]
    fn parse_direct_hook_path_accepts_only_direct_hook_children() {
        assert_eq!(parse_direct_hook_path("x/hooks/a.sh"), Some(("x", "a.sh")));
        assert_eq!(parse_direct_hook_path("x/hooks/nested/a.sh"), None);
        assert_eq!(parse_direct_hook_path("hooks/a.sh"), None);
        assert_eq!(parse_direct_hook_path("x/hooks/"), None);
        assert_eq!(parse_direct_hook_path("x/config.yaml"), None);
        assert_eq!(parse_direct_hook_path("config.yaml"), None);
    }

    #[test]
    fn instructions_from_tool_output_rejects_a_tool_failure_payload() {
        let failure = serde_json::json!({
            "tool_call_error": "Tool call 'probe' exited with code 3",
            "stderr": "boom",
            "stdout": "chatter\n",
            "output": "partial\n",
        })
        .to_string();
        let err = instructions_from_tool_output(Some(failure)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "'_instructions' function failed: Tool call 'probe' exited with code 3\n\
             stderr:\n\
             boom\n\
             stdout:\n\
             chatter\n\
             output:\n\
             partial"
        );

        let bare = serde_json::json!({"tool_call_error": "Tool call 'probe' aborted"}).to_string();
        assert_eq!(
            instructions_from_tool_output(Some(bare))
                .unwrap_err()
                .to_string(),
            "'_instructions' function failed: Tool call 'probe' aborted"
        );

        let err = instructions_from_tool_output(None).unwrap_err();
        assert_eq!(
            err.to_string(),
            "No return value from '_instructions' function"
        );

        let text = "You are a probe agent.\n{\"not\": \"an error\"}".to_string();
        assert_eq!(
            instructions_from_tool_output(Some(text.clone())).unwrap(),
            text
        );
        assert_eq!(
            instructions_from_tool_output(Some("{\"output\": \"fine\"}".to_string())).unwrap(),
            "{\"output\": \"fine\"}"
        );
    }

    #[test]
    fn agent_config_parses_from_yaml() {
        let yaml = r#"
name: test-agent
description: A test agent
instructions: You are helpful
auto_continue: true
max_auto_continues: 5
can_spawn_agents: true
max_concurrent_agents: 8
max_agent_depth: 2
mcp_servers:
  - github
  - jira
global_tools:
  - execute_command.sh
  - fs_read.sh
conversation_starters:
  - "Hello!"
  - "How are you?"
variables:
  - name: username
    description: Your name
"#;

        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(config.name, "test-agent");
        assert_eq!(config.description, "A test agent");
        assert!(config.auto_continue);
        assert_eq!(config.max_auto_continues, 5);
        assert!(config.can_spawn_agents);
        assert_eq!(config.max_concurrent_agents, 8);
        assert_eq!(config.max_agent_depth, 2);
        assert_eq!(config.mcp_servers, vec!["github", "jira"]);
        assert_eq!(config.global_tools.len(), 2);
        assert_eq!(config.conversation_starters.len(), 2);
        assert_eq!(config.variables.len(), 1);
        assert_eq!(config.variables[0].name, "username");
    }

    #[test]
    fn agent_config_hooks_and_global_hooks_round_trip() {
        let yaml = "\
name: hooked
instructions: hi
hooks:
  tool.started:
    - name: notify
      command: ./hooks/notify.sh
global_hooks:
  - tool.started.notify
";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(config.hooks["tool.started"][0].name, "notify");
        assert_eq!(config.hooks["tool.started"][0].command, "./hooks/notify.sh");
        assert_eq!(config.global_hooks, vec!["tool.started.notify"]);

        let serialized = serde_yaml::to_string(&config).unwrap();
        let reparsed: AgentConfig = serde_yaml::from_str(&serialized).unwrap();

        assert_eq!(reparsed.hooks, config.hooks);
        assert_eq!(reparsed.global_hooks, config.global_hooks);
    }

    #[test]
    fn load_envs_overrides_global_hooks() {
        let yaml = "name: hooks-env-probe\ninstructions: hi\nglobal_hooks:\n  - initial.hook\n";
        let mut config: AgentConfig = serde_yaml::from_str(yaml).unwrap();
        let env_name = normalize_env_name("hooks-env-probe_global_hooks");
        let prev = env::var_os(&env_name);

        unsafe {
            env::set_var(
                &env_name,
                r#"["tool.started.notify","turn.completed.webhook"]"#,
            )
        };
        config.load_envs(&AppConfig::default());
        assert_eq!(
            config.global_hooks,
            vec!["tool.started.notify", "turn.completed.webhook"]
        );

        unsafe { env::set_var(&env_name, "not json") };
        config.load_envs(&AppConfig::default());
        assert_eq!(
            config.global_hooks,
            vec!["tool.started.notify", "turn.completed.webhook"]
        );

        unsafe {
            match prev {
                Some(v) => env::set_var(&env_name, v),
                None => env::remove_var(&env_name),
            }
        }
    }

    #[test]
    #[serial_test::serial]
    fn load_envs_ignores_malformed_global_tools_and_logs_debug() {
        testing::install_log_collector();
        let name = "gt-malformed-envtest";
        let yaml = format!("name: {name}\ninstructions: hi\nglobal_tools:\n  - keep_tool.sh\n");
        let mut config: AgentConfig = serde_yaml::from_str(&yaml).unwrap();
        let env_name = normalize_env_name(&format!("{name}_global_tools"));
        let _guard = testing::EnvVarGuard::set(&env_name, "{not-json");

        config.load_envs(&AppConfig::default());

        assert_eq!(
            config.global_tools,
            vec!["keep_tool.sh"],
            "a malformed override must leave the existing value untouched"
        );
        let debugs = testing::debug_snapshot();
        assert!(
            debugs.iter().any(|message| {
                message.contains("Ignoring malformed global_tools env override")
                    && message.contains(name)
            }),
            "expected a debug log for the malformed override: {debugs:?}"
        );
    }

    #[test]
    fn from_graph_carries_hooks_and_global_hooks() {
        let yaml = "\
name: g
start: e
hooks:
  turn.completed:
    - name: webhook
      command: curl -s https://example.com/hook
global_hooks:
  - turn.completed.webhook
nodes:
  e:
    id: e
    type: end
    output: done
";
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();

        let config = AgentConfig::from_graph("g", &graph);

        assert_eq!(config.hooks, graph.hooks);
        assert_eq!(config.global_hooks, graph.global_hooks);
        assert_eq!(config.hooks["turn.completed"][0].name, "webhook");
        assert_eq!(config.global_hooks, vec!["turn.completed.webhook"]);
    }

    #[test]
    fn agent_config_defaults() {
        let yaml = "name: minimal\ninstructions: hi\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(config.name, "minimal");
        assert!(!config.auto_continue);
        assert!(!config.can_spawn_agents);
        assert_eq!(config.max_concurrent_agents, 4);
        assert_eq!(config.max_agent_depth, 3);
        assert_eq!(config.max_auto_continues, 10);
        assert_eq!(config.escalation_timeout, 0);
        assert!(config.mcp_servers.is_empty());
        assert!(config.global_tools.is_empty());
        assert!(config.hooks.is_empty());
        assert!(config.global_hooks.is_empty());
        assert!(config.conversation_starters.is_empty());
        assert!(config.variables.is_empty());
        assert!(config.model_id.is_none());
        assert!(config.temperature.is_none());
        assert!(config.top_p.is_none());
    }

    #[test]
    fn agent_config_enabled_macros_absent_is_none() {
        let yaml = "name: minimal\ninstructions: hi\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(config.enabled_macros, None);
    }

    #[test]
    fn agent_config_parses_child_sessions_and_defaults_it_to_inherit() {
        let yaml = "name: minimal\ninstructions: hi\nchild_sessions: false\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.child_sessions, Some(false));
        assert_eq!(Agent::test_new(config).child_sessions(), Some(false));

        let yaml = "name: minimal\ninstructions: hi\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.child_sessions, None);
        assert_eq!(Agent::test_new(config).child_sessions(), None);

        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("coyote-agent-child-sessions-{unique}"));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            "name: minimal\ninstructions: hi\nchild_sessions: true\n",
        )
        .unwrap();
        let loaded = AgentConfig::load(&path);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(loaded.unwrap().child_sessions, Some(true));
    }

    fn load_agent_yaml(yaml: &str) -> Result<AgentConfig> {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "coyote-agent-cache-ttl-{unique}-{}",
            crate::utils::sha256(yaml)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        std::fs::write(&path, yaml).unwrap();
        let loaded = AgentConfig::load(&path);
        let _ = std::fs::remove_dir_all(&dir);
        loaded
    }

    #[test]
    fn agent_prompt_cache_ttl_loads_known_values() {
        let config =
            load_agent_yaml("name: minimal\ninstructions: hi\nprompt_cache_ttl: 1h\n").unwrap();
        assert_eq!(Agent::test_new(config).prompt_cache_ttl(), Some("1h"));

        let config = load_agent_yaml("name: minimal\ninstructions: hi\n").unwrap();
        assert_eq!(config.prompt_cache_ttl, None);
    }

    #[test]
    fn agent_prompt_cache_ttl_rejects_unknown_value() {
        let err = load_agent_yaml("name: minimal\ninstructions: hi\nprompt_cache_ttl: 10m\n")
            .expect_err("10m is not a prompt cache TTL");
        assert!(
            format!("{err:#}").contains("Invalid prompt_cache_ttl '10m'"),
            "{err:#}"
        );
    }

    #[test]
    fn agent_loop_guard_exempt_tools_loads_and_defaults_to_empty() {
        let config = load_agent_yaml(
            "name: minimal\ninstructions: hi\nloop_guard_exempt_tools:\n  - wait_for_build\n",
        )
        .unwrap();
        let agent = Agent::test_new(config);
        assert_eq!(agent.loop_guard_exempt_tools(), ["wait_for_build"]);

        let config = load_agent_yaml("name: minimal\ninstructions: hi\n").unwrap();
        assert!(Agent::test_new(config).loop_guard_exempt_tools().is_empty());
    }

    #[test]
    fn agent_config_parses_mcp_tools() {
        let yaml =
            "name: minimal\ninstructions: hi\nmcp_tools:\n  github:\n    - get_*\n    - list_*\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        let mcp_tools = config.mcp_tools.unwrap();
        assert_eq!(
            mcp_tools.get("github"),
            Some(&vec!["get_*".to_string(), "list_*".to_string()])
        );
    }

    #[test]
    fn agent_mcp_tools_role_like_round_trip() {
        let config: AgentConfig =
            serde_yaml::from_str("name: minimal\ninstructions: hi\n").unwrap();
        let mut agent = Agent::test_new(config);
        assert_eq!(agent.mcp_tools(), None);

        let mut mcp_tools = IndexMap::new();
        mcp_tools.insert("github".to_string(), vec!["get_*".to_string()]);
        agent.set_mcp_tools(Some(mcp_tools.clone()));

        assert_eq!(agent.mcp_tools(), Some(mcp_tools));
    }

    #[test]
    fn agent_config_enabled_macros_empty_list_is_some_empty() {
        let yaml = "name: minimal\ninstructions: hi\nenabled_macros: []\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(config.enabled_macros, Some(vec![]));
    }

    #[test]
    fn agent_config_enabled_macros_list() {
        let yaml = "name: minimal\ninstructions: hi\nenabled_macros:\n  - a\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(config.enabled_macros, Some(vec!["a".to_string()]));
    }

    #[test]
    fn agent_config_with_model() {
        let yaml =
            "name: test\nmodel: openai:gpt-4\ntemperature: 0.7\ntop_p: 0.9\ninstructions: hi\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(config.model_id, Some("openai:gpt-4".to_string()));
        assert_eq!(config.temperature, Some(0.7));
        assert_eq!(config.top_p, Some(0.9));
    }

    #[test]
    fn agent_config_inject_defaults_true() {
        let yaml = "name: test\ninstructions: hi\n";
        let config: AgentConfig = serde_yaml::from_str(yaml).unwrap();

        assert!(config.inject_todo_instructions);
        assert!(config.inject_spawn_instructions);
    }

    #[test]
    fn from_graph_maps_agent_level_fields() {
        let yaml = formatdoc! {r#"
            name: graph_name_ignored
            description: A graph agent
            model: claude:claude-sonnet-4-6
            temperature: 0.3
            top_p: 0.8
            max_concurrent_jobs: 2
            global_tools:
              - fetch_pdf.sh
            mcp_servers:
              - pubmed-search
            conversation_starters:
              - "Start here"
            start: e
            nodes:
              e:
                id: e
                type: end
                output: done
            "#};
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();

        let config = AgentConfig::from_graph("my-agent-dir", &graph);

        assert_eq!(config.name, "my-agent-dir");
        assert_eq!(config.description, "A graph agent");
        assert_eq!(config.model_id.as_deref(), Some("claude:claude-sonnet-4-6"));
        assert_eq!(config.temperature, Some(0.3));
        assert_eq!(config.top_p, Some(0.8));
        assert_eq!(config.max_concurrent_jobs, Some(2));
        assert_eq!(config.global_tools, vec!["fetch_pdf.sh"]);
        assert_eq!(config.mcp_servers, vec!["pubmed-search"]);
        assert_eq!(config.conversation_starters, vec!["Start here"]);
    }

    #[test]
    fn from_graph_derives_can_spawn_agents_from_agent_nodes() {
        let with_agent = formatdoc! {r#"
            name: g
            start: a
            nodes:
              a:
                id: a
                type: agent
                agent: helper
                prompt: hi
                next: e
              e:
                id: e
                type: end
                output: done
            "#};
        let graph: Graph = serde_yaml::from_str(&with_agent).unwrap();
        assert!(AgentConfig::from_graph("d", &graph).can_spawn_agents);

        let no_agent =
            "name: g\nstart: x\nnodes:\n  x:\n    id: x\n    type: end\n    output: ok\n";
        let graph: Graph = serde_yaml::from_str(no_agent).unwrap();
        assert!(!AgentConfig::from_graph("d", &graph).can_spawn_agents);
    }

    #[test]
    fn from_graph_keeps_defaults_for_llm_loop_fields() {
        let yaml = "name: g\nstart: x\nnodes:\n  x:\n    id: x\n    type: end\n    output: ok\n";
        let graph: Graph = serde_yaml::from_str(yaml).unwrap();

        let config = AgentConfig::from_graph("d", &graph);

        assert!(!config.auto_continue);
        assert!(config.instructions.is_empty());
        assert!(config.documents.is_empty());
        assert!(!config.inject_todo_instructions);
        assert!(!config.inject_spawn_instructions);
        assert_eq!(config.max_auto_continues, 0);
        assert_eq!(config.summarization_threshold, 0);

        assert_eq!(
            config.max_concurrent_agents,
            default_max_concurrent_agents()
        );
        assert_eq!(config.max_agent_depth, default_max_agent_depth());
        assert_eq!(config.escalation_timeout, default_escalation_timeout());
    }

    #[test]
    fn from_graph_takes_instructions_from_the_session_chat_block() {
        let yaml = formatdoc! {r#"
            name: g
            session:
              chat:
                instructions: You are X
            start: x
            nodes:
              x:
                id: x
                type: end
                output: ok
            "#};
        let mut graph: Graph = serde_yaml::from_str(&yaml).unwrap();

        let with_block = AgentConfig::from_graph("d", &graph);
        assert_eq!(with_block.instructions, "You are X");

        graph.session = None;
        let without_block = AgentConfig::from_graph("d", &graph);
        assert_eq!(without_block.instructions, "");

        let mut with_block = serde_json::to_value(&with_block).unwrap();
        with_block["instructions"] = serde_json::Value::String(String::new());
        assert_eq!(
            with_block,
            serde_json::to_value(&without_block).unwrap(),
            "the session block changes nothing but instructions"
        );
    }

    #[test]
    fn from_graph_leaves_instructions_empty_for_a_delegating_chat_block() {
        let yaml = formatdoc! {r#"
            name: g
            session:
              chat:
                agent: helper
            start: x
            nodes:
              x:
                id: x
                type: end
                output: ok
            "#};
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();

        let config = AgentConfig::from_graph("d", &graph);

        assert_eq!(config.instructions, "");
    }

    #[test]
    fn from_graph_explicit_can_spawn_agents_enables_spawning_without_agent_nodes() {
        let yaml = formatdoc! {r#"
            name: g
            can_spawn_agents: true
            start: x
            nodes:
              x:
                id: x
                type: end
                output: ok
            "#};
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();

        assert!(AgentConfig::from_graph("d", &graph).can_spawn_agents);
    }

    #[test]
    fn from_graph_explicit_can_spawn_agents_false_wins_over_agent_nodes() {
        let yaml = formatdoc! {r#"
            name: g
            can_spawn_agents: false
            start: a
            nodes:
              a:
                id: a
                type: agent
                agent: helper
                prompt: hi
                next: e
              e:
                id: e
                type: end
                output: done
            "#};
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();

        assert!(!AgentConfig::from_graph("d", &graph).can_spawn_agents);
    }

    #[test]
    fn from_graph_propagates_explicit_agent_limits() {
        let yaml = formatdoc! {r#"
            name: g
            max_concurrent_agents: 7
            max_agent_depth: 3
            start: x
            nodes:
              x:
                id: x
                type: end
                output: ok
            "#};
        let graph: Graph = serde_yaml::from_str(&yaml).unwrap();

        let config = AgentConfig::from_graph("d", &graph);

        assert_eq!(config.max_concurrent_agents, 7);
        assert_eq!(config.max_agent_depth, 3);
    }

    #[test]
    fn agent_metadata_stub_extracts_description_from_graph_yaml() {
        let yaml = r#"
name: librarian
description: External-reference research agent.
version: "1.0"
start: triage
nodes: {}
"#;

        let meta: AgentMetadataStub = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(meta.description, "External-reference research agent.");
    }

    #[test]
    fn agent_metadata_stub_extracts_multiline_description() {
        let yaml = r#"
name: coder
description: |
  Implementation agent. Plans, implements, and runs build + tests in a
  bounded fix-loop until verified.
version: "1.0"
"#;

        let meta: AgentMetadataStub = serde_yaml::from_str(yaml).unwrap();

        assert!(meta.description.starts_with("Implementation agent."));
        assert!(meta.description.contains("bounded fix-loop"));
    }

    #[test]
    fn agent_metadata_stub_defaults_when_description_missing() {
        let yaml = "name: nameless\nversion: \"1.0\"\n";

        let meta: AgentMetadataStub = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(meta.description, "");
    }

    #[test]
    fn agent_variables_stub_extracts_variables_from_graph_yaml() {
        let yaml = r#"
name: coder
description: Implementation agent.
version: "1.0"
variables:
  - name: task
    description: The task to implement
  - name: scope
    description: Directory scope
    default: src/
start: plan
nodes: {}
"#;

        let stub: AgentVariablesStub = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(stub.variables.len(), 2);
        assert_eq!(stub.variables[0].name, "task");
        assert_eq!(stub.variables[0].description, "The task to implement");
        assert_eq!(stub.variables[0].default, None);
        assert_eq!(stub.variables[1].name, "scope");
        assert_eq!(stub.variables[1].default.as_deref(), Some("src/"));
    }

    #[test]
    fn agent_variables_stub_defaults_when_variables_missing() {
        let yaml = "name: coder\nversion: \"1.0\"\nstart: plan\nnodes: {}\n";

        let stub: AgentVariablesStub = serde_yaml::from_str(yaml).unwrap();

        assert!(stub.variables.is_empty());
    }

    #[test]
    fn rag_init_config_forwards_an_explicit_driver() {
        let node: RagNode =
            serde_yaml::from_str("documents: [\"./docs\"]\ndriver: duckdb\n").unwrap();

        assert_eq!(rag_init_config(&node).driver.as_deref(), Some("duckdb"));
    }

    /// A node that names no driver must forward `None`, which `RagInitConfig`
    /// documents as "yaml". Existing workflows therefore keep their yaml store.
    #[test]
    fn rag_init_config_leaves_the_driver_unset_by_default() {
        let node: RagNode = serde_yaml::from_str("documents: [\"./docs\"]\n").unwrap();

        assert_eq!(rag_init_config(&node).driver, None);
    }

    /// The driver must ride alongside the rest of the node's settings, not
    /// replace them.
    #[test]
    fn rag_init_config_forwards_the_other_settings_too() {
        let node: RagNode = serde_yaml::from_str(
            "documents: [\"./docs\"]\ndriver: duckdb\nchunk_size: 512\nchunk_overlap: 64\ntop_k: 7\nembedding_model: some:model\n",
        )
        .unwrap();

        let config = rag_init_config(&node);

        assert_eq!(config.driver.as_deref(), Some("duckdb"));
        assert_eq!(config.chunk_size, Some(512));
        assert_eq!(config.chunk_overlap, Some(64));
        assert_eq!(config.top_k, Some(7));
        assert_eq!(config.embedding_model.as_deref(), Some("some:model"));
    }

    #[test]
    fn interpolated_instructions_without_job_declarations_is_byte_identical_across_job_settings() {
        let agent = |max_concurrent_jobs| {
            Agent::test_new(AgentConfig {
                instructions: "hi".to_string(),
                max_concurrent_jobs,
                ..AgentConfig::default()
            })
        };

        let baseline = agent(None).interpolated_instructions();
        assert!(
            !baseline.contains(DEFAULT_JOB_INSTRUCTIONS),
            "no job guidance may be injected without job__ declarations"
        );
        assert_eq!(baseline, agent(Some(0)).interpolated_instructions());
        assert_eq!(baseline, agent(Some(7)).interpolated_instructions());

        let mut with_unrelated = agent(None);
        with_unrelated.functions.append_todo_functions();
        assert_eq!(
            baseline,
            with_unrelated.interpolated_instructions(),
            "job guidance injection must key strictly on the job__ prefix"
        );
    }

    #[test]
    fn interpolated_instructions_with_job_declarations_appends_job_guidance() {
        let config = AgentConfig {
            instructions: "hi".to_string(),
            ..AgentConfig::default()
        };
        let baseline = Agent::test_new(config.clone()).interpolated_instructions();

        let mut agent = Agent::test_new(config);
        agent.functions.append_job_functions();
        let output = agent.interpolated_instructions();

        assert!(output.contains(DEFAULT_JOB_INSTRUCTIONS));
        let expected = format!(
            "hi\n{DEFAULT_JOB_INSTRUCTIONS}{}",
            baseline.strip_prefix("hi").unwrap()
        );
        assert_eq!(output, expected);
    }

    #[test]
    fn interpolated_instructions_appendix_replaces_a_stale_roster_section() {
        let stale = format!("{TEAMMATE_ROSTER_HEADING}\nYou are `graph_agent_x_deadbeef`.");
        let fresh = format!("{TEAMMATE_ROSTER_HEADING}\nYou are `p1` (shards[0]).");
        let agent = |instructions: &str| {
            Agent::test_new(AgentConfig {
                instructions: instructions.to_string(),
                ..AgentConfig::default()
            })
        };

        let mut with_stale = agent(&format!("Be brief.\n\n{stale}\n"));
        with_stale.set_instructions_appendix(fresh.clone());
        let output = with_stale.interpolated_instructions();
        assert!(
            output.starts_with(&format!("Be brief.\n\n{fresh}")),
            "{output}"
        );
        assert_eq!(output.matches(TEAMMATE_ROSTER_HEADING).count(), 1);
        assert!(!output.contains("deadbeef"), "{output}");

        let mut empty = agent("");
        empty.set_instructions_appendix(fresh.clone());
        assert!(
            empty.interpolated_instructions().starts_with(&fresh),
            "{}",
            empty.interpolated_instructions()
        );

        let untouched = agent(&format!("Be brief.\n\n{stale}"));
        assert!(
            untouched
                .interpolated_instructions()
                .starts_with(&format!("Be brief.\n\n{stale}")),
            "{}",
            untouched.interpolated_instructions()
        );
    }

    /// The roster heading is a whole line or nothing. The operator's own
    /// text may mention it mid-sentence (`Keep the ## Teammate roster
    /// short.`) or open a line with it and keep writing (`## Teammate roster
    /// is a myth.`); neither is a roster section, so neither is cut when
    /// this run's roster is appended: the request carries both the sentence
    /// and exactly one real section, in that order.
    #[test]
    fn usage_probe_a_roster_heading_inside_a_line_is_not_a_roster_section() {
        let fresh = format!("{TEAMMATE_ROSTER_HEADING}\nYou are `p1` (shards[0]).");
        for base in [
            format!("Keep the {TEAMMATE_ROSTER_HEADING} short."),
            format!("Be brief.\n\n{TEAMMATE_ROSTER_HEADING} is a myth."),
            format!("Be brief.\n\n{TEAMMATE_ROSTER_HEADING}:\nnot a section either"),
        ] {
            let mut agent = Agent::test_new(AgentConfig {
                instructions: base.clone(),
                ..AgentConfig::default()
            });
            agent.set_instructions_appendix(fresh.clone());
            let output = agent.interpolated_instructions();
            assert!(
                output.starts_with(&format!("{base}\n\n{fresh}")),
                "the operator's sentence survives ahead of the appended roster:\n{output}"
            );
            assert_eq!(
                output.matches(TEAMMATE_ROSTER_HEADING).count(),
                2,
                "one mention in the sentence, one real section:\n{output}"
            );
        }
    }

    /// `roster_line` finds a heading only as a whole line, and the cut
    /// `without_roster` makes starts exactly there.
    #[test]
    fn roster_line_finds_the_heading_only_as_a_whole_line() {
        let section = format!("{TEAMMATE_ROSTER_HEADING}\nYou are `p1`.");
        for (text, expected) in [
            (section.clone(), Some(0)),
            (TEAMMATE_ROSTER_HEADING.to_string(), Some(0)),
            (format!("Be brief.\n\n{section}"), Some(11)),
            (
                format!("Keep the {TEAMMATE_ROSTER_HEADING} short.\n\n{section}"),
                Some(TEAMMATE_ROSTER_HEADING.len() + 18),
            ),
            (format!("Be brief.\n{section}"), None),
            (
                format!("Be brief.\n\n{TEAMMATE_ROSTER_HEADING} is a myth."),
                None,
            ),
            (format!("Be brief.\n\n{TEAMMATE_ROSTER_HEADING}:\nno"), None),
            ("Be brief.".to_string(), None),
        ] {
            assert_eq!(roster_line(&text), expected, "{text:?}");
            let kept = expected.map_or(text.as_str(), |start| &text[..start]);
            assert_eq!(without_roster(&text), kept.trim_end(), "{text:?}");
        }
    }

    /// A resumed `agent_session` re-enters a `dynamic_instructions` agent as
    /// the session's dynamic text, roster and all. That trailing section is
    /// cut whether or not this run appends a fresh one: an unseated resume
    /// is left with the stored text alone, a seated one with the stored text
    /// plus this run's section. The configured text is the operator's own and
    /// keeps a trailing section until an appendix replaces it.
    #[test]
    fn usage_probe_the_session_dynamic_text_drops_its_trailing_roster_without_an_appendix() {
        let stale = format!("{TEAMMATE_ROSTER_HEADING}\nYou are `graph_agent_x_deadbeef`.");
        let stored = format!("Be brief about cats.\n\n{stale}\n");
        let mut dynamic = Agent::test_new(AgentConfig {
            instructions: "Be brief.".to_string(),
            dynamic_instructions: true,
            ..AgentConfig::default()
        });
        dynamic
            .update_session_dynamic_instructions(Some(stored.clone()), None)
            .unwrap();

        // Built-in tool guidance follows the instructions, so the prompt is
        // judged by its head and by what it no longer carries.
        let output = dynamic.interpolated_instructions();
        assert!(
            output.starts_with("Be brief about cats."),
            "the stored dynamic text wins over the configured line and loses its roster:\n{output}"
        );
        assert!(!output.contains(TEAMMATE_ROSTER_HEADING), "{output}");
        assert!(!output.contains("deadbeef"), "{output}");

        let fresh = format!("{TEAMMATE_ROSTER_HEADING}\nYou are `p1` (shards[0]).");
        dynamic.set_instructions_appendix(fresh.clone());
        let output = dynamic.interpolated_instructions();
        assert!(
            output.starts_with(&format!("Be brief about cats.\n\n{fresh}")),
            "{output}"
        );
        assert_eq!(
            output.matches(TEAMMATE_ROSTER_HEADING).count(),
            1,
            "{output}"
        );

        // The configured text is only cut when an appendix replaces it.
        let configured = Agent::test_new(AgentConfig {
            instructions: stored.clone(),
            ..AgentConfig::default()
        });
        let output = configured.interpolated_instructions();
        assert!(output.starts_with(&stored), "{output}");
    }

    use crate::testing::TestConfigDirGuard;

    const PROBE_GLOBAL_TOOL: &str = "#!/usr/bin/env bash\n# @describe Read a file.\n# @option --path! The file\nmain() { cat \"$argc_path\"; }\n";
    const PROBE_AGENT_TOOLS: &str = "#!/usr/bin/env bash\n# @describe Agent-local tools\n\n# @cmd Probe the agent\nlocal_probe() { echo probe; }\n";
    const APPENDIX_HEADINGS: [&str; 5] = [
        "## Task Tracking",
        "## Agent Spawning System",
        "## Background Jobs",
        "## Teammate Messaging",
        "## User Interaction",
    ];

    fn unique(prefix: &str) -> String {
        // Clock plus pid plus counter: nextest runs each test in its own
        // process, and macOS clocks only resolve to the microsecond.
        static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let count = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("{prefix}_{nanos}_{}_{count}", std::process::id())
    }

    /// A graph agent on disk with one global tool (`fs_read`), one
    /// agent-local tool (`local_probe`) and the given `session:` block (or
    /// none), then initialised the way `use_agent` does it.
    async fn init_graph_agent(name: &str, session_block: &str) -> Agent {
        let tools_dir = paths::global_tools_dir();
        create_dir_all(&tools_dir).unwrap();
        fs::write(tools_dir.join("fs_read.sh"), PROBE_GLOBAL_TOOL).unwrap();

        let agent_dir = paths::agent_data_dir(name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(agent_dir.join("tools.sh"), PROBE_AGENT_TOOLS).unwrap();
        fs::write(
            agent_dir.join("graph.yaml"),
            format!(
                "name: {name}\nglobal_tools:\n  - fs_read.sh\n{session_block}start: done\nnodes:\n  done:\n    type: end\n    output: done\n"
            ),
        )
        .unwrap();

        let app_state = AppState::test_default();
        Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            name,
            create_abort_signal(),
            Arc::new(ScriptedPrompter::refusing()),
        )
        .await
        .unwrap()
    }

    fn write_memory_store() {
        let index = paths::global_memory_index_file();
        create_dir_all(index.parent().unwrap()).unwrap();
        fs::write(index, "# Memory\n").unwrap();
    }

    fn assert_block_prompt_lists_only_the_chat_set(agent: &Agent, output: &str) {
        let pool: Vec<&str> = agent
            .functions()
            .declarations()
            .iter()
            .map(|d| d.name.as_str())
            .collect();
        for expected in [
            "fs_read",
            "local_probe",
            "user__select",
            "agent__send_message",
        ] {
            assert!(pool.contains(&expected), "pool: {pool:?}");
        }
        assert!(
            output.starts_with("Tools:\n1. fs_read: Read a file."),
            "{output}"
        );
        for absent in [
            "local_probe",
            "user__",
            "todo__",
            "agent__send_message",
            "job__",
        ] {
            assert!(!output.contains(absent), "{absent} leaked into: {output}");
        }
        for heading in APPENDIX_HEADINGS {
            assert!(!output.contains(heading), "{heading} leaked into: {output}");
        }
        assert_eq!(
            output, agent.config.instructions,
            "init renders the placeholder against the same chat set"
        );
    }

    /// The init-time `{{__tools__}}` pool is the upper bound: a session that
    /// switches memory off narrows the request-time set without re-rendering
    /// the prompt.
    #[tokio::test]
    #[serial_test::serial]
    async fn block_prompt_tool_pool_is_the_upper_bound_of_the_request_time_set() {
        use crate::client::ModelData;
        use crate::config::{AppState, RequestContext, Session, WorkingMode};
        use crate::graph::session_turn::chat_tool_declarations;

        let _guard = TestConfigDirGuard::new("agent-block-prompt");
        write_memory_store();
        let name = unique("block_bound");
        let agent = init_graph_agent(
            &name,
            "session:\n  chat:\n    instructions: hi\n    memory: true\n    tools: [fs_read]\n",
        )
        .await;
        let block = agent.graph_session().unwrap().clone();
        let init_time: Vec<String> = prompt_tool_declarations(Some(&block), agent.functions())
            .iter()
            .map(|d| d.name.clone())
            .collect();
        assert_eq!(init_time[0], "fs_read");
        assert!(
            init_time.iter().any(|n| n.starts_with("memory__")),
            "{init_time:?}"
        );

        let mut session = Session::default();
        let mut data = ModelData::new("fc-model");
        data.supports_function_calling = true;
        session.set_model(Model::from_config("openai", &[data]).remove(0));
        session.set_memory(Some(false));

        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        // The block lists a tool, so engaging requires a chat model with
        // function calling; without a graph `model:` that is the context's.
        ctx.model = session.model().clone();
        let app = ctx.app.config.clone();
        ctx.use_agent(&app, &name, None, create_abort_signal())
            .await
            .unwrap();
        ctx.session = Some(session);
        assert!(!ctx.should_inject_memory());
        let model = ctx.session.as_ref().unwrap().model().clone();

        let request_time: Vec<String> = chat_tool_declarations(&mut ctx, &block, &model)
            .unwrap()
            .into_iter()
            .map(|d| d.name)
            .collect();

        assert_eq!(request_time, ["fs_read"]);
        assert!(init_time.len() > request_time.len());
        assert!(request_time.iter().all(|n| init_time.contains(n)));
    }

    /// The pool holds the mesh tools only while the mesh is on for the
    /// agent, so the init-time prompt lists every one it holds.
    #[tokio::test]
    #[serial_test::serial]
    async fn block_prompt_tool_pool_lists_the_mesh_tools_the_pool_holds() {
        let _guard = TestConfigDirGuard::new("agent-block-prompt");
        write_memory_store();
        let mut agent = init_graph_agent(
            &unique("block_mesh"),
            "session:\n  chat:\n    instructions: hi\n    tools: [fs_read]\n",
        )
        .await;
        let block = agent.graph_session().unwrap().clone();
        let without_mesh: Vec<String> = prompt_tool_declarations(Some(&block), agent.functions())
            .iter()
            .map(|d| d.name.clone())
            .collect();
        assert_eq!(without_mesh, ["fs_read"]);

        agent.functions_mut().append_mesh_functions();

        let with_mesh: Vec<String> = prompt_tool_declarations(Some(&block), agent.functions())
            .iter()
            .map(|d| d.name.clone())
            .collect();
        assert_eq!(with_mesh[0], "fs_read");
        assert!(with_mesh.iter().any(|n| n == "mesh__send"), "{with_mesh:?}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn block_agent_prompt_lists_only_the_chat_tools_and_skips_builtin_guidance() {
        let _guard = TestConfigDirGuard::new("agent-block-prompt");
        write_memory_store();
        let agent = init_graph_agent(
            &unique("block_prompt"),
            "session:\n  chat:\n    instructions: \"Tools:\\n{{__tools__}}\"\n    tools: [fs_read, local_probe]\n",
        )
        .await;
        assert!(
            agent
                .functions()
                .declarations()
                .iter()
                .any(|d| d.name.starts_with("memory__")),
            "the pool carries memory tools the block did not enable"
        );

        let output = agent.interpolated_instructions();

        assert_block_prompt_lists_only_the_chat_set(&agent, &output);
        assert_eq!(output, "Tools:\n1. fs_read: Read a file.");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn block_agent_prompt_lists_memory_tools_when_the_block_enables_them() {
        let _guard = TestConfigDirGuard::new("agent-block-prompt");
        write_memory_store();
        let agent = init_graph_agent(
            &unique("block_memory"),
            "session:\n  chat:\n    instructions: \"Tools:\\n{{__tools__}}\"\n    memory: true\n    tools: [fs_read]\n",
        )
        .await;

        let output = agent.interpolated_instructions();

        assert_block_prompt_lists_only_the_chat_set(&agent, &output);
        assert!(output.contains("2. memory__"), "{output}");
        assert!(output.contains("memory__read: "), "{output}");
    }

    #[tokio::test]
    #[serial_test::serial]
    async fn block_less_graph_agent_prompt_keeps_the_builtin_guidance() {
        let _guard = TestConfigDirGuard::new("agent-block-prompt");
        let agent = init_graph_agent(&unique("no_block"), "").await;
        assert!(agent.graph_session().is_none());

        assert_eq!(
            agent.interpolated_instructions(),
            format!(
                "\n{DEFAULT_JOB_INSTRUCTIONS}{DEFAULT_TEAMMATE_INSTRUCTIONS}{DEFAULT_USER_INTERACTION_INSTRUCTIONS}"
            )
        );
    }

    /// Under the full-screen UI the RAG question is a confirm through
    /// the prompter; declining it starts the agent without its
    /// knowledge base.
    #[tokio::test]
    #[serial_test::serial]
    async fn declining_the_rag_confirm_under_the_tui_starts_without_rag() {
        let _guard = TestConfigDirGuard::new("agent-rag-confirm");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let name = unique("rag_confirm");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\ndocuments:\n  - notes.md\n"),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
        let agent = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::clone(&prompter) as Arc<dyn Prompter>,
        )
        .await
        .unwrap();

        assert!(agent.rag().is_none());
        let [req] = prompter.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(req.question, "The agent has documents attached, init RAG?");
        assert_eq!(req.default, Some(json!(true)));
    }

    /// Closing the optional RAG question cancels the agent init; only a
    /// "no" starts the agent without its knowledge base.
    #[tokio::test]
    #[serial_test::serial]
    async fn cancelling_the_rag_confirm_cancels_the_agent_init() {
        let _guard = TestConfigDirGuard::new("agent-rag-cancel");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let name = unique("rag_cancel");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\ndocuments:\n  - notes.md\n"),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Cancelled]));
        let err = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::clone(&prompter) as Arc<dyn Prompter>,
        )
        .await
        .unwrap_err();

        assert!(crate::prompt::PromptCancelled::caused(&err));
        assert_eq!(err.to_string(), "Operation was canceled by the user");
        let [req] = prompter.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(req.question, "The agent has documents attached, init RAG?");
    }

    /// Accepting the RAG question under the full-screen UI goes on to
    /// build the knowledge base through the same prompter: its first
    /// question is the embedding model, a closed select. Building the
    /// base itself needs an embedding model to call, so the pin answers
    /// that select with an option it does not offer and stops there.
    #[tokio::test]
    #[serial_test::serial]
    async fn accepting_the_rag_confirm_under_the_tui_goes_on_to_build_the_knowledge_base() {
        let _guard = TestConfigDirGuard::new("agent-rag-accept");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let name = unique("rag_accept");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\ndocuments:\n  - notes.md\n"),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let prompter = Arc::new(ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(true),
            PromptAnswer::Selected("not-an-offered-model".to_string()),
        ]));
        let err = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::clone(&prompter) as Arc<dyn Prompter>,
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("is not one of the offered options"),
            "{err}"
        );
        let [confirm, select] = prompter.requests().try_into().unwrap();
        assert_eq!(confirm.action, PromptAction::Confirm);
        assert_eq!(
            confirm.question,
            "The agent has documents attached, init RAG?"
        );
        assert_eq!(select.action, PromptAction::Select);
        assert_eq!(select.question, "Select embedding model:");
        assert!(select.closed);
        assert!(!select.options.is_empty());
    }

    /// Without a terminal the RAG question is skipped rather than
    /// refused: the agent starts without its knowledge base and nothing
    /// is asked.
    #[tokio::test]
    #[serial_test::serial]
    async fn without_a_terminal_the_rag_question_is_skipped_and_the_agent_starts() {
        let _guard = TestConfigDirGuard::new("agent-rag-no-tty");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let name = unique("rag_no_tty");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\ndocuments:\n  - notes.md\n"),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let prompter = Arc::new(ScriptedPrompter::refusing());
        let agent = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::clone(&prompter) as Arc<dyn Prompter>,
        )
        .await
        .unwrap();

        assert!(agent.rag().is_none());
        assert!(prompter.requests().is_empty());
    }

    /// Off the UI, a terminal on stdout is enough to ask the RAG question:
    /// with stdin piped, accepting it still builds the knowledge base and
    /// the agent's `rag.sync.*` hooks fire.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial_test::serial]
    async fn with_piped_stdin_the_rag_question_is_asked_and_the_sync_hooks_fire() {
        let _guard = TestConfigDirGuard::new("agent-rag-piped-stdin");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _stdout_tty = crate::config::conflict::prompt_script::install(&[]);
        let _stdin = testing::pipe_stdin();
        let _sink = crate::hooks::test_sink::install();
        crate::hooks::test_sink::drain();
        let marker = "agent-rag-piped-h3k";
        let name = unique("rag_piped");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(agent_dir.join("notes.md"), "").unwrap();
        let hooks: String = ["started", "completed", "failed"]
            .iter()
            .map(|event| {
                format!(
                    "  rag.sync.{event}:\n    - name: {marker}-{event}\n      command: \"true\"\n"
                )
            })
            .collect();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\ndocuments:\n  - notes.md\nhooks:\n{hooks}"),
        )
        .unwrap();

        let mut client = crate::client::ClientConfig::default();
        if let crate::client::ClientConfig::OpenAIConfig(config) = &mut client {
            config.name = Some("test-seeded".to_string());
            let mut embedder = crate::client::ModelData::new("test-embedder");
            embedder.model_type = "embedding".to_string();
            config.models = vec![embedder];
        }
        let mut app_state = AppState::test_default();
        app_state.config = Arc::new(AppConfig {
            clients: vec![client],
            rag_embedding_model: Some("test-seeded:test-embedder".to_string()),
            rag_chunk_size: Some(1000),
            rag_chunk_overlap: Some(100),
            ..Default::default()
        });
        let mut answers = vec![PromptAnswer::Confirmed(true)];
        if cfg!(not(target_env = "musl")) {
            let yaml_row = "yaml:   portable, in-memory HNSW; usable from several Coyote processes at once (default)";
            answers.push(PromptAnswer::Selected(yaml_row.to_string()));
        }
        let prompter = Arc::new(ScriptedPrompter::new(answers));

        let agent = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::clone(&prompter) as Arc<dyn Prompter>,
        )
        .await
        .unwrap();

        assert!(agent.rag().is_some());
        assert_eq!(
            prompter.requests()[0].question,
            "The agent has documents attached, init RAG?"
        );
        let fired: Vec<String> = crate::hooks::test_sink::drain()
            .into_iter()
            .map(|capture| capture.hook_name)
            .filter(|hook| hook.starts_with(marker))
            .collect();
        assert_eq!(
            fired,
            [format!("{marker}-started"), format!("{marker}-completed")]
        );
    }

    /// With no human attached the optional RAG question cannot be
    /// answered; the agent starts without its knowledge base instead of
    /// failing on the refusal.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_headless_run_with_documents_starts_without_rag_instead_of_failing() {
        let _guard = TestConfigDirGuard::new("agent-rag-headless");
        let _script = crate::config::conflict::prompt_script::install(&[]);
        let name = unique("rag_headless");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: hi\ndocuments:\n  - notes.md\n"),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let agent = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::new(HeadlessPrompter),
        )
        .await
        .unwrap();

        assert!(agent.rag().is_none());
    }

    /// A graph's rag node whose knowledge base is not built asks the same
    /// way; declining is fatal because the graph cannot run without it.
    #[tokio::test]
    #[serial_test::serial]
    async fn declining_a_rag_node_confirm_under_the_tui_fails_the_init() {
        let _guard = TestConfigDirGuard::new("agent-rag-node-confirm");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let name = unique("rag_node_confirm");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("graph.yaml"),
            format!(
                "name: {name}\nstart: lookup\nnodes:\n  lookup:\n    type: rag\n    documents: [notes.md]\n    next: done\n  done:\n    type: end\n    output: done\n"
            ),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]));
        let err = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::clone(&prompter) as Arc<dyn Prompter>,
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string()
                .contains("rag node 'lookup' but its RAG was not initialized"),
            "{err:#}"
        );
        let [req] = prompter.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(
            req.question,
            "Initialize RAG knowledge base for rag node 'lookup'?"
        );
        assert_eq!(req.default, Some(json!(true)));
    }

    /// Closing the rag node question is not a decline either way: the
    /// init fails on the cancellation, named with the node it was for.
    #[tokio::test]
    #[serial_test::serial]
    async fn cancelling_a_rag_node_confirm_under_the_tui_fails_the_init() {
        let _guard = TestConfigDirGuard::new("agent-rag-node-cancel");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let name = unique("rag_node_cancel");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("graph.yaml"),
            format!(
                "name: {name}\nstart: lookup\nnodes:\n  lookup:\n    type: rag\n    documents: [notes.md]\n    next: done\n  done:\n    type: end\n    output: done\n"
            ),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Cancelled]));
        let err = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::clone(&prompter) as Arc<dyn Prompter>,
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!("rag node 'lookup' of agent '{name}' needs its knowledge base built")
        );
        assert_eq!(
            err.root_cause().to_string(),
            "Operation was canceled by the user"
        );
        let [req] = prompter.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(
            req.question,
            "Initialize RAG knowledge base for rag node 'lookup'?"
        );
    }

    /// Without a terminal an unbuilt rag node is refused in the shared
    /// shape, naming the node fields that would make the question moot,
    /// and nothing is asked.
    #[tokio::test]
    #[serial_test::serial]
    async fn without_a_terminal_an_unbuilt_rag_node_is_refused_without_asking() {
        let _guard = TestConfigDirGuard::new("agent-rag-node-no-tty");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install_non_interactive();
        let name = unique("rag_node_no_tty");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("graph.yaml"),
            format!(
                "name: {name}\nstart: lookup\nnodes:\n  lookup:\n    type: rag\n    documents: [notes.md]\n    next: done\n  done:\n    type: end\n    output: done\n"
            ),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let prompter = Arc::new(ScriptedPrompter::refusing());
        let err = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::clone(&prompter) as Arc<dyn Prompter>,
        )
        .await
        .unwrap_err();

        let message = err.to_string();
        assert!(
            message.starts_with(
                "Refusing to build the knowledge base for rag node 'lookup' of agent '"
            ),
            "got: {message}"
        );
        assert!(
            message.contains(
                "non-interactively. Re-run in a terminal, or set `embedding_model`, \
                 `chunk_size`, and `chunk_overlap` on the node."
            ),
            "got: {message}"
        );
        assert!(prompter.requests().is_empty());
    }

    /// With a terminal but no human the rag node confirm is refused; the
    /// refusal names the node and agent so a log reader knows what to
    /// build.
    #[tokio::test]
    #[serial_test::serial]
    async fn a_headless_run_with_an_unbuilt_rag_node_names_the_node_in_the_refusal() {
        let _guard = TestConfigDirGuard::new("agent-rag-node-headless");
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = crate::config::conflict::prompt_script::install(&[]);
        let name = unique("rag_node_headless");
        let agent_dir = paths::agent_data_dir(&name);
        create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("graph.yaml"),
            format!(
                "name: {name}\nstart: lookup\nnodes:\n  lookup:\n    type: rag\n    documents: [notes.md]\n    next: done\n  done:\n    type: end\n    output: done\n"
            ),
        )
        .unwrap();

        let app_state = AppState::test_default();
        let err = Agent::init(
            &app_state.config,
            &app_state,
            &Model::default(),
            false,
            &name,
            create_abort_signal(),
            Arc::new(HeadlessPrompter),
        )
        .await
        .unwrap_err();

        assert!(NeedsHuman::caused(&err), "{err:#}");
        assert!(
            format!("{err:#}").contains(&format!(
                "rag node 'lookup' of agent '{name}' needs its knowledge base built"
            )),
            "{err:#}"
        );
    }

    fn fixture(entries: &[(&str, &str)]) -> Vec<(String, String)> {
        entries
            .iter()
            .map(|(name, content)| (name.to_string(), content.to_string()))
            .collect()
    }

    #[test]
    #[serial_test::serial]
    fn agent_hooks_prompt_mode_asks_per_conflict_and_honors_sticky() {
        use crate::config::conflict::prompt_script;

        let _guard = TestConfigDirGuard::new("agent-hooks-prompt");
        let shipped = fixture(&[("a.sh", "new content\n"), ("b.sh", "new content\n")]);
        let dir = paths::agents_data_dir().join("probe").join("hooks");
        create_dir_all(&dir).unwrap();
        fs::write(dir.join("a.sh"), "local a").unwrap();
        fs::write(dir.join("b.sh"), "local b").unwrap();

        // First conflict answered per-file, second by the sticky replace-all.
        let script = prompt_script::install(&["replace-all"]);
        let mut sticky = StickyMode::None;
        install_and_reconcile_agent_hooks(
            "probe",
            &shipped,
            InstallMode::Prompt,
            &mut sticky,
            &prompt_script::Scripted,
        )
        .unwrap();
        assert_eq!(prompt_script::prompts_asked(), 1);
        assert_eq!(read_to_string(dir.join("a.sh")).unwrap(), "new content\n");
        assert_eq!(read_to_string(dir.join("b.sh")).unwrap(), "new content\n");
        assert_eq!(sticky, StickyMode::ReplaceAll);
        assert_eq!(
            read_to_string(dir.join(builtin_manifest::BUILTIN_MANIFEST_FILE)).unwrap(),
            "a.sh\nb.sh\n"
        );
        drop(script);

        // A sticky mode carried in from an earlier location suppresses all
        // prompting: `--install-builtins hooks` shares one sticky scope
        // across the global, role, and agent hook locations.
        fs::write(dir.join("a.sh"), "local again").unwrap();
        let script = prompt_script::install(&[]);
        let mut sticky = StickyMode::KeepAll;
        install_and_reconcile_agent_hooks(
            "probe",
            &shipped,
            InstallMode::Prompt,
            &mut sticky,
            &prompt_script::Scripted,
        )
        .unwrap();
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(read_to_string(dir.join("a.sh")).unwrap(), "local again");
        drop(script);
    }

    #[test]
    #[serial_test::serial]
    fn agent_hooks_reconcile_adds_updates_and_drops_within_a_shipped_agent() {
        let _guard = TestConfigDirGuard::new("agent-hooks-reconcile");
        let dir = paths::agents_data_dir().join("probe").join("hooks");

        install_and_reconcile_agent_hooks(
            "probe",
            &fixture(&[("keep.sh", "v1\n"), ("drop.sh", "#!/bin/sh\n")]),
            InstallMode::Skip,
            &mut StickyMode::None,
            &Scripted,
        )
        .unwrap();
        fs::write(dir.join("user.sh"), "user-owned").unwrap();

        install_and_reconcile_agent_hooks(
            "probe",
            &fixture(&[("keep.sh", "v2\n"), ("added.sh", "#!/bin/sh\n")]),
            InstallMode::Force,
            &mut StickyMode::None,
            &Scripted,
        )
        .unwrap();

        assert_eq!(
            read_to_string(dir.join("keep.sh")).unwrap(),
            "v2\n",
            "a still-shipped hook updates under Force"
        );
        assert_eq!(
            read_to_string(dir.join("added.sh")).unwrap(),
            "#!/bin/sh\n",
            "a newly shipped hook is added"
        );
        assert!(
            !dir.join("drop.sh").exists(),
            "a dropped hook reconciles away"
        );
        assert_eq!(
            read_to_string(dir.join("user.sh")).unwrap(),
            "user-owned",
            "user files in the same dir survive"
        );
        assert_eq!(
            read_to_string(dir.join(builtin_manifest::BUILTIN_MANIFEST_FILE)).unwrap(),
            "added.sh\nkeep.sh\n"
        );
    }

    #[test]
    #[serial_test::serial]
    fn install_builtin_agent_hooks_reconciles_hookless_bundled_agents() {
        let _guard = TestConfigDirGuard::new("agent-hooks-hookless");
        let agent = AgentAssets::iter()
            .filter_map(|file| {
                file.as_ref()
                    .split_once('/')
                    .map(|(agent, _)| agent.to_string())
            })
            .find(|agent| {
                !AgentAssets::iter().any(|file| {
                    parse_direct_hook_path(file.as_ref())
                        .is_some_and(|(hook_agent, _)| hook_agent == agent)
                })
            })
            .expect("at least one bundled agent ships no hooks");
        let dir = paths::agents_data_dir().join(&agent).join("hooks");
        // A manifest-owned hook left over from a release that shipped it.
        install_and_reconcile_agent_hooks(
            &agent,
            &fixture(&[("stale.sh", "#!/bin/sh\n")]),
            InstallMode::Skip,
            &mut StickyMode::None,
            &Scripted,
        )
        .unwrap();
        fs::write(dir.join("user.sh"), "user-owned").unwrap();

        Agent::install_builtin_agent_hooks(InstallMode::Skip, &mut StickyMode::None, &Scripted)
            .unwrap();

        assert!(
            !dir.join("stale.sh").exists(),
            "a still-bundled agent with no hook assets must reconcile its hooks dir"
        );
        assert_eq!(read_to_string(dir.join("user.sh")).unwrap(), "user-owned");
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn sweep_removed_agent_hooks_never_follows_symlinked_agent_dirs() {
        let guard = TestConfigDirGuard::new("agent-sweep-symlink");
        let real = guard.path.join("agent-elsewhere");
        let hooks = real.join("hooks");
        create_dir_all(&hooks).unwrap();
        fs::write(
            hooks.join(builtin_manifest::BUILTIN_MANIFEST_FILE),
            "shipped.sh\n",
        )
        .unwrap();
        fs::write(hooks.join("shipped.sh"), "stale").unwrap();
        create_dir_all(paths::agents_data_dir()).unwrap();
        std::os::unix::fs::symlink(&real, paths::agents_data_dir().join("linked")).unwrap();

        sweep_removed_agent_hooks(&HashMap::new());

        assert!(
            hooks.join("shipped.sh").exists(),
            "the sweep must never follow a symlinked agent dir"
        );
        assert!(hooks.join(builtin_manifest::BUILTIN_MANIFEST_FILE).exists());
    }

    use crate::config::reserved_agents::{
        BuiltinAgentSource, BuiltinSourceGuard, ENVOY_AGENT_NAME, ENVOY_BUILTIN_DESCRIPTION,
        RESERVED_AGENT_NAMES,
    };
    use crate::testing::{EnvVarGuard, install_log_collector, warn_snapshot};

    const SHADOW_MARKER: &str = "shadow-model-XYZ";

    /// Unlike `reserved_agents::FixedDirSource`, this one also answers
    /// `description`, so tests can tell a source-provided description from
    /// the built-in default.
    struct FixedDirSource(PathBuf);

    impl BuiltinAgentSource for FixedDirSource {
        fn agent_dir(&self, _name: &str) -> Option<PathBuf> {
            Some(self.0.clone())
        }

        fn description(&self, _name: &str) -> Option<String> {
            Some("description from source".to_string())
        }
    }

    fn run_async<F: Future>(f: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn write_shadow_envoy_config(extra: &str) {
        let shadow = paths::agents_data_dir().join("envoy");
        create_dir_all(&shadow).unwrap();
        fs::write(
            shadow.join(CONFIG_FILE_NAME),
            format!("name: envoy\ninstructions: hi\nmodel: {SHADOW_MARKER}\n{extra}"),
        )
        .unwrap();
    }

    fn init_envoy() -> Result<Agent> {
        init_named("envoy")
    }

    fn init_named(name: &str) -> Result<Agent> {
        let ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let app_config = Arc::clone(&ctx.app.config);
        let model = ctx.current_model().clone();
        run_async(Agent::init(
            app_config.as_ref(),
            ctx.app.as_ref(),
            &model,
            false,
            name,
            create_abort_signal(),
            Arc::new(crate::prompt::ScriptedPrompter::refusing()),
        ))
    }

    #[test]
    #[serial_test::serial]
    fn reserved_agent_shadow_config_is_refused() {
        let _guard = TestConfigDirGuard::new("reserved-shadow");
        let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        write_shadow_envoy_config("");

        let err = init_envoy().expect_err("shadow config must not load");

        assert!(err.downcast_ref::<BuiltinAgentUnavailable>().is_some());
        assert!(err.to_string().contains("built in"), "{err}");
        assert!(!format!("{err:?}").contains(SHADOW_MARKER));
    }

    #[test]
    #[serial_test::serial]
    fn path_shaped_agent_names_never_reach_shadow_config() {
        let _guard = TestConfigDirGuard::new("reserved-path-shaped");
        let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        write_shadow_envoy_config("");

        let err = init_named("envoy/").expect_err("trailing separator must be refused");
        assert!(!format!("{err:?}").contains(SHADOW_MARKER));

        let err = init_named("../evil").expect_err("parent traversal must be refused");
        assert!(err.to_string().contains("is invalid"), "{err}");
        assert!(!format!("{err:?}").contains(SHADOW_MARKER));
    }

    #[test]
    fn validate_agent_name_accepts_only_single_components() {
        for name in ["envoy", "my-agent", "agent_2", ".hidden"] {
            validate_agent_name(name).unwrap_or_else(|e| panic!("{name}: {e}"));
        }
        for name in [
            "",
            ".",
            "..",
            "./envoy",
            "envoy/",
            "envoy\\",
            "x/../envoy",
            "a/b",
        ] {
            assert!(
                validate_agent_name(name).is_err(),
                "{name:?} must be invalid"
            );
        }
    }

    #[test]
    #[serial_test::serial]
    fn reserved_agent_resolves_through_registered_source() {
        let guard = TestConfigDirGuard::new("reserved-source");
        let dir = guard.path.join("builtin-envoy");
        create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(CONFIG_FILE_NAME),
            "name: envoy\ninstructions: from-builtin-source\n",
        )
        .unwrap();
        let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(dir.clone())));
        write_shadow_envoy_config("");

        let agent = init_envoy().unwrap();

        assert!(agent.config.instructions.contains("from-builtin-source"));
        assert!(!format!("{:?}", agent.config).contains(SHADOW_MARKER));

        let agent = init_named("En-Voy").unwrap();

        assert_eq!(agent.name(), ENVOY_AGENT_NAME);
        assert!(agent.config.instructions.contains("from-builtin-source"));
        assert!(!format!("{:?}", agent.config).contains(SHADOW_MARKER));
    }

    #[test]
    #[serial_test::serial]
    fn a_builtin_never_loads_or_inits_a_rag() {
        let guard = TestConfigDirGuard::new("reserved-no-rag");
        let dir = guard.path.join("builtin-envoy");
        create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(CONFIG_FILE_NAME),
            "name: envoy\ninstructions: from-builtin-source\n",
        )
        .unwrap();
        let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(dir)));
        let rag_path = paths::agent_rag_file("envoy", DEFAULT_AGENT_NAME);
        create_dir_all(rag_path.parent().unwrap()).unwrap();
        fs::write(&rag_path, "not: [valid\n").unwrap();

        let agent = init_envoy().unwrap();

        assert!(agent.rag().is_none());
    }

    #[test]
    #[serial_test::serial]
    fn reserved_agent_registered_inside_user_agents_dir_is_refused() {
        let _guard = TestConfigDirGuard::new("reserved-inside-user-dir");
        let dir = paths::agents_data_dir().join("envoy");
        let _data_dir = EnvVarGuard::set("ENVOY_DATA_DIR", &dir);
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(dir)));
        write_shadow_envoy_config("");

        let err = init_envoy().expect_err("a dir inside the user agents dir must be refused");

        assert!(
            err.to_string().contains("inside the user agents dir"),
            "{err}"
        );
        assert!(!format!("{err:?}").contains(SHADOW_MARKER));
    }

    #[test]
    #[serial_test::serial]
    fn reserved_agent_init_ignores_env_overrides() {
        let guard = TestConfigDirGuard::new("reserved-env-ignored");
        let dir = guard.path.join("builtin-envoy");
        create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(CONFIG_FILE_NAME),
            "name: envoy\ninstructions: from-builtin-source\n",
        )
        .unwrap();
        let shadow = paths::agents_data_dir().join("envoy");
        let _data_dir = EnvVarGuard::set("ENVOY_DATA_DIR", &shadow);
        let _config_file = EnvVarGuard::set("ENVOY_CONFIG_FILE", shadow.join(CONFIG_FILE_NAME));
        let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(dir)));
        write_shadow_envoy_config("");

        let agent = init_envoy().unwrap();

        assert!(agent.config.instructions.contains("from-builtin-source"));
        assert!(!format!("{:?}", agent.config).contains(SHADOW_MARKER));
    }

    #[test]
    #[serial_test::serial]
    fn reserved_agent_description_never_reads_shadow_config() {
        let _guard = TestConfigDirGuard::new("reserved-description");
        let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        write_shadow_envoy_config("description: shadow description\n");

        assert_eq!(load_agent_description("envoy"), ENVOY_BUILTIN_DESCRIPTION);

        let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(PathBuf::from("unused"))));
        assert_eq!(load_agent_description("envoy"), "description from source");
    }

    #[test]
    #[serial_test::serial]
    fn reserved_agent_variables_never_read_shadow_config() {
        let guard = TestConfigDirGuard::new("reserved-variables");
        let _data_dir = EnvVarGuard::unset("ENVOY_DATA_DIR");
        let _config_file = EnvVarGuard::unset("ENVOY_CONFIG_FILE");
        write_shadow_envoy_config("variables:\n  - name: leaked\n    description: leaked\n");

        assert!(load_agent_variables("envoy").is_empty());

        let dir = guard.path.join("builtin-envoy");
        create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(CONFIG_FILE_NAME),
            "name: envoy\ninstructions: hi\nvariables:\n  - name: peer\n    description: peer\n",
        )
        .unwrap();
        let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(dir)));

        let names: Vec<String> = load_agent_variables("Envoy")
            .into_iter()
            .map(|v| v.name)
            .collect();
        assert_eq!(names, vec!["peer".to_string()]);
    }

    fn reserved_envoy_warnings() -> Vec<String> {
        warn_snapshot()
            .into_iter()
            .filter(|m| {
                m.starts_with("Ignoring bundled agent file")
                    && m.contains("'envoy'")
                    && m.contains("reserved")
            })
            .collect()
    }

    #[test]
    #[serial_test::serial]
    fn install_agent_files_skips_reserved_agent_names() {
        install_log_collector();
        let _guard = TestConfigDirGuard::new("install-reserved");
        let before = reserved_envoy_warnings().len();
        let files = vec![
            (
                "envoy/config.yaml".to_string(),
                b"name: envoy\ninstructions: hi\n".to_vec(),
            ),
            ("Envoy/hooks/pre.sh".to_string(), b"#!/bin/sh\n".to_vec()),
            ("envoy".to_string(), b"name: envoy\n".to_vec()),
            (
                "probe-agent/config.yaml".to_string(),
                b"name: probe-agent\ninstructions: hi\n".to_vec(),
            ),
        ];

        install_agent_files(files, InstallMode::Skip, &Scripted).unwrap();

        assert!(
            paths::agents_data_dir()
                .join("probe-agent")
                .join(CONFIG_FILE_NAME)
                .exists()
        );
        assert!(
            !paths::agents_data_dir().join("envoy").exists(),
            "neither an envoy dir nor a bare envoy file may be installed"
        );
        assert!(!paths::agents_data_dir().join("Envoy").exists());
        let warns = reserved_envoy_warnings();
        assert_eq!(
            warns.len(),
            before + 1,
            "one warning per reserved agent, not per file: {warns:?}"
        );
        assert_eq!(
            warns[before],
            "Ignoring bundled agent file envoy/config.yaml: the agent name 'envoy' is reserved \
             for the built-in agent 'envoy'"
        );
    }

    #[test]
    fn bundled_agent_assets_contain_no_reserved_names() {
        assert!(
            AgentAssets::iter().all(|f| f.split('/').next().and_then(reserved_agent).is_none()),
            "bundled agent assets must never ship under a reserved agent name"
        );
    }

    #[test]
    #[serial_test::serial]
    fn install_agent_hook_files_skips_reserved_agent_names() {
        install_log_collector();
        let _guard = TestConfigDirGuard::new("install-hooks-reserved");
        let before = reserved_envoy_warnings().len();
        let files = vec![
            ("envoy/hooks/pre.sh".to_string(), b"#!/bin/sh\n".to_vec()),
            ("Envoy/hooks/post.sh".to_string(), b"#!/bin/sh\n".to_vec()),
            (
                "probe-agent/hooks/pre.sh".to_string(),
                b"#!/bin/sh\n".to_vec(),
            ),
        ];

        install_agent_hook_files(files, InstallMode::Skip, &mut StickyMode::None, &Scripted)
            .unwrap();

        assert!(
            paths::agents_data_dir()
                .join("probe-agent")
                .join("hooks")
                .join("pre.sh")
                .exists()
        );
        assert!(!paths::agents_data_dir().join("envoy").exists());
        assert!(!paths::agents_data_dir().join("Envoy").exists());
        let warns = reserved_envoy_warnings();
        assert_eq!(
            warns.len(),
            before + 1,
            "one warning per reserved agent, not per file: {warns:?}"
        );
    }

    fn write_agent_config(name: &str, extra: &str) {
        let dir = paths::agents_data_dir().join(name);
        create_dir_all(&dir).unwrap();
        fs::write(
            dir.join(CONFIG_FILE_NAME),
            format!("name: {name}\ninstructions: hi\n{extra}"),
        )
        .unwrap();
    }

    #[test]
    #[serial_test::serial]
    fn list_agents_drops_reserved_directories() {
        let _guard = TestConfigDirGuard::new("list-reserved");
        write_agent_config("envoy", "");
        write_agent_config("Envoy", "");
        write_agent_config("other", "");

        assert_eq!(list_agents(), vec!["other".to_string()]);
        let names: Vec<String> = list_agents_with_descriptions()
            .into_iter()
            .map(|(name, _)| name)
            .collect();
        assert_eq!(names, vec!["other".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    #[serial_test::serial]
    fn list_agents_skips_names_validate_agent_name_rejects() {
        let _guard = TestConfigDirGuard::new("list-invalid-names");
        let agents_dir = paths::agents_data_dir();
        create_dir_all(agents_dir.join("good")).unwrap();
        create_dir_all(agents_dir.join("bad\\name")).unwrap();

        assert_eq!(list_agents(), vec!["good".to_string()]);
    }

    #[test]
    #[serial_test::serial]
    fn list_agents_for_humans_appends_builtin_without_agents_dir() {
        let _guard = TestConfigDirGuard::new("humans-fresh");
        assert!(!paths::agents_data_dir().exists());

        let listings = list_agents_for_humans();

        assert_eq!(listings.len(), RESERVED_AGENT_NAMES.len());
        let envoy = listings
            .iter()
            .find(|l| l.name == ENVOY_AGENT_NAME)
            .unwrap();
        assert!(envoy.builtin);
        assert_eq!(envoy.description, ENVOY_BUILTIN_DESCRIPTION);
        assert_eq!(
            envoy.help_text(),
            format!("(built-in) {ENVOY_BUILTIN_DESCRIPTION}")
        );
        assert_eq!(envoy.list_line(), "envoy  (built-in)");
    }

    #[test]
    #[serial_test::serial]
    fn list_agents_for_humans_uses_registered_source_description() {
        let _guard = TestConfigDirGuard::new("humans-source");
        let _source = BuiltinSourceGuard::new(Arc::new(FixedDirSource(PathBuf::from("unused"))));

        let listings = list_agents_for_humans();

        assert_eq!(listings.len(), RESERVED_AGENT_NAMES.len());
        let envoy = listings
            .iter()
            .find(|l| l.name == ENVOY_AGENT_NAME)
            .unwrap();
        assert_eq!(envoy.description, "description from source");
    }

    #[test]
    #[serial_test::serial]
    fn list_agents_for_humans_ignores_shadow_reserved_dir() {
        let _guard = TestConfigDirGuard::new("humans-shadow");
        write_agent_config("envoy", "description: shadow-desc-XYZ\n");
        write_agent_config("other", "description: other-desc\n");

        let listings = list_agents_for_humans();

        let names: Vec<&str> = listings.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, vec!["other", "envoy"]);
        let envoy = listings.iter().find(|l| l.name == "envoy").unwrap();
        assert!(envoy.builtin);
        assert!(!envoy.description.contains("shadow-desc-XYZ"));
        let other = listings.iter().find(|l| l.name == "other").unwrap();
        assert!(!other.builtin);
        assert_eq!(other.help_text(), "other-desc");
        assert_eq!(other.list_line(), "other");
    }

    #[test]
    fn agent_listing_help_text_for_builtin_without_description() {
        let listing = AgentListing {
            name: "envoy".to_string(),
            description: String::new(),
            builtin: true,
        };
        assert_eq!(listing.help_text(), "(built-in)");
    }

    /// An agent whose `_instructions` tool writes `text` as its output.
    #[cfg(unix)]
    fn agent_with_instructions_tool(name: &str, text: &str) -> Agent {
        use std::os::unix::fs::PermissionsExt;
        let bin = paths::agent_bin_dir(name);
        std::fs::create_dir_all(&bin).unwrap();
        let tool = bin.join(name);
        std::fs::write(
            &tool,
            format!("#!/usr/bin/env bash\nprintf '%s' '{text}' > \"$LLM_OUTPUT\"\n"),
        )
        .unwrap();
        std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o755)).unwrap();
        Agent::test_new(AgentConfig {
            name: name.to_string(),
            ..AgentConfig::default()
        })
    }

    /// On a multi-thread runtime's worker the tool runs through
    /// `block_in_place`, and its output comes back as the instructions.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_instructions_fn_returns_the_tool_output_on_a_multi_thread_worker() {
        let _guard = testing::TestConfigDirGuard::new("agent-instructions-mt");
        let agent = agent_with_instructions_tool("probe-mt", "You are the mt probe x7x.");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let instructions = runtime
            .block_on(
                async move { tokio::spawn(async move { agent.run_instructions_fn(None) }).await },
            )
            .unwrap()
            .unwrap();
        assert_eq!(instructions, "You are the mt probe x7x.");
    }

    /// On a current-thread runtime `block_in_place` would panic, so the
    /// tool runs on the calling thread and still gives its output back.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn run_instructions_fn_returns_the_tool_output_on_a_current_thread_runtime() {
        let _guard = testing::TestConfigDirGuard::new("agent-instructions-ct");
        let agent = agent_with_instructions_tool("probe-ct", "You are the ct probe x7x.");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let instructions = runtime
            .block_on(async { agent.run_instructions_fn(None) })
            .unwrap();
        assert_eq!(instructions, "You are the ct probe x7x.");
    }

    #[test]
    fn bundled_agents_declare_what_their_skills_grant_except_the_withheld_write_and_exec_tools() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets");
        let definition = |agent: &str| -> serde_yaml::Value {
            let dir = root.join("agents").join(agent);
            let file = ["config.yaml", "graph.yaml"]
                .into_iter()
                .map(|name| dir.join(name))
                .find(|path| path.exists())
                .unwrap_or_else(|| panic!("{agent} has no definition"));
            serde_yaml::from_str(&fs::read_to_string(&file).unwrap()).unwrap()
        };
        let list = |yaml: &serde_yaml::Value, key: &str| -> Vec<String> {
            yaml[key]
                .as_sequence()
                .map(|entries| {
                    entries
                        .iter()
                        .map(|entry| entry.as_str().unwrap().to_string())
                        .collect()
                })
                .unwrap_or_default()
        };
        // (agent, skills its prompts tell it to load, write and exec grants the owner keeps withheld)
        let agents = [
            (
                "coder",
                &["code-review", "frontend-ui-ux", "git-master"][..],
                &["fs_mkdir", "git_command"][..],
            ),
            (
                "architect",
                &["task-tracking", "design-session", "plan-authoring"],
                &[],
            ),
            (
                "oracle",
                &["plan-authoring", "iwe-knowledge-base"],
                &["fs_write"],
            ),
            ("step-runner", &["handoff-protocol"], &[]),
            (
                "sisyphus",
                &[
                    "code-review",
                    "plan-authoring",
                    "handoff-protocol",
                    "observability-review",
                    "frontend-ui-ux",
                    "git-master",
                    "iwe-knowledge-base",
                ],
                &["fs_mkdir", "git_command"],
            ),
        ];
        for (agent, instructed, withheld) in agents {
            let yaml = definition(agent);
            let declared = list(&yaml, "global_tools");
            let servers = list(&yaml, "mcp_servers");
            for entry in &declared {
                assert!(
                    root.join("functions/tools").join(entry).exists(),
                    "{agent}'s global_tools entry {entry} is not a shipped tool"
                );
            }
            let declares = |tool: &str| {
                declared
                    .iter()
                    .any(|entry| entry.split('.').next() == Some(tool))
            };
            for tool in withheld {
                assert!(
                    !declares(tool),
                    "{agent} must not declare {tool}: write and exec grants of its skills stay withheld"
                );
            }
            let mut skills: Vec<String> = instructed.iter().map(|s| s.to_string()).collect();
            skills.extend(list(&yaml, "enabled_skills"));
            skills.sort();
            skills.dedup();
            for skill in &skills {
                let content =
                    fs::read_to_string(root.join("skills").join(skill).join("SKILL.md")).unwrap();
                let skill_def = super::super::Skill::new(skill, &content);
                for tool in skill_def.enabled_tools().unwrap_or_default() {
                    assert!(
                        declares(tool) || withheld.contains(&tool.as_str()),
                        "{agent} can load {skill}, which grants {tool}, but {tool} is neither in its global_tools nor a withheld write or exec grant"
                    );
                }
                for server in skill_def.enabled_mcp_servers().unwrap_or_default() {
                    assert!(
                        servers.contains(server),
                        "{agent} can load {skill}, which grants MCP server {server}, but {server} is not in its mcp_servers"
                    );
                }
            }
        }
    }

    /// `agent__spawn` refuses an undeclared variable, so a lane that never
    /// declared `project_dir` could not be pointed at the project its
    /// spawner works in. Every bundled agent declares it unless listed here
    /// with the reason it has no project to read.
    #[test]
    fn bundled_agents_declare_project_dir_unless_exempt() {
        const EXEMPT: [(&str, &str); 5] = [
            ("deep-research", "researches the web and its own corpus"),
            ("demo", "a showcase agent with no project to read"),
            ("report-writer", "polishes findings handed to it"),
            ("sql", "works against a database DSN"),
            ("whetstone", "edits the review suite bundle, not a project"),
        ];
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/agents");
        let mut agents = Vec::new();
        for entry in fs::read_dir(&root).unwrap() {
            let dir = entry.unwrap().path();
            let Some(file) = ["config.yaml", "graph.yaml"]
                .into_iter()
                .map(|name| dir.join(name))
                .find(|path| path.exists())
            else {
                continue;
            };
            let name = dir.file_name().unwrap().to_string_lossy().to_string();
            let stub: AgentVariablesStub =
                serde_yaml::from_str(&fs::read_to_string(&file).unwrap())
                    .unwrap_or_else(|err| panic!("{}: {err}", file.display()));
            let declares = stub.variables.iter().any(|v| v.name == "project_dir");
            let exempt = EXEMPT.iter().any(|(exempt, _)| *exempt == name);
            assert!(
                declares || exempt,
                "bundled agent '{name}' does not declare a `project_dir` variable, so a spawner \
                 cannot pass it its project; declare it, or add '{name}' to the exemption list \
                 with a reason"
            );
            agents.push(name);
        }
        for (name, _) in EXEMPT {
            assert!(
                agents.iter().any(|agent| agent == name),
                "exempt agent '{name}' is no longer bundled; drop it from the exemption list"
            );
        }
    }
}
