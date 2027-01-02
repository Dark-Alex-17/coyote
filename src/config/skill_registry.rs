use super::mcp_tool_policy::expand_mcp_server_alias;
use super::role::{Role, RoleLike};
use super::skill::Skill;
use super::skill_policy::SkillPolicy;
use super::{Agent, AppConfig, CommandPrefix};

use anyhow::{Result, anyhow, bail};
use indexmap::IndexMap;
use parking_lot::Mutex;
use std::collections::{BTreeSet, HashSet};

const SKILL_BLOCK_OPEN: &str = "<skill name=";
const SKILL_BLOCK_CLOSE: &str = "</skill>";

/// The framing a loaded skill's instructions reach the model in.
pub fn skill_instructions_block(skill: &Skill) -> String {
    format!(
        "{SKILL_BLOCK_OPEN}\"{}\">\nInstructions you loaded. Follow them for the rest of this task unless told the skill is unloaded.\n{}\n{SKILL_BLOCK_CLOSE}",
        skill.name(),
        skill.body()
    )
}

pub fn skill_unloaded_block(name: &str) -> String {
    format!(
        "{SKILL_BLOCK_OPEN}\"{name}\"> unloaded: its instructions no longer apply {SKILL_BLOCK_CLOSE}"
    )
}

/// `text` with every skill block cut down to a placeholder. The opening tag
/// is matched up to its attribute value, so a block inside serialized JSON,
/// quotes escaped, is cut too. A body that itself holds a literal `</skill>`
/// ends its block there, and the rest of the body is kept.
pub fn strip_skill_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find(SKILL_BLOCK_OPEN) {
        let Some(len) = rest[start..].find(SKILL_BLOCK_CLOSE) else {
            break;
        };
        out.push_str(&rest[..start]);
        out.push_str("[skill instructions omitted]");
        rest = &rest[start + len + SKILL_BLOCK_CLOSE.len()..];
    }
    out.push_str(rest);
    out
}

/// Whether a list of granted tool entries, concrete names or the
/// `mapping_tools` aliases and `all` a raw grant may hold, covers `tool`.
pub fn grants_cover_tool(
    granted: &[String],
    tool: &str,
    mapping_tools: &IndexMap<String, String>,
) -> bool {
    granted.iter().map(|entry| entry.trim()).any(|entry| {
        entry == "all"
            || entry == tool
            || mapping_tools
                .get(entry)
                .is_some_and(|values| values.split(',').any(|value| value.trim() == tool))
    })
}

/// Whether `SkillRegistry::effective_role` writes loaded skill bodies into
/// the role prompt. Tools and MCP servers merge either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SkillBodyMode {
    /// A session freezes its system message on the first exchange, so a body
    /// written into the prompt later never reaches the model; it travels as
    /// the `skill__load` result instead.
    Omit,
    Append,
}

/// What `SkillRegistry::grant_lookup` found for a tool.
pub enum GrantLookup {
    NoIndex,
    NotGranted,
    Granted { skill: String, policy: SkillPolicy },
}

/// A skill that `RequestContext::activate_skill` loaded: its instructions
/// block and the warnings for the grants the agent withholds.
pub struct ActivatedSkill {
    pub instructions: String,
    pub warnings: Vec<String>,
}

/// Holds a skill's grants to what the active agent declares: a skill must never
/// give the model tools or MCP servers the agent definition does not, beyond
/// the MCP servers the user enabled on top of it with `.mcp enable`.
pub struct AgentToolGate<'a> {
    agent_name: &'a str,
    declared_tools: HashSet<String>,
    mapping_tools: &'a IndexMap<String, String>,
    /// The agent's servers plus any the user enabled on top of them; `None`
    /// when the agent declares `all`.
    declared_mcp_servers: Option<BTreeSet<String>>,
    mapping_mcp_servers: &'a IndexMap<String, String>,
    /// Set for an agent `.mcp enable` can add servers to, so denied-server
    /// warnings can suggest that command in the user's command prefix.
    mcp_enable_prefix: Option<CommandPrefix>,
}

impl<'a> AgentToolGate<'a> {
    pub fn new(agent: &'a Agent, app: &'a AppConfig) -> Self {
        let names = agent.mcp_server_names();
        let declared_mcp_servers = (!names.iter().any(|entry| entry.trim() == "all")).then(|| {
            let mut servers = BTreeSet::new();
            for entry in names.iter().map(|entry| entry.trim()) {
                let members = expand_mcp_server_alias(&app.mapping_mcp_servers, entry);
                if members.is_empty() {
                    servers.insert(entry.to_string());
                } else {
                    servers.extend(members);
                }
            }
            servers
        });
        Self {
            agent_name: agent.name(),
            declared_tools: agent
                .functions()
                .declarations()
                .iter()
                .map(|declaration| declaration.name.clone())
                .collect(),
            mapping_tools: &app.mapping_tools,
            declared_mcp_servers,
            mapping_mcp_servers: &app.mapping_mcp_servers,
            mcp_enable_prefix: None,
        }
    }

    /// Also lets through `servers`, the ones the user added on top of the
    /// agent's declaration; an `all` among them is ignored. Marks the gate as
    /// one `.mcp enable` can add to, even for an empty `servers`.
    pub fn with_extra_mcp_servers(mut self, servers: &[String], prefix: CommandPrefix) -> Self {
        self.mcp_enable_prefix = Some(prefix);
        if let Some(declared) = self.declared_mcp_servers.as_mut() {
            for entry in servers.iter().map(|entry| entry.trim()) {
                if entry.is_empty() || entry == "all" {
                    continue;
                }
                let members = expand_mcp_server_alias(self.mapping_mcp_servers, entry);
                if members.is_empty() {
                    declared.insert(entry.to_string());
                } else {
                    declared.extend(members);
                }
            }
        }
        self
    }

    pub fn agent_name(&self) -> &'a str {
        self.agent_name
    }

    pub fn partition(&self, granted: &[String]) -> (Vec<String>, Vec<String>) {
        let mut allowed = vec![];
        let mut denied = vec![];
        for entry in granted.iter().map(|entry| entry.trim()) {
            if entry.is_empty() {
                continue;
            }
            if entry == "all" {
                let mut declared: Vec<String> = self.declared_tools.iter().cloned().collect();
                declared.sort();
                allowed.extend(declared);
                continue;
            }
            let members: Vec<&str> = match self.mapping_tools.get(entry) {
                Some(values) => values.split(',').map(str::trim).collect(),
                None => vec![entry],
            };
            for tool in members.into_iter().filter(|tool| !tool.is_empty()) {
                let bucket = if self.declared_tools.contains(tool) {
                    &mut allowed
                } else {
                    &mut denied
                };
                if !bucket.iter().any(|seen| seen == tool) {
                    bucket.push(tool.to_string());
                }
            }
        }
        (allowed, denied)
    }

    pub fn allows_mcp_server(&self, server: &str) -> bool {
        self.declared_mcp_servers
            .as_ref()
            .is_none_or(|servers| servers.contains(server))
    }

    /// Whether every server `entry` names, itself or an alias's members,
    /// passes the gate.
    pub fn allows_mcp_entry(&self, entry: &str) -> bool {
        let entry = entry.trim();
        let members = expand_mcp_server_alias(self.mapping_mcp_servers, entry);
        if members.is_empty() {
            self.allows_mcp_server(entry)
        } else {
            members.iter().all(|server| self.allows_mcp_server(server))
        }
    }

    pub fn partition_mcp_servers(&self, granted: &[String]) -> (Vec<String>, Vec<String>) {
        let mut allowed = vec![];
        let mut denied = vec![];
        for entry in granted.iter().map(|entry| entry.trim()) {
            if entry.is_empty() {
                continue;
            }
            if entry == "all" {
                match &self.declared_mcp_servers {
                    Some(servers) => allowed.extend(servers.iter().cloned()),
                    None => allowed.push(entry.to_string()),
                }
                continue;
            }
            let mut members = expand_mcp_server_alias(self.mapping_mcp_servers, entry);
            if members.is_empty() {
                members.push(entry.to_string());
            }
            for server in members {
                let bucket = if self.allows_mcp_server(&server) {
                    &mut allowed
                } else {
                    &mut denied
                };
                if !bucket.contains(&server) {
                    bucket.push(server);
                }
            }
        }
        (allowed, denied)
    }

    pub fn warnings(&self, skill: &Skill) -> Vec<String> {
        let (_, denied) = self.partition(skill.enabled_tools().unwrap_or_default());
        let (_, denied_servers) =
            self.partition_mcp_servers(skill.enabled_mcp_servers().unwrap_or_default());
        let tool_warnings = denied
            .iter()
            .map(|tool| not_enabled_warning(skill.name(), tool, self.agent_name));
        let server_warnings = denied_servers.iter().map(|server| {
            mcp_not_enabled_warning(
                skill.name(),
                server,
                self.agent_name,
                self.mcp_enable_prefix,
            )
        });
        tool_warnings.chain(server_warnings).collect()
    }
}

pub fn not_enabled_warning(skill: &str, tool: &str, agent: &str) -> String {
    format!(
        "Skill '{skill}' grants tool '{tool}', but it is not enabled for agent '{agent}' and will not be offered. \
         To use it with this skill, add {tool} to {agent}'s global_tools in the agent definition."
    )
}

pub fn mcp_not_enabled_warning(
    skill: &str,
    server: &str,
    agent: &str,
    mcp_enable_prefix: Option<CommandPrefix>,
) -> String {
    let warning = format!(
        "Skill '{skill}' grants MCP server '{server}', but it is not enabled for agent '{agent}' and will not be offered. \
         To use it with this skill, add {server} to {agent}'s mcp_servers in the agent definition"
    );
    match mcp_enable_prefix {
        Some(prefix) => {
            let hint = format!(", or the user can run `.mcp enable {server}` to add it for now.");
            format!("{warning}{}", prefix.render_hints(&hint))
        }
        None => format!("{warning}."),
    }
}

#[derive(Default)]
pub struct SkillRegistry {
    loaded: IndexMap<String, Skill>,
    grant_index: Mutex<Option<SkillGrantIndex>>,
}

/// The tools each allowed skill grants, held to the agent's declaration, for
/// the allowed set and agent it was built for, with the policy that allowed
/// them. It saves a tool call from reading the skill files `select_functions`
/// already read for the request.
#[derive(Clone)]
struct SkillGrantIndex {
    allowed: Vec<String>,
    agent: Option<String>,
    grants: Vec<(String, Vec<String>)>,
    policy: SkillPolicy,
}

/// A clone starts without the grant index, so it reads the skill files the
/// next time it needs them rather than trusting another context's copy.
impl Clone for SkillRegistry {
    fn clone(&self) -> Self {
        Self {
            loaded: self.loaded.clone(),
            grant_index: Mutex::new(None),
        }
    }
}

impl SkillRegistry {
    pub fn insert(&mut self, skill: Skill) -> Result<()> {
        let name = skill.name().to_string();

        if self.loaded.contains_key(&name) {
            bail!("Skill '{name}' is already loaded");
        }

        self.loaded.insert(name, skill);

        Ok(())
    }

    pub fn unload(&mut self, name: &str) -> Result<Skill> {
        self.loaded
            .shift_remove(name)
            .ok_or_else(|| anyhow!("Skill '{name}' is not loaded"))
    }

    pub fn loaded_names(&self) -> Vec<String> {
        self.loaded.keys().cloned().collect()
    }

    pub fn loaded_skills(&self) -> impl Iterator<Item = &Skill> {
        self.loaded.values()
    }

    pub fn loaded_mcp_servers(&self, agent_gate: Option<&AgentToolGate>) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        for skill in self.loaded.values() {
            if let Some(servers) = skill.enabled_mcp_servers() {
                for token in servers {
                    let t = token.trim();
                    if !t.is_empty() {
                        out.insert(t.to_string());
                    }
                }
            }
        }
        match agent_gate {
            Some(gate) => {
                let granted: Vec<String> = out.into_iter().collect();
                gate.partition_mcp_servers(&granted).0.into_iter().collect()
            }
            None => out,
        }
    }

    pub fn is_loaded(&self, name: &str) -> bool {
        self.loaded.contains_key(name)
    }

    pub fn sweep_auto_unload(&mut self) {
        self.loaded.retain(|_, skill| !skill.auto_unload());
    }

    /// Unloads the older skills whose instructions do not fit in `max_chars`
    /// and returns the instructions of the rest for the system message a
    /// compression rebuilds, with a note naming the unloaded skills so the
    /// model can load them again. `auto_unload` skills are left out.
    pub fn fit_loaded_skills_for_compression(&mut self, max_chars: usize) -> Option<String> {
        let mut kept = vec![];
        let mut dropped = vec![];
        let mut used = 0;
        for skill in self
            .loaded
            .values()
            .rev()
            .filter(|skill| !skill.auto_unload() && !skill.body().is_empty())
        {
            let block = skill_instructions_block(skill);
            if dropped.is_empty() && used + block.len() <= max_chars {
                used += block.len();
                kept.push(block);
            } else {
                dropped.push(skill.name().to_string());
            }
        }
        kept.reverse();
        dropped.reverse();
        for name in &dropped {
            self.loaded.shift_remove(name);
        }
        if !dropped.is_empty() {
            kept.push(format!(
                "Skills {} were loaded, but their instructions did not fit here and they are now unloaded; call skill__load to restore them.",
                dropped.join(", ")
            ));
        }
        (!kept.is_empty()).then(|| kept.join("\n\n"))
    }

    /// The skills `policy` allows that are not loaded, each with the tools it
    /// grants, held to the agent's declaration. Empty unless the policy
    /// declares skill tools up front. Skill files are read only when the
    /// grant index was not built for this allowed set and agent.
    pub fn unloaded_skill_grants(
        &self,
        policy: &SkillPolicy,
        agent_gate: Option<&AgentToolGate>,
        load: impl Fn(&str) -> Option<Skill>,
    ) -> Vec<(String, Vec<String>)> {
        if !policy.declares_skill_tools_up_front() {
            return vec![];
        }
        let allowed = Self::allowed_names(policy);
        let agent = agent_gate.map(|gate| gate.agent_name().to_string());
        let mut index = self.grant_index.lock();
        let current = index
            .as_ref()
            .is_some_and(|index| index.allowed == allowed && index.agent == agent);
        if !current {
            *index = Some(self.build_grant_index(policy, allowed, agent, agent_gate, load));
        }
        index
            .as_ref()
            .map(|index| {
                index
                    .grants
                    .iter()
                    .filter(|(name, _)| !self.is_loaded(name))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn allowed_names(policy: &SkillPolicy) -> Vec<String> {
        policy
            .compatible_enabled
            .iter()
            .filter(|name| policy.allows(name))
            .cloned()
            .collect()
    }

    /// What the grant index says about `tool`, read under one lock so the
    /// granting skill and the policy come from the same index.
    pub fn grant_lookup(
        &self,
        tool: &str,
        mapping_tools: &IndexMap<String, String>,
    ) -> GrantLookup {
        let index = self.grant_index.lock();
        let Some(index) = index.as_ref() else {
            return GrantLookup::NoIndex;
        };
        index
            .grants
            .iter()
            .find(|(name, granted)| {
                !self.is_loaded(name) && grants_cover_tool(granted, tool, mapping_tools)
            })
            .map_or(GrantLookup::NotGranted, |(name, _)| GrantLookup::Granted {
                skill: name.clone(),
                policy: index.policy.clone(),
            })
    }

    /// A loaded skill's grants come from the copy in memory, so only the
    /// unloaded ones are read through `load`.
    fn build_grant_index(
        &self,
        policy: &SkillPolicy,
        allowed: Vec<String>,
        agent: Option<String>,
        agent_gate: Option<&AgentToolGate>,
        load: impl Fn(&str) -> Option<Skill>,
    ) -> SkillGrantIndex {
        let grants_of = |skill: &Skill| {
            let tools = skill.enabled_tools()?;
            let granted = match agent_gate {
                Some(gate) => gate.partition(tools).0,
                None => tools.to_vec(),
            };
            (!granted.is_empty()).then(|| (skill.name().to_string(), granted))
        };
        let grants = allowed
            .iter()
            .filter_map(|name| match self.loaded.get(name) {
                Some(skill) => grants_of(skill),
                None => load(name).and_then(|skill| grants_of(&skill)),
            })
            .collect();
        SkillGrantIndex {
            allowed,
            agent,
            grants,
            policy: policy.clone(),
        }
    }

    /// `role` with the tools of every allowed but unloaded skill added the
    /// way loading the skills would add them, so a load keeps the declared
    /// tool list as it was. `None` when there is nothing to add. It rebuilds
    /// the grant index, so each request sees the skill files as they are.
    pub fn declare_unloaded_skill_tools(
        &self,
        role: &Role,
        policy: &SkillPolicy,
        agent_gate: Option<&AgentToolGate>,
        load: impl Fn(&str) -> Option<Skill>,
    ) -> Option<Role> {
        let grants = if policy.declares_skill_tools_up_front() {
            *self.grant_index.lock() = None;
            self.unloaded_skill_grants(policy, agent_gate, load)
        } else {
            // Without up-front declaration no tool waits for a skill.
            *self.grant_index.lock() = Some(SkillGrantIndex {
                allowed: vec![],
                agent: None,
                grants: vec![],
                policy: policy.clone(),
            });
            vec![]
        };
        // An agent role with no tools list already offers every tool the
        // agent declares, and the gate keeps only those grants; a list built
        // from the grants would drop the agent's other tools.
        if grants.is_empty() || (agent_gate.is_some() && role.enabled_tools().is_none()) {
            return None;
        }
        let mut tools: BTreeSet<String> = role
            .enabled_tools()
            .unwrap_or_default()
            .into_iter()
            .collect();
        tools.extend(grants.into_iter().flat_map(|(_, granted)| granted));
        let mut role = role.clone();
        role.set_enabled_tools(Some(tools.into_iter().collect()));
        Some(role)
    }

    pub fn effective_role(
        &self,
        base: &Role,
        policy: &SkillPolicy,
        agent_gate: Option<&AgentToolGate>,
        mode: SkillBodyMode,
    ) -> Role {
        if !policy.skills_enabled || self.loaded.is_empty() {
            return base.clone();
        }

        let mut effective = base.clone();
        let skip_body = mode == SkillBodyMode::Omit || effective.is_embedded_prompt();

        let base_tools = effective.enabled_tools();
        let base_tools_set = base_tools.is_some();
        let base_mcps = effective.enabled_mcp_servers();
        let base_mcps_set = base_mcps.is_some();

        let mut tools: BTreeSet<String> = base_tools.unwrap_or_default().into_iter().collect();
        let mut mcps: BTreeSet<String> = base_mcps.unwrap_or_default().into_iter().collect();

        for (name, skill) in &self.loaded {
            if !policy.allows(name) {
                continue;
            }
            if let Some(skill_tools) = skill.enabled_tools() {
                match agent_gate {
                    Some(gate) => tools.extend(gate.partition(skill_tools).0),
                    None => tools.extend(skill_tools.iter().cloned()),
                }
            }
            if let Some(servers) = skill.enabled_mcp_servers() {
                match agent_gate {
                    Some(gate) => mcps.extend(gate.partition_mcp_servers(servers).0),
                    None => mcps.extend(servers.iter().cloned()),
                }
            }
            if !skip_body && !skill.body().is_empty() {
                let separator = if effective.is_empty_prompt() {
                    ""
                } else {
                    "\n\n"
                };
                effective.append_to_prompt(separator);
                effective.append_to_prompt(skill.body());
            }
        }

        // Under an agent gate the grants are already offered when the role
        // has no tools list; see `declare_unloaded_skill_tools`.
        if base_tools_set || (!tools.is_empty() && agent_gate.is_none()) {
            effective.set_enabled_tools(Some(tools.into_iter().collect()));
        }

        if base_mcps_set || !mcps.is_empty() {
            effective.set_enabled_mcp_servers(Some(mcps.into_iter().collect()));
        }

        effective
    }
}

#[cfg(test)]
impl SkillRegistry {
    fn insert_for_test(&mut self, skill: Skill) {
        self.loaded.insert(skill.name().to_string(), skill);
    }

    fn effective_role_for_test(&self, base: &Role) -> Role {
        let policy = SkillPolicy {
            skills_enabled: true,
            enabled: self.loaded.keys().cloned().collect(),
            compatible_enabled: self.loaded.keys().cloned().collect(),
            explicit_allowlist: false,
        };
        self.effective_role(base, &policy, None, SkillBodyMode::Append)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn make_skill(name: &str, frontmatter: &str, body: &str) -> Skill {
        let content = if frontmatter.is_empty() {
            body.to_string()
        } else {
            format!("---\n{frontmatter}\n---\n{body}")
        };
        Skill::new(name, &content)
    }

    #[test]
    fn empty_registry_returns_base_clone() {
        let base = Role::new("test", "You are a helper");
        let registry = SkillRegistry::default();

        let effective = registry.effective_role_for_test(&base);

        assert_eq!(effective.prompt(), base.prompt());
    }

    #[test]
    fn one_skill_appends_body_after_base_with_separator() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("git-master", "description: D", "Git knowledge"));

        let base = Role::new("test", "You are a helper");
        let effective = registry.effective_role_for_test(&base);

        assert_eq!(effective.prompt(), "You are a helper\n\nGit knowledge");
    }

    #[test]
    fn two_skills_compose_bodies_in_insertion_order() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("a", "", "Alpha body"));
        registry.insert_for_test(make_skill("b", "", "Beta body"));

        let base = Role::new("test", "Base");
        let effective = registry.effective_role_for_test(&base);

        assert_eq!(effective.prompt(), "Base\n\nAlpha body\n\nBeta body");
    }

    #[test]
    fn empty_base_prompt_omits_leading_separator() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("a", "", "Alpha"));
        registry.insert_for_test(make_skill("b", "", "Beta"));

        let base = Role::new("test", "");
        let effective = registry.effective_role_for_test(&base);

        assert_eq!(effective.prompt(), "Alpha\n\nBeta");
    }

    #[test]
    fn embedded_prompt_base_skips_body_composition() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill(
            "git-master",
            "enabled_tools: shell",
            "should not appear",
        ));

        let base = Role::new("test", "Process: __INPUT__");
        let effective = registry.effective_role_for_test(&base);

        assert_eq!(effective.prompt(), "Process: __INPUT__");
        let tools = effective.enabled_tools().expect("tools set by skill");
        assert!(tools.iter().any(|s| s == "shell"));
    }

    #[test]
    fn skills_with_empty_body_do_not_inject_separator() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("knowledge", "enabled_tools: fs", ""));

        let base = Role::new("test", "Base");
        let effective = registry.effective_role_for_test(&base);

        assert_eq!(effective.prompt(), "Base");
    }

    #[test]
    fn tools_and_mcps_are_unioned_and_deduplicated() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill(
            "a",
            "enabled_tools: shell,fs\nenabled_mcp_servers: github",
            "body",
        ));
        registry.insert_for_test(make_skill(
            "b",
            "enabled_tools: fs,git\nenabled_mcp_servers: github,jira",
            "body",
        ));

        let mut base = Role::new("test", "body");
        base.set_enabled_tools(Some(vec!["web_search".to_string()]));

        let effective = registry.effective_role_for_test(&base);

        let tools_vec = effective.enabled_tools().unwrap();
        let tools: BTreeSet<&str> = tools_vec.iter().map(|s| s.as_str()).collect();
        assert_eq!(tools, BTreeSet::from(["fs", "git", "shell", "web_search"]));

        let mcps_vec = effective.enabled_mcp_servers().unwrap();
        let mcps: BTreeSet<&str> = mcps_vec.iter().map(|s| s.as_str()).collect();
        assert_eq!(mcps, BTreeSet::from(["github", "jira"]));
    }

    #[test]
    fn no_skill_tool_contributions_preserves_base_none() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("knowledge", "", "Pure knowledge"));

        let base = Role::new("test", "Base");
        let effective = registry.effective_role_for_test(&base);

        assert!(effective.enabled_tools().is_none());
        assert!(effective.enabled_mcp_servers().is_none());
    }

    #[test]
    fn base_some_empty_tools_is_preserved() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("knowledge", "", "Pure knowledge"));

        let mut base = Role::new("test", "Base");
        base.set_enabled_tools(Some(Vec::new()));
        let effective = registry.effective_role_for_test(&base);

        assert_eq!(effective.enabled_tools().as_deref(), Some([].as_slice()));
    }

    #[test]
    fn unload_not_loaded_returns_error() {
        let mut registry = SkillRegistry::default();

        let err = registry.unload("missing").unwrap_err();

        assert!(err.to_string().contains("not loaded"));
    }

    #[test]
    fn unload_existing_succeeds_and_removes() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("git-master", "", "body"));
        assert!(registry.is_loaded("git-master"));

        registry.unload("git-master").unwrap();
        assert!(!registry.is_loaded("git-master"));
    }

    #[test]
    fn loaded_names_returns_insertion_order() {
        let mut registry = SkillRegistry::default();

        registry.insert_for_test(make_skill("zulu", "", "body"));
        registry.insert_for_test(make_skill("alpha", "", "body"));
        registry.insert_for_test(make_skill("mike", "", "body"));

        assert_eq!(
            registry.loaded_names(),
            vec!["zulu".to_string(), "alpha".to_string(), "mike".to_string()]
        );
    }

    #[test]
    fn sweep_removes_only_auto_unload_skills() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("ephemeral", "auto_unload: true", "body"));
        registry.insert_for_test(make_skill("persistent", "", "body"));

        registry.sweep_auto_unload();

        assert!(!registry.is_loaded("ephemeral"));
        assert!(registry.is_loaded("persistent"));
    }

    #[test]
    fn is_loaded_returns_false_for_unknown() {
        let registry = SkillRegistry::default();

        assert!(!registry.is_loaded("nothing"));
    }

    fn agent_providing(tools: &[&str]) -> Agent {
        let mut agent = Agent::test_new(super::super::AgentConfig {
            name: "gated".into(),
            ..Default::default()
        });
        for tool in tools {
            agent
                .functions_mut()
                .append_declaration(crate::function::FunctionDeclaration {
                    name: tool.to_string(),
                    description: String::new(),
                    parameters: Default::default(),
                    agent: false,
                });
        }
        agent
    }

    #[test]
    fn agent_gate_holds_skill_mcp_servers_to_the_agents_declaration() {
        let app = AppConfig {
            mapping_mcp_servers: IndexMap::from([("gh".to_string(), "github, gitlab".to_string())]),
            ..AppConfig::default()
        };
        let agent = Agent::test_new(super::super::AgentConfig {
            name: "gated".into(),
            mcp_servers: vec!["gh".into()],
            ..Default::default()
        });
        let gate = AgentToolGate::new(&agent, &app);

        let granted = ["github", "slack"].map(String::from);
        assert_eq!(
            gate.partition_mcp_servers(&granted),
            (vec!["github".to_string()], vec!["slack".to_string()])
        );
        assert_eq!(
            gate.partition_mcp_servers(&["all".to_string()]),
            (vec!["github".to_string(), "gitlab".to_string()], vec![])
        );

        let open = Agent::test_new(super::super::AgentConfig {
            name: "open".into(),
            mcp_servers: vec!["all".into()],
            ..Default::default()
        });
        assert!(AgentToolGate::new(&open, &app).allows_mcp_server("slack"));
    }

    #[test]
    fn agent_gate_lets_through_the_servers_the_user_added() {
        let app = AppConfig {
            mapping_mcp_servers: IndexMap::from([("gh".to_string(), "github, gitlab".to_string())]),
            ..AppConfig::default()
        };
        let agent = Agent::test_new(super::super::AgentConfig {
            name: "gated".into(),
            mcp_servers: vec!["jira".into()],
            ..Default::default()
        });

        let gate = AgentToolGate::new(&agent, &app)
            .with_extra_mcp_servers(&["gh".to_string()], CommandPrefix::Dot);

        let granted = ["jira", "github", "gitlab", "slack"].map(String::from);
        assert_eq!(
            gate.partition_mcp_servers(&granted),
            (
                vec![
                    "jira".to_string(),
                    "github".to_string(),
                    "gitlab".to_string()
                ],
                vec!["slack".to_string()]
            )
        );
        assert!(gate.allows_mcp_entry("gh"));
        assert!(gate.allows_mcp_entry(" gh "));
        assert!(!AgentToolGate::new(&agent, &app).allows_mcp_entry("gh"));
        assert!(
            !AgentToolGate::new(&agent, &app)
                .with_extra_mcp_servers(&["all".to_string()], CommandPrefix::Dot)
                .allows_mcp_server("slack")
        );
    }

    #[test]
    fn an_alias_the_agent_declares_only_part_of_passes_once_the_user_adds_it() {
        let app = AppConfig {
            mapping_mcp_servers: IndexMap::from([("gh".to_string(), "github, gitlab".to_string())]),
            ..AppConfig::default()
        };
        let agent = Agent::test_new(super::super::AgentConfig {
            name: "gated".into(),
            mcp_servers: vec!["github".into()],
            ..Default::default()
        });

        assert!(!AgentToolGate::new(&agent, &app).allows_mcp_entry("gh"));
        assert!(
            AgentToolGate::new(&agent, &app)
                .with_extra_mcp_servers(&["gh".to_string()], CommandPrefix::Dot)
                .allows_mcp_entry("gh")
        );
    }

    #[test]
    fn mcp_warnings_offer_mcp_enable_only_on_a_gate_that_accepts_additions() {
        let app = AppConfig::default();
        let agent = Agent::test_new(super::super::AgentConfig {
            name: "gated".into(),
            mcp_servers: vec!["jira".into()],
            ..Default::default()
        });
        let skill = make_skill("grants-mcp", "enabled_mcp_servers: jira, slack", "body");
        let fixed = "Skill 'grants-mcp' grants MCP server 'slack', but it is not enabled for agent 'gated' and will not be offered. \
                     To use it with this skill, add slack to gated's mcp_servers in the agent definition";

        assert_eq!(
            AgentToolGate::new(&agent, &app).warnings(&skill),
            vec![format!("{fixed}.")]
        );
        assert_eq!(
            AgentToolGate::new(&agent, &app)
                .with_extra_mcp_servers(&[], CommandPrefix::Dot)
                .warnings(&skill),
            vec![format!(
                "{fixed}, or the user can run `.mcp enable slack` to add it for now."
            )]
        );
        assert_eq!(
            AgentToolGate::new(&agent, &app)
                .with_extra_mcp_servers(&[], CommandPrefix::Slash)
                .warnings(&skill),
            vec![format!(
                "{fixed}, or the user can run `/mcp enable slack` to add it for now."
            )]
        );
        assert_eq!(
            mcp_not_enabled_warning("grants-mcp", "slack", "gated", None),
            format!("{fixed}.")
        );
    }

    #[test]
    fn agent_gate_expands_aliases_and_all_before_splitting() {
        let agent = agent_providing(&["fs_read", "fs_ls"]);
        let app = AppConfig {
            mapping_tools: IndexMap::from([("fs".to_string(), "fs_read, fs_write".to_string())]),
            ..AppConfig::default()
        };
        let gate = AgentToolGate::new(&agent, &app);

        let granted = ["fs", "execute_command", "fs_read"].map(String::from);
        assert_eq!(
            gate.partition(&granted),
            (
                vec!["fs_read".to_string()],
                vec!["fs_write".to_string(), "execute_command".to_string()]
            )
        );
        assert_eq!(
            gate.partition(&["all".to_string()]),
            (vec!["fs_ls".to_string(), "fs_read".to_string()], vec![])
        );
    }

    #[test]
    fn effective_role_inside_an_agent_keeps_only_the_grants_the_agent_provides() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill(
            "grants-exec",
            "enabled_tools: fs_read, execute_command",
            "body",
        ));
        let agent = agent_providing(&["fs_read"]);
        let app = AppConfig::default();
        let gate = AgentToolGate::new(&agent, &app);
        let policy = SkillPolicy {
            skills_enabled: true,
            enabled: registry.loaded.keys().cloned().collect(),
            compatible_enabled: registry.loaded.keys().cloned().collect(),
            explicit_allowlist: false,
        };
        let mut base = Role::new("r", "p");
        base.set_enabled_tools(Some(vec!["fs_ls".to_string()]));

        let effective = registry.effective_role(&base, &policy, Some(&gate), SkillBodyMode::Append);

        assert_eq!(
            effective.enabled_tools(),
            Some(vec!["fs_ls".to_string(), "fs_read".to_string()])
        );
        assert_eq!(
            gate.warnings(registry.loaded.get("grants-exec").unwrap()),
            vec![not_enabled_warning(
                "grants-exec",
                "execute_command",
                "gated"
            )]
        );
    }

    #[test]
    fn skill_grants_never_narrow_an_agent_role_that_has_no_tools_list() {
        let agent = agent_providing(&["fs_read", "execute_command", "get_diff"]);
        let app = AppConfig::default();
        let gate = AgentToolGate::new(&agent, &app);
        let policy = SkillPolicy {
            skills_enabled: true,
            enabled: HashSet::from(["g".to_string()]),
            compatible_enabled: BTreeSet::from(["g".to_string()]),
            explicit_allowlist: true,
        };
        let load = |name: &str| Some(make_skill(name, "enabled_tools: fs_read", "body"));
        let mut registry = SkillRegistry::default();
        let base = Role::new("r", "p");

        assert!(
            registry
                .declare_unloaded_skill_tools(&base, &policy, Some(&gate), load)
                .is_none()
        );
        assert!(matches!(
            registry.grant_lookup("fs_read", &app.mapping_tools),
            GrantLookup::Granted { skill, .. } if skill == "g"
        ));

        registry.insert_for_test(make_skill("g", "enabled_tools: fs_read", "body"));
        let effective = registry.effective_role(&base, &policy, Some(&gate), SkillBodyMode::Omit);
        assert_eq!(effective.enabled_tools(), None);
    }

    #[test]
    fn omit_mode_keeps_the_body_out_of_the_prompt_but_merges_tools() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("a", "enabled_tools: shell", "Alpha body"));
        let policy = SkillPolicy {
            skills_enabled: true,
            enabled: registry.loaded.keys().cloned().collect(),
            compatible_enabled: registry.loaded.keys().cloned().collect(),
            explicit_allowlist: false,
        };

        let effective = registry.effective_role(
            &Role::new("test", "Base"),
            &policy,
            None,
            SkillBodyMode::Omit,
        );

        assert_eq!(effective.prompt(), "Base");
        assert_eq!(effective.enabled_tools(), Some(vec!["shell".to_string()]));
    }

    #[test]
    fn strip_skill_blocks_cuts_plain_and_json_escaped_blocks() {
        let skill = make_skill("a", "", "Alpha body");
        let block = skill_instructions_block(&skill);
        let escaped = json!({"instructions": block}).to_string();
        let text = format!("before {block} middle {escaped} after");

        let stripped = strip_skill_blocks(&text);

        assert!(!stripped.contains("<skill name="), "{stripped}");
        assert!(!stripped.contains("Alpha body"), "{stripped}");
        assert!(stripped.starts_with("before [skill instructions omitted] middle "));
        assert!(stripped.ends_with(" after"));
        assert_eq!(strip_skill_blocks("no blocks"), "no blocks");
    }

    #[test]
    fn fit_loaded_skills_for_compression_keeps_the_newest_skills_within_the_cap() {
        let mut registry = SkillRegistry::default();
        registry.insert_for_test(make_skill("old", "", &"o".repeat(40)));
        registry.insert_for_test(make_skill("mid", "", &"m".repeat(40)));
        registry.insert_for_test(make_skill("brief", "auto_unload: true", "b"));
        registry.insert_for_test(make_skill("new", "", &"n".repeat(40)));
        let block_len = skill_instructions_block(registry.loaded.get("new").unwrap()).len();

        let section = registry
            .fit_loaded_skills_for_compression(block_len * 2 + 1)
            .unwrap();

        assert!(section.starts_with("<skill name=\"mid\">"), "{section}");
        assert!(section.contains("<skill name=\"new\">"), "{section}");
        assert!(!section.contains("<skill name=\"old\">"), "{section}");
        assert!(!section.contains("<skill name=\"brief\">"), "{section}");
        assert!(
            section.ends_with(
                "Skills old were loaded, but their instructions did not fit here and they are now unloaded; call skill__load to restore them."
            ),
            "{section}"
        );
        assert_eq!(registry.loaded_names(), ["mid", "brief", "new"]);
        assert_eq!(
            SkillRegistry::default().fit_loaded_skills_for_compression(100),
            None
        );
    }

    #[test]
    fn unloaded_skill_tools_are_declared_only_under_an_allowlist() {
        let load = |name: &str| Some(make_skill(name, "enabled_tools: echo", "body"));
        let mut policy = SkillPolicy {
            skills_enabled: true,
            enabled: HashSet::from(["g".to_string()]),
            compatible_enabled: BTreeSet::from(["g".to_string()]),
            explicit_allowlist: true,
        };
        let mut registry = SkillRegistry::default();
        let base = Role::new("test", "Base");

        let declared = registry
            .declare_unloaded_skill_tools(&base, &policy, None, load)
            .unwrap();
        assert_eq!(declared.enabled_tools(), Some(vec!["echo".to_string()]));
        assert_eq!(declared.prompt(), "Base");

        registry.insert_for_test(make_skill("g", "enabled_tools: echo", "body"));
        assert!(
            registry
                .declare_unloaded_skill_tools(&base, &policy, None, load)
                .is_none()
        );

        policy.explicit_allowlist = false;
        assert!(
            SkillRegistry::default()
                .declare_unloaded_skill_tools(&base, &policy, None, load)
                .is_none()
        );
    }

    #[test]
    fn a_tool_call_after_the_declaration_reads_no_skill_file() {
        let reads = std::cell::Cell::new(0);
        let load = |name: &str| {
            reads.set(reads.get() + 1);
            Some(make_skill(name, "enabled_tools: echo", "body"))
        };
        let policy = SkillPolicy {
            skills_enabled: true,
            enabled: HashSet::from(["g".to_string()]),
            compatible_enabled: BTreeSet::from(["g".to_string()]),
            explicit_allowlist: true,
        };
        let registry = SkillRegistry::default();
        let base = Role::new("test", "Base");

        registry
            .declare_unloaded_skill_tools(&base, &policy, None, load)
            .unwrap();
        assert_eq!(reads.get(), 1);

        let grants = registry.unloaded_skill_grants(&policy, None, |_| -> Option<Skill> {
            panic!("a tool call must not read a skill file")
        });
        assert_eq!(grants, [("g".to_string(), vec!["echo".to_string()])]);
        let mapping = IndexMap::new();
        assert!(matches!(
            registry.grant_lookup("echo", &mapping),
            GrantLookup::Granted { skill, policy } if skill == "g" && policy.allows("g")
        ));
        assert!(matches!(
            registry.grant_lookup("fs_read", &mapping),
            GrantLookup::NotGranted
        ));
        assert!(registry.clone().grant_index.lock().is_none());
        assert!(matches!(
            registry.clone().grant_lookup("echo", &mapping),
            GrantLookup::NoIndex
        ));
    }

    #[test]
    fn grants_cover_tool_expands_aliases_and_all() {
        let mapping = IndexMap::from([("fs".to_string(), "fs_read, fs_write".to_string())]);

        assert!(grants_cover_tool(&["fs".to_string()], "fs_write", &mapping));
        assert!(grants_cover_tool(&["echo".to_string()], "echo", &mapping));
        assert!(grants_cover_tool(
            &["all".to_string()],
            "anything",
            &mapping
        ));
        assert!(!grants_cover_tool(&["fs".to_string()], "echo", &mapping));
    }
}
