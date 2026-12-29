//! Opt-in doc lint: checks the wiki pages that describe a graph agent's
//! `session:` block against the code they describe.
//!
//! The wiki is a separate clone, so these tests run only when `COYOTE_WIKI_DIR`
//! points at it; a relative value is resolved against the crate root, so from
//! a `.worktrees/<name>` checkout the sibling clone is `../../../coyote.wiki`:
//!
//! ```sh
//! COYOTE_WIKI_DIR=../coyote.wiki cargo test --test graph_sessions_wiki_docs
//! ```
//!
//! Without the variable the wiki half of every test is skipped (printed as
//! `skipping:`) and the repo-only assertions still run, so a plain `cargo test`
//! is unaffected. With it set to a directory that has no `Graph-Agents.md` the
//! tests fail rather than pass against nothing.
//!
//! There is no lib target, so the code side of each check is read from the
//! repo's text: the `SessionBlock` / `RouteBlock` / `ChatBlock` fields in
//! `src/graph/types.rs`, the denied prefixes and the pass messages in
//! `src/graph/validator.rs`, the load-time messages and the teaching sentence
//! in `src/graph/parser.rs`, the `routing:` line in `src/graph/route.rs`, the
//! record's headings in `src/graph/last_run.rs`, the `.run` command and the
//! turn hook variables in `src/repl/mod.rs`, the chat agent's engage and
//! resume texts in `src/config/request_context.rs`, `src/graph/dispatch.rs`
//! and `src/config/agent.rs`, and the `session:` block of the repo-root
//! `graph.example.yaml`. The child-session pages are read against
//! `src/config/child_sessions.rs`, the `agent__spawn` tool in
//! `src/function/agents.rs`, the `previous_turns` budget in
//! `src/graph/transcript.rs`, the bundled coder graph (which declares no
//! `carry:` list) and the resume policy sentence of
//! `assets/skills/delegation-protocol/SKILL.md`; the resume refusal of a
//! start-unknown stamp against `src/utils/process.rs`, the `--macro` arm
//! against `src/main.rs` and `src/config/macros.rs`, and the child folds on
//! Session-Compression.md against the child run loop in
//! `src/function/agents.rs`. The wait tools on Background-Jobs.md and
//! Agents.md are read against `handle_wait` and the `job__start` message in
//! `src/function/jobs.rs` and the spawn instructions in
//! `src/config/prompts.rs`. The agent-node `inputs:` section is read against
//! the shared message bodies in `src/graph/mod.rs`, the unparsable-config
//! message in `src/graph/validator.rs` and the runtime prefix in
//! `src/function/agents.rs`.

mod common;

use std::collections::BTreeSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use common::source_scan::{const_str, fn_body, read, repo_root, src, string_literals};

const WIKI_DIR: &str = "COYOTE_WIKI_DIR";
const RECIPE: &str = "`COYOTE_WIKI_DIR=../coyote.wiki cargo test --test graph_sessions_wiki_docs`";
const SENTINEL_PAGE: &str = "Graph-Agents.md";
/// The pages the block is documented on; every one is swept for the wording
/// that described graph agents without sessions.
const PAGES: [&str; 6] = [
    "Graph-Agents.md",
    "REPL.md",
    "Sessions.md",
    "Hooks.md",
    "Environment-Variables.md",
    "Agents.md",
];
const GRAPH_BRANCH: &str = "COYOTE_GRAPH_BRANCH";
const GRAPH_ROUTE: &str = "COYOTE_GRAPH_ROUTE";
const GRAPH_CHAT_AGENT: &str = "COYOTE_GRAPH_CHAT_AGENT";
const GRAPH_TURN_VARS: [&str; 3] = [GRAPH_BRANCH, GRAPH_ROUTE, GRAPH_CHAT_AGENT];
/// The `session.*` events the child-session pages document, each with a
/// Hooks.md event row; every one must be a `HookEvent::as_str` name.
const SESSION_EVENTS: &[&str] = &["session.deleted"];
/// What the Hooks.md `session.deleted` row says fires it.
const SESSION_DELETED_DEFINITION: &str =
    "an operator command removed a session file or a session's child-session directory";
/// The lead of the Hooks.md paragraph that says what fires `session.deleted`
/// and which removals fire nothing.
const SESSION_DELETED_LEAD: &str = "`session.deleted` fires once per session file";
/// The Sessions.md subsection that lists what the session commands do to
/// running children and to the child files.
const SESSION_COMMANDS_HEADING: &str = "## Session commands";
/// The Session-Compression.md section that lists where a child's session
/// folds.
const CHILD_FOLDS_HEADING: &str = "# Child sessions";
/// The Sessions.md subsection on Ctrl+C with background work.
const INTERRUPT_HEADING: &str = "## Interrupting a turn with background work";
/// The lead of the Sessions.md paragraph that says which aborted requests
/// reach the "still running" notice.
const STREAMED_ABORT_LEAD: &str = "When only a sub-agent's own children are still alive";
/// The lead of the Sessions.md Error Recovery note on `.recover` after a
/// Ctrl+C.
const RECOVER_NOTE_LEAD: &str = "> **`.recover` after Ctrl+C.**";
/// The lead of the Macros.md isolation bullet on what a headless
/// `coyote --macro` run saves.
const MACRO_SAVE_LEAD: &str = "* **`coyote --macro` saves nothing at exit.**";
const SESSION_PATH: &str = "COYOTE_SESSION_PATH";
/// The lead of the sentence that lists every denied `chat.tools` entry.
const DENY_LEAD: &str = "Denied in `chat.tools`:";
/// The `# Sessions` subsection that documents `chat.agent` and `chat.variables`.
const DELEGATE_HEADING: &str = "### Handing chat turns to a config agent";
/// The caveat the Sessions section carries about a mistyped block name,
/// whitespace flattened.
const TYPO_CAVEAT: &str = "an unrecognised top-level key such as `sesion:` is ignored by the loader like any other, so a mistyped block name silently disables sessions";
/// The Sessions.md section that documents the child session tree.
const CHILD_SESSIONS_HEADING: &str = "# Child Sessions";
/// The Agents.md subsection that documents resuming by `session_id`.
const RESUME_HEADING: &str = "### Resuming a child";
/// The Graph-Agents.md subsection that documents the seeded transcript key.
const PREVIOUS_TURNS_HEADING: &str =
    "### `{{previous_turns}}`: Automatically Seeded Under a Session";
/// The lead of the Graph-Agents.md bullet that documents `carry:`.
const CARRY_BULLET_LEAD: &str = "- **`carry`:**";
/// The lead of the script Environment note on what `previous_turns` does
/// to the state size.
const SCRIPT_TURNS_LEAD: &str = "Under a session, [`previous_turns`]";
/// The Graph-Agents.md subsection that documents an agent node's `inputs:`.
const INPUTS_HEADING: &str = "### Passing state into a child agent (inputs)";

/// The `agent.*` events a spawned child fires, scraped from the
/// `HookEvent::as_str` arms in `src/hooks.rs` so a renamed or added event
/// reaches the wiki checks without a hand-kept copy. The four lifecycle
/// events every child fires today must stay among them.
///
/// The arms are read instead of `HookEvent::ALL` because that list is a
/// private const of the binary crate, which an integration test cannot
/// import, and it holds the enum variants rather than the dotted event
/// names the wiki spells; `as_str` is the one place those names live.
fn agent_events() -> Vec<String> {
    let events = agent_events_in(&src(&["hooks.rs"]));
    for known in [
        "agent.started",
        "agent.completed",
        "agent.interrupted",
        "agent.failed",
    ] {
        assert!(
            events.iter().any(|event| event == known),
            "HookEvent::as_str no longer names {known}: {events:?}"
        );
    }
    events
}

/// The `agent.*` string literals of the `as_str` function in `source`, in
/// arm order with adjacent repeats dropped.
fn agent_events_in(source: &str) -> Vec<String> {
    let body = fn_body(source, "pub fn as_str(");
    let mut events: Vec<String> = string_literals(&body)
        .into_iter()
        .filter(|literal| literal.starts_with("agent."))
        .collect();
    events.dedup();
    events
}

/// The regular `*.md` files directly under `dir`, sorted. A directory whose
/// name ends in `.md` is skipped, so reading the pages never trips on one.
fn markdown_pages(dir: &Path) -> Vec<PathBuf> {
    let mut pages: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read {}: {e}", dir.display()))
        .map(|entry| entry.expect("directory entry"))
        .filter(|entry| entry.file_type().expect("entry type").is_file())
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "md"))
        .collect();
    pages.sort();
    pages
}

/// Every edited section and row together.
fn edited_texts(wiki: &Path) -> Vec<(String, String)> {
    let mut texts: Vec<(String, String)> = edited_sections(wiki)
        .into_iter()
        .map(|(label, text)| (label.to_string(), text))
        .collect();
    texts.extend(edited_rows(wiki));
    texts
}

/// The one sentence of resume policy the bundled prompts and the Agents
/// page share, read from the skill that spells it unwrapped: the line that
/// says a follow-up resumes the child's `session_id`, from "A fix or
/// follow-up" to the period.
fn resume_policy_sentence() -> String {
    let skill = read(
        repo_root()
            .join("assets")
            .join("skills")
            .join("delegation-protocol")
            .join("SKILL.md"),
    );
    let line = skill
        .lines()
        .find(|line| line.contains("resumes that child's `session_id`"))
        .expect("delegation-protocol/SKILL.md states the resume policy");
    let lead = "A fix or follow-up";
    let at = line
        .find(lead)
        .expect("the resume policy sentence opens with `A fix or follow-up`");
    let end = line[at..]
        .find('.')
        .expect("the resume policy sentence ends with a period");
    line[at..=at + end].to_string()
}

/// The decimal literal that follows `head` in `source`, up to `close`.
fn number_after(source: &str, head: &str, close: char) -> usize {
    let start = source
        .find(head)
        .unwrap_or_else(|| panic!("the source spells {head:?}"));
    let rest = &source[start + head.len()..];
    let end = rest
        .find(close)
        .unwrap_or_else(|| panic!("{head:?} is followed by `{close}`"));
    rest[..end]
        .trim()
        .parse()
        .unwrap_or_else(|e| panic!("{head:?} is followed by a number: {e}"))
}

/// The wiki checkout, or `None` after printing the conventional `skipping:`
/// line. A set variable that does not point at the wiki is a failure, not a
/// skip.
fn wiki_dir() -> Option<PathBuf> {
    let value = env::var_os(WIKI_DIR)
        .map(|value| value.to_string_lossy().trim().to_string())
        .filter(|value| !value.is_empty());
    let Some(value) = value else {
        eprintln!(
            "skipping: {WIKI_DIR} unset; point it at a coyote.wiki checkout and run {RECIPE}"
        );
        return None;
    };
    let dir = repo_root().join(value);
    assert!(
        dir.join(SENTINEL_PAGE).is_file(),
        "{WIKI_DIR}={} has no {SENTINEL_PAGE}; point it at a coyote.wiki checkout",
        dir.display()
    );
    Some(dir)
}

/// The cells of a markdown table row, split on unescaped pipes and trimmed.
fn table_cells(row: &str) -> Vec<String> {
    let mut cells = vec![String::new()];
    let mut chars = row.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\\' if chars.peek() == Some(&'|') => {
                chars.next();
                cells.last_mut().unwrap().push('|');
            }
            '|' => cells.push(String::new()),
            c => cells.last_mut().unwrap().push(c),
        }
    }
    let outer = cells.len() - 1;
    cells
        .drain(1..outer)
        .map(|cell| cell.trim().to_string())
        .collect()
}

/// The text under `heading`, a `# `, `## ` or `### ` line of `page`, up to the
/// next heading of the same or a higher level.
fn section(label: &str, page: &str, heading: &str) -> String {
    let marker = format!("\n{heading}\n");
    let at = page
        .find(&marker)
        .unwrap_or_else(|| panic!("{label} has no `{heading}` heading"));
    let body = &page[at + marker.len()..];
    let level = heading.bytes().take_while(|b| *b == b'#').count();
    let end = (1..=level)
        .filter_map(|depth| body.find(&format!("\n{} ", "#".repeat(depth))))
        .min()
        .unwrap_or(body.len());
    body[..end].to_string()
}

/// `text` with every whitespace run collapsed to one space, so a sentence the
/// page wraps is matched as prose.
fn flat(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `text` with the `> ` of every block-quoted line removed, then flattened.
fn flat_unquoted(text: &str) -> String {
    let lines: Vec<&str> = text
        .lines()
        .map(|line| {
            line.strip_prefix("> ")
                .or(line.strip_prefix('>'))
                .unwrap_or(line)
        })
        .collect();
    flat(&lines.join("\n"))
}

/// Every `` `...` `` span of `text`, in order.
fn code_spans(text: &str) -> Vec<String> {
    text.split('`')
        .skip(1)
        .step_by(2)
        .map(str::to_string)
        .collect()
}

/// The table row of `page` whose first cell is `first`.
fn table_row(label: &str, page: &str, first: &str) -> Vec<String> {
    page.lines()
        .filter(|line| line.starts_with('|'))
        .map(table_cells)
        .find(|cells| cells.first().is_some_and(|cell| cell == first))
        .unwrap_or_else(|| panic!("{label} has no table row whose first cell is {first}"))
}

/// The body of `pub struct {name} {` in `source`, up to its closing `}` line.
fn struct_body(source: &str, name: &str) -> String {
    let head = format!("pub struct {name} {{");
    let start = source
        .find(&head)
        .unwrap_or_else(|| panic!("the source declares {name}"));
    let body = &source[start + head.len()..];
    let end = body
        .find("\n}")
        .unwrap_or_else(|| panic!("{name} ends with a `}}` line"));
    body[..end].to_string()
}

/// Every `pub` field of `pub struct {name}` in `source`, in declaration
/// order, each with the attribute and doc lines directly above it.
fn declared_fields(source: &str, name: &str) -> Vec<(Vec<String>, String)> {
    let body = struct_body(source, name);
    let lines: Vec<&str> = body.lines().map(str::trim).collect();
    lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            let rest = line.strip_prefix("pub ")?;
            let field = rest.split(':').next().unwrap().trim().to_string();
            let attributes = lines[..i]
                .iter()
                .rev()
                .take_while(|l| l.starts_with("#[") || l.starts_with("///"))
                .map(|l| l.to_string())
                .collect();
            Some((attributes, field))
        })
        .collect()
}

/// The field names of `pub struct {name}` in `source`, in declaration order.
/// None of the session structs renames a field, in the body or in a struct
/// attribute, so these are the serde names.
fn struct_fields(source: &str, name: &str) -> Vec<String> {
    assert!(
        !struct_body(source, name).contains("rename")
            && !struct_attributes(source, name)
                .iter()
                .any(|a| a.contains("rename")),
        "{name} renames its fields; this lint reads Rust names as serde names"
    );
    declared_fields(source, name)
        .into_iter()
        .map(|(_, field)| field)
        .collect()
}

/// The attribute lines directly above `pub struct {name}`.
fn struct_attributes(source: &str, name: &str) -> Vec<String> {
    let head = format!("pub struct {name} {{");
    let start = source
        .find(&head)
        .unwrap_or_else(|| panic!("src/graph/types.rs declares {name}"));
    source[..start]
        .lines()
        .rev()
        .take_while(|line| line.trim_start().starts_with("#["))
        .map(|line| line.trim().to_string())
        .collect()
}

fn session_struct_fields() -> (Vec<String>, Vec<String>, Vec<String>) {
    let types = src(&["graph", "types.rs"]);
    (
        struct_fields(&types, "SessionBlock"),
        struct_fields(&types, "RouteBlock"),
        struct_fields(&types, "ChatBlock"),
    )
}

/// The col-0 `session:` block of a yaml document or snippet as a mapping:
/// from the `session:` line through every indented or blank line after it.
fn session_block(label: &str, yaml: &str) -> serde_yaml::Mapping {
    let text = format!("\n{yaml}");
    let at = text
        .find("\nsession:")
        .unwrap_or_else(|| panic!("{label} has no col-0 `session:` line"));
    let mut lines = vec!["session:"];
    for line in text[at + "\nsession:".len()..].lines().skip(1) {
        if line.is_empty() || line.starts_with(' ') || line.starts_with('\t') {
            lines.push(line);
        } else {
            break;
        }
    }
    let value: serde_yaml::Value = serde_yaml::from_str(&lines.join("\n"))
        .unwrap_or_else(|e| panic!("{label}: the `session:` block is not valid YAML: {e}"));
    value
        .get("session")
        .and_then(serde_yaml::Value::as_mapping)
        .cloned()
        .unwrap_or_else(|| panic!("{label}: `session:` is not a mapping"))
}

fn mapping_keys(label: &str, mapping: &serde_yaml::Mapping) -> BTreeSet<String> {
    mapping
        .keys()
        .map(|key| {
            key.as_str()
                .unwrap_or_else(|| panic!("{label} has a non-string key {key:?}"))
                .to_string()
        })
        .collect()
}

fn nested_keys(label: &str, mapping: &serde_yaml::Mapping, key: &str) -> BTreeSet<String> {
    let nested = mapping
        .get(key)
        .and_then(serde_yaml::Value::as_mapping)
        .unwrap_or_else(|| panic!("{label}: `session.{key}` is not a mapping"));
    mapping_keys(&format!("{label} session.{key}"), nested)
}

/// Asserts the `session:` block in `yaml` spells exactly the `SessionBlock`
/// and `RouteBlock` field sets, and a subset of `ChatBlock`'s: the inline
/// keys and `agent` are exclusive, so one example cannot carry both forms.
/// Either way the documented keys load.
fn assert_block_matches_schema(label: &str, yaml: &str) {
    let (session, route, chat) = session_struct_fields();
    let block = session_block(label, yaml);
    let as_set = |fields: &[String]| fields.iter().cloned().collect::<BTreeSet<_>>();
    assert_eq!(
        mapping_keys(label, &block),
        as_set(&session),
        "{label}: `session:` keys differ from SessionBlock"
    );
    assert_eq!(
        nested_keys(label, &block, "route"),
        as_set(&route),
        "{label}: `session.route` keys differ from RouteBlock"
    );
    let documented = nested_keys(label, &block, "chat");
    assert!(
        documented.is_subset(&as_set(&chat)),
        "{label}: `session.chat` keys {documented:?} are not all ChatBlock fields {chat:?}"
    );
}

/// The delegating keys of `ChatBlock`, which an inline example cannot carry
/// live beside `instructions` and so shows commented out.
const DELEGATE_CHAT_KEYS: [&str; 2] = ["agent", "variables"];

/// Asserts the live `session.chat` keys of `yaml` plus the delegating keys
/// spell every `ChatBlock` field, so an inline example documents the whole
/// struct once the commented-out alternative is counted.
fn assert_inline_chat_keys_complete_the_schema(label: &str, yaml: &str) {
    let (_, _, chat) = session_struct_fields();
    let mut live_and_commented = nested_keys(label, &session_block(label, yaml), "chat");
    for key in DELEGATE_CHAT_KEYS {
        assert!(
            !live_and_commented.contains(key),
            "{label}: an inline example carries `{key}:` live under `session.chat`; \
             it is exclusive with `instructions` and must stay commented out"
        );
    }
    live_and_commented.extend(DELEGATE_CHAT_KEYS.map(str::to_string));
    assert_eq!(
        live_and_commented,
        chat.iter().cloned().collect::<BTreeSet<_>>(),
        "{label}: the live `session.chat` keys plus the commented-out `agent` and `variables` must spell every ChatBlock field"
    );
}

/// The first fenced yaml block of `text`.
fn first_yaml_block(label: &str, text: &str) -> String {
    text.split("```yaml\n")
        .nth(1)
        .and_then(|rest| rest.split("\n```").next())
        .unwrap_or_else(|| panic!("{label} has no ```yaml block"))
        .to_string()
}

/// A code format string as the wiki quotes it: the agent, session and key
/// holes as `<name>` and `<key>`, the chat agent's and the graph agent's as
/// `<chat-agent>` and `<graph-agent>` (or `<agent>` where the session's
/// previous chat agent is meant), the session hole of a typed-back command
/// as `<session>`, the input placeholder spelled out, and the
/// declared-variables hole as its three-name example.
fn with_placeholders(literal: &str) -> String {
    let role = src(&["config", "role.rs"]);
    literal
        .replace("{key}", "<key>")
        .replace("{name}", "<name>")
        .replace("{session_name}", "<name>")
        .replace("{session}", "<session>")
        .replace("{previous}", "<agent>")
        .replace("{delegate_name}", "<chat-agent>")
        .replace("{graph_agent}", "<graph-agent>")
        .replace("{agent_name}", "<graph-agent>")
        .replace(
            "{INPUT_PLACEHOLDER}",
            &const_str(&role, "INPUT_PLACEHOLDER"),
        )
        .replace("{declared_text}", "declared: a, b, c")
}

/// The literals of a `const NAME: [&str; N] = [...]` in `source`, whatever
/// its visibility.
fn const_str_array(source: &str, name: &str) -> Vec<String> {
    let head = format!("const {name}: [&str; ");
    let start = source
        .find(&head)
        .unwrap_or_else(|| panic!("the source declares {name}"));
    let body = &source[start..];
    let end = body
        .find("];")
        .unwrap_or_else(|| panic!("{name} ends with `];`"));
    let literals = string_literals(&body[..end]);
    let declared: usize = body[head.len()..]
        .split(']')
        .next()
        .and_then(|n| n.trim().parse().ok())
        .unwrap_or_else(|| panic!("{name} declares its length"));
    assert_eq!(literals.len(), declared, "{name} holds {declared} entries");
    literals
}

/// The text of a source file before its `mod tests` block, so a pin on
/// production code never matches a copy of the same text that a unit test
/// holds in a string literal. A file whose test module is not found that
/// way fails rather than being read whole.
fn before_test_module(source: &str) -> &str {
    source
        .split_once("\n#[cfg(test)]\nmod tests {")
        .map(|(before, _)| before)
        .expect("the source has a `#[cfg(test)] mod tests {` block")
}

/// The directory a workspace session for an agent lives in, as the wiki
/// spells it: the path `paths::workspace_agent_sessions_dir` builds under the
/// workspace config dir, with `<agent>` for the name.
fn workspace_agent_session_dir_literal() -> String {
    let paths = src(&["config", "paths.rs"]);
    let body = fn_body(&paths, "pub fn workspace_agent_sessions_dir");
    let agents = body
        .find("AGENTS_DIR_NAME")
        .expect("the agent session dir joins AGENTS_DIR_NAME");
    let sessions = body
        .find("SESSIONS_DIR_NAME")
        .expect("the agent session dir joins SESSIONS_DIR_NAME");
    assert!(
        agents < sessions,
        "agents/<name>/sessions, in that order:\n{body}"
    );
    let config = src(&["config", "mod.rs"]);
    format!(
        "`{}/{}/<agent>/{}/`",
        const_str(&config, "WORKSPACE_COYOTE_DIR_NAME"),
        const_str(&config, "AGENTS_DIR_NAME"),
        const_str(&config, "SESSIONS_DIR_NAME")
    )
}

/// The paragraph of `page` whose first line starts with `lead`: that line
/// and every following line up to the next blank one or the next bullet,
/// so a list item set directly under the paragraph is not read as part of
/// it.
fn paragraph(label: &str, page: &str, lead: &str) -> String {
    let mut lines = page.lines().skip_while(|line| !line.starts_with(lead));
    let first = lines
        .next()
        .unwrap_or_else(|| panic!("{label} has no paragraph opening {lead:?}"));
    let mut out = vec![first];
    out.extend(lines.take_while(|line| {
        let line = line.trim();
        !line.is_empty() && !line.starts_with("- ") && !line.starts_with("* ")
    }));
    out.join("\n")
}

/// The comment text on the `tools:` entry of the col-0 `session:` block of
/// `yaml` and on the lines under it (its list items and their continuation
/// comments), flattened. The block is delimited the way `session_block`
/// delimits it.
fn session_tools_comment(yaml: &str) -> String {
    let text = format!("\n{yaml}");
    let at = text.find("\nsession:").expect("a col-0 `session:` line");
    let block: Vec<&str> = text[at + 1..]
        .lines()
        .enumerate()
        .take_while(|(i, line)| *i == 0 || line.is_empty() || line.starts_with([' ', '\t']))
        .map(|(_, line)| line)
        .collect();
    let indent_of = |line: &str| line.len() - line.trim_start().len();
    let tools = block
        .iter()
        .position(|line| line.trim_start().starts_with("tools:"))
        .expect("the session block has a `tools:` entry");
    let indent = indent_of(block[tools]);
    let comments: Vec<&str> = block[tools..]
        .iter()
        .enumerate()
        .take_while(|(i, line)| *i == 0 || line.trim().is_empty() || indent_of(line) > indent)
        .filter_map(|(_, line)| line.split_once('#').map(|(_, comment)| comment))
        .collect();
    flat(&comments.join(" "))
}

/// The comment text on the `  chat:` line of `yaml` and on the comment-only
/// lines under it, up to the first live key of the block, flattened.
fn chat_block_lead_comment(yaml: &str) -> String {
    let text = format!("\n{yaml}");
    let at = text
        .find("\n  chat:")
        .expect("a `  chat:` line under `session:`");
    let comments: Vec<&str> = text[at + 1..]
        .lines()
        .enumerate()
        .take_while(|(i, line)| {
            *i == 0 || line.trim().is_empty() || line.trim_start().starts_with('#')
        })
        .filter_map(|(_, line)| line.split_once('#').map(|(_, comment)| comment))
        .collect();
    flat(&comments.join(" "))
}

fn denied_prefixes() -> Vec<String> {
    let validator = src(&["graph", "validator.rs"]);
    let prefixes = const_str_array(&validator, "CHAT_TOOL_DENY_PREFIXES");
    assert!(
        prefixes.iter().all(|p| p.ends_with("__")),
        "every denied prefix ends with `__`: {prefixes:?}"
    );
    prefixes
}

/// The description of `.run` as `REPL_COMMANDS` in `src/repl/mod.rs` spells it.
fn run_command_description() -> String {
    let source = src(&["repl", "mod.rs"]);
    let start = source
        .find("static REPL_COMMANDS")
        .expect("src/repl/mod.rs declares REPL_COMMANDS");
    let block = &source[start..];
    let end = block
        .find("\n});")
        .expect("the REPL_COMMANDS block ends with a `});` line");
    let literals = string_literals(&block[..end]);
    let at = literals
        .iter()
        .position(|l| l == ".run")
        .expect("REPL_COMMANDS has a `.run` entry");
    literals
        .get(at + 1)
        .cloned()
        .expect("the `.run` entry carries a description")
}

/// The teaching sentence `no_session_block_text` formats, with `<name>` in
/// the agent's place.
fn teaching_sentence() -> String {
    let parser = src(&["graph", "parser.rs"]);
    let literals = string_literals(&fn_body(&parser, "pub fn no_session_block_text"));
    assert_eq!(
        literals.len(),
        1,
        "no_session_block_text has one format string"
    );
    literals[0].replace("{agent_name}", "<name>")
}

/// The words of `text` in lowercase with punctuation stripped, for
/// word-bounded phrase checks.
fn words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric())
                .to_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

fn phrase_hits(text: &str) -> Vec<String> {
    let words = words(text);
    let mut hits = Vec::new();
    for pair in words.windows(2) {
        if (pair[0] == "as" && pair[1] == "of") || (pair[0] == "new" && pair[1] == "in") {
            hits.push(pair.join(" "));
        }
    }
    if words.iter().any(|w| w == "previously") {
        hits.push("previously".to_string());
    }
    hits
}

/// The `tools:` comment in the example's `session:` block enumerates the
/// refused tool families; it must name every denied prefix.
#[test]
fn example_tools_comment_names_every_denied_prefix() {
    let prefixes = denied_prefixes();
    let comment = session_tools_comment(&read(repo_root().join("graph.example.yaml")));
    for prefix in prefixes {
        assert!(
            comment.contains(&prefix),
            "the graph.example.yaml `tools:` comment does not name {prefix}: {comment}"
        );
    }
}

#[test]
fn string_literals_drops_line_continuations_like_rustc() {
    let source = "format!(\n    \"one \\\n     two\"\n)";
    assert_eq!(string_literals(source), ["one two"]);
    assert_eq!(string_literals(r#"a "x\"y" b "\\n" c"#), ["x\"y", "\\n"]);
}

/// The scraper behind `agent_events` returns every `agent.*` arm of an
/// `as_str`, a newly added one included, and nothing from other families.
/// Runs without a wiki checkout.
#[test]
fn agent_events_in_returns_a_newly_added_agent_arm() {
    let source = "impl HookEvent {\n\
                  \x20   pub fn as_str(&self) -> &'static str {\n\
                  \x20       match self {\n\
                  \x20           Self::AgentStarted => \"agent.started\",\n\
                  \x20           Self::AgentCompleted => \"agent.completed\",\n\
                  \x20           Self::AgentInterrupted => \"agent.interrupted\",\n\
                  \x20           Self::AgentFailed => \"agent.failed\",\n\
                  \x20           Self::AgentPaused => \"agent.paused\",\n\
                  \x20           Self::ToolCalled => \"tool.called\",\n\
                  \x20       }\n\
                  \x20   }\n\
                  \n\
                  \x20   pub fn other(&self) -> &'static str {\n\
                  \x20       \"agent.not_an_arm\"\n\
                  \x20   }\n\
                  }\n";
    assert_eq!(
        agent_events_in(source),
        [
            "agent.started",
            "agent.completed",
            "agent.interrupted",
            "agent.failed",
            "agent.paused",
        ]
    );
}

/// The retired-wording walk reads regular `*.md` files only: a directory
/// named like a page is skipped rather than read. Runs without a wiki
/// checkout.
#[test]
fn markdown_pages_skips_a_directory_named_like_a_page() {
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir =
        std::env::temp_dir().join(format!("coyote-wiki-pages-{}-{unique}", std::process::id()));
    fs::create_dir_all(dir.join("Folder.md")).unwrap();
    fs::write(dir.join("Page.md"), "page\n").unwrap();
    fs::write(dir.join("notes.txt"), "notes\n").unwrap();

    let pages = markdown_pages(&dir);
    let _ = fs::remove_dir_all(&dir);
    assert_eq!(pages, [dir.join("Page.md")]);
}

/// The gated graph agent the child-session tests hold mid-run relies on the
/// script node runner killing its child when the run is dropped; pin that
/// the runner still asks for it.
#[test]
fn script_node_runner_kills_its_child_on_drop() {
    let body = fn_body(&src(&["graph", "script.rs"]), "pub async fn execute(");
    assert!(body.contains("kill_on_drop(true)"), "{body}");
}

#[test]
fn section_scopes_level_one_and_level_two_headings() {
    let page = "intro\n\n# A\n\na body\n\n## A1\n\na1 body\n\n# B\n\nb body\n";
    assert_eq!(
        section("fixture", page, "# A"),
        "\na body\n\n## A1\n\na1 body\n"
    );
    assert_eq!(section("fixture", page, "## A1"), "\na1 body\n");
    assert_eq!(section("fixture", page, "# B"), "\nb body\n");
}

#[test]
fn wording_for_graph_agents_without_sessions_is_gone() {
    let Some(wiki) = wiki_dir() else { return };
    for page in PAGES {
        assert!(
            wiki.join(page).is_file(),
            "{} has no {page}",
            wiki.display()
        );
    }
    let retired = [
        "do not support sessions",
        "does not support sessions",
        "runs the graph fresh",
    ];
    let mut hits = Vec::new();
    for path in markdown_pages(&wiki) {
        let text = flat(&read(&path));
        for needle in retired {
            if text.contains(needle) {
                hits.push(format!("{}: {needle:?}", path.display()));
            }
        }
    }
    assert!(hits.is_empty(), "{}", hits.join("\n"));

    let repl = flat(&read(wiki.join("REPL.md")));
    assert!(
        !repl.contains("is not supported inside a graph-based agent"),
        "REPL.md still carries the `.undo` note for graph agents"
    );
}

#[test]
fn repl_run_row_and_section_match_the_command_literal() {
    let description = run_command_description();
    assert!(
        description.starts_with("Run the graph"),
        "the `.run` description reads {description:?}"
    );

    let Some(wiki) = wiki_dir() else { return };
    let repl = read(wiki.join("REPL.md"));
    let row = table_row("REPL.md", &repl, "`.run`");
    assert_eq!(
        row.get(1).map(String::as_str),
        Some(description.as_str()),
        "the REPL.md `.run` row does not read the command's description"
    );
    let heading = format!("## `.run` - {description}");
    let run = section("REPL.md", &repl, &heading);
    let run_flat = flat(&run);
    for needle in [
        ".run <prompt>",
        "`.macro run`",
        "`{{initial_prompt}}`",
        "`COYOTE_GRAPH_ROUTE=forced`",
        "`.undo` restores the bare prompt",
    ] {
        assert!(
            run_flat.contains(needle),
            "the `.run` section does not say {needle:?}"
        );
    }
    let agent_section = section("REPL.md", &repl, "## `.agent` - Chat with an AI agent");
    assert!(
        agent_section.contains("| `.run`"),
        "the `.run` row sits in the `.agent` command table"
    );
    for heading in [
        "## `.session` - Session management",
        "## `.agent` - Chat with an AI agent",
    ] {
        let text = flat(&section("REPL.md", &repl, heading));
        assert!(
            text.contains("`session:` block"),
            "{heading} does not mention the `session:` block"
        );
    }
}

#[test]
fn documented_session_block_keys_are_the_schema_fields() {
    let (session, route, chat) = session_struct_fields();
    assert_eq!(session, ["expose", "route", "chat"]);
    assert_eq!(route, ["model", "instructions"]);
    assert_eq!(
        chat,
        [
            "model",
            "instructions",
            "memory",
            "tools",
            "agent",
            "variables"
        ]
    );
    let example = read(repo_root().join("graph.example.yaml"));
    assert_block_matches_schema("graph.example.yaml", &example);
    assert_inline_chat_keys_complete_the_schema("graph.example.yaml", &example);
    assert!(
        example.contains("\n    # agent: research-helper\n"),
        "graph.example.yaml shows `agent:` commented out under `session.chat`"
    );
    assert!(
        example.contains("\n    # variables: { tone: terse }\n"),
        "graph.example.yaml shows `variables:` commented out under `session.chat`"
    );
    assert!(
        example.contains("Required unless `agent:` is set"),
        "graph.example.yaml says `instructions:` is required unless `agent:` is set"
    );
    let comments = chat_block_lead_comment(&example);
    for needle in [
        "`agent` is exclusive with `instructions`, `model` and any non-default `memory`/`tools` below",
        "`variables` pre-sets variables that agent declares and is refused without `agent`",
    ] {
        assert!(
            comments.contains(needle),
            "the graph.example.yaml `chat:` comment does not say {needle:?}"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let sessions = section(SENTINEL_PAGE, &page, "# Sessions");
    let yaml = first_yaml_block("Graph-Agents.md # Sessions", &sessions);
    assert_block_matches_schema("Graph-Agents.md # Sessions", &yaml);
    assert_inline_chat_keys_complete_the_schema("Graph-Agents.md # Sessions", &yaml);
    for line in [
        "\n    # agent: research-helper\n",
        "\n    # variables: { tone: terse }\n",
    ] {
        assert!(
            yaml.contains(line),
            "the Graph-Agents.md # Sessions yaml does not show {line:?} commented out under `chat:`"
        );
    }
    assert_eq!(
        page.matches("\nsession:").count(),
        3,
        "Graph-Agents.md spells the block three times: in the top-level yaml, under # Sessions and in the delegating example"
    );
    let top = page
        .split("```yaml\nname: my-graph-agent\n")
        .nth(1)
        .and_then(|rest| rest.split("\n```").next())
        .expect("the top-level fields yaml block");
    assert_block_matches_schema("Graph-Agents.md top-level yaml", top);
    assert_inline_chat_keys_complete_the_schema("Graph-Agents.md top-level yaml", top);
    let delegating = first_yaml_block(
        "Graph-Agents.md delegate subsection",
        &section(SENTINEL_PAGE, &page, DELEGATE_HEADING),
    );
    assert_eq!(
        nested_keys(
            "Graph-Agents.md delegate subsection",
            &session_block("Graph-Agents.md delegate subsection", &delegating),
            "chat"
        ),
        DELEGATE_CHAT_KEYS.map(str::to_string).into_iter().collect(),
        "the delegating example's `session.chat` carries exactly `agent` and `variables`"
    );
    assert!(
        flat(&page).contains("- **`session`:**"),
        "Graph-Agents.md lists `session` among the top-level field bullets"
    );
}

#[test]
fn deny_sentence_names_exactly_the_denied_prefixes() {
    let prefixes = denied_prefixes();
    let expected: BTreeSet<String> = prefixes.iter().cloned().collect();
    assert_eq!(expected.len(), prefixes.len());

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let sessions = section(SENTINEL_PAGE, &page, "# Sessions");
    let paragraph = sessions
        .split("\n\n")
        .find(|p| p.trim_start().starts_with(DENY_LEAD))
        .unwrap_or_else(|| panic!("the Sessions section has a paragraph opening {DENY_LEAD:?}"));
    let mut spans = code_spans(paragraph);
    assert_eq!(spans.first().map(String::as_str), Some("chat.tools"));
    spans.remove(0);
    let documented: BTreeSet<String> = spans
        .iter()
        .map(|span| span.trim_end_matches('*').to_string())
        .collect();
    assert_eq!(
        documented.len(),
        spans.len(),
        "the deny sentence names a tool twice: {spans:?}"
    );
    assert_eq!(
        documented, expected,
        "the deny sentence differs from CHAT_TOOL_DENY_PREFIXES"
    );
}

/// Nothing is denied in `chat.tools` by NAME any more, so the by-name
/// vocabulary the rule used to carry must be gone from every place a reader
/// learns the rule: the wiki's chat-tools section (incl. the dropped
/// `fetch_url_via_*` carve-out), the example's `tools:` comment, and the two
/// refusal messages themselves. Only the prefix families may be named.
#[test]
fn usage_probe_no_tool_is_named_as_denied_anywhere_the_rule_is_taught() {
    const RETIRED_NAMES: &[&str] = &[
        "fs_write",
        "fs_patch",
        "fs_rm",
        "fs_mkdir",
        "execute_command",
        "git_command",
        "execute_py_code",
        "execute_sql_code",
        "send_mail",
        "send_twilio",
        "fetch_url_via",
    ];
    const RETIRED_PHRASES: &[&str] = &["write/exec/send", "write/spawn", "read-class egress"];
    let prefixes = denied_prefixes();

    let check = |label: &str, text: &str| {
        let flat = flat(text);
        for needle in RETIRED_NAMES.iter().chain(RETIRED_PHRASES) {
            assert!(
                !flat.contains(needle),
                "{label} still names {needle:?} as part of the chat.tools rule: {flat}"
            );
        }
        for prefix in &prefixes {
            assert!(
                flat.contains(prefix.as_str()),
                "{label} must still name the refused family {prefix}: {flat}"
            );
        }
    };

    // The example's comment and the two messages are repo text: ungated.
    check(
        "the graph.example.yaml `tools:` comment",
        &session_tools_comment(&read(repo_root().join("graph.example.yaml"))),
    );
    let validator = src(&["graph", "validator.rs"]);
    let (families, _) = denied_chat_tool_messages(&validator);
    check("the denied-tool message", &families);
    let parser = src(&["graph", "parser.rs"]);
    assert!(
        !flat(&parser).contains("write/spawn"),
        "parser.rs still carries the old write/spawn wording"
    );

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    check(
        "the wiki `### Tools in the chat turn` section",
        &section(SENTINEL_PAGE, &page, "### Tools in the chat turn"),
    );
    let sessions = section(SENTINEL_PAGE, &page, "# Sessions");
    check("the wiki validation bullet", &flat(&sessions));
}

/// The two sentences `denied_chat_tool_message` prints, with `{tool}` still
/// in place: the one naming every refused family, then the `mesh__` one.
fn denied_chat_tool_messages(validator: &str) -> (String, String) {
    let literals = string_literals(&fn_body(validator, "pub fn denied_chat_tool_message("));
    let find = |needle: &str| {
        literals
            .iter()
            .find(|l| l.contains("is not allowed in the chat turn (") && l.contains(needle))
            .cloned()
            .unwrap_or_else(|| {
                panic!("denied_chat_tool_message has no deny sentence carrying {needle:?}")
            })
    };
    (
        find("built-in families are refused"),
        find("the mesh tools follow"),
    )
}

/// A `mesh__*` entry in `session.chat.tools` is refused with a sentence
/// pointing at `.mesh on` / `.mesh off`, and the chat-tools section quotes
/// it for `mesh__send` while saying where the tools do come from.
#[test]
fn the_mesh_deny_message_points_at_the_mesh_commands_and_the_wiki_quotes_it() {
    let validator = src(&["graph", "validator.rs"]);
    let (_, mesh) = denied_chat_tool_messages(&validator);
    assert!(mesh.is_ascii(), "{mesh}");
    assert!(mesh.ends_with("run .mesh on"), "{mesh}");
    for needle in [".mesh on", ".mesh off", "session.chat.tools"] {
        assert!(
            mesh.contains(needle),
            "the mesh deny message must point at {needle}: {mesh}"
        );
    }
    let quoted = mesh.replace("{tool}", "mesh__send");

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let tools = flat(&section(SENTINEL_PAGE, &page, "### Tools in the chat turn"));
    assert!(
        tools.contains(&quoted),
        "the chat-tools section does not quote {quoted:?}"
    );
    for needle in ["`.mesh on`", "`.mesh off`", "global mesh"] {
        assert!(
            tools.contains(needle),
            "the chat-tools section does not say {needle}"
        );
    }
}

#[test]
fn hook_pages_carry_the_graph_turn_variables() {
    let finish = fn_body(&src(&["repl", "mod.rs"]), "fn finish");
    for var in GRAPH_TURN_VARS {
        assert!(
            finish.contains(&format!("\"{var}\"")),
            "TurnBracket::finish in src/repl/mod.rs pushes {var} onto the turn extras"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let hooks = read(wiki.join("Hooks.md"));
    for event in ["turn.completed", "turn.interrupted", "turn.failed"] {
        let row = table_row("Hooks.md", &hooks, &format!("`{event}`"));
        let extras = &row[2];
        for var in GRAPH_TURN_VARS {
            assert!(
                extras.contains(&format!("`{var}`")),
                "the Hooks.md `{event}` row does not list {var}: {extras}"
            );
        }
    }
    let started = table_row("Hooks.md", &hooks, "`turn.started`");
    for var in GRAPH_TURN_VARS {
        assert!(
            !started[2].contains(var),
            "the Hooks.md `turn.started` row must not list {var}"
        );
    }
    let footnote = flat(&hooks);
    for needle in [
        "`turn.started` fires before the branch is decided and never carries them",
        "`classified` (the router decided) or `forced` (`.run <prompt>`)",
        &format!(
            "A `chat` turn under a graph agent engaged with a `chat.agent` adds `{GRAPH_CHAT_AGENT}`, the name of the chat agent engaged for the block; run turns and `turn.started` never carry it"
        ),
    ] {
        assert!(
            footnote.contains(needle),
            "Hooks.md does not say {needle:?}"
        );
    }

    let env = read(wiki.join("Environment-Variables.md"));
    let branch = table_row(
        "Environment-Variables.md",
        &env,
        &format!("`{GRAPH_BRANCH}`"),
    );
    for needle in [
        "`run` or `chat`",
        "`turn.completed`",
        "`turn.interrupted`",
        "`turn.failed`",
    ] {
        assert!(
            branch[1].contains(needle),
            "the {GRAPH_BRANCH} row does not say {needle:?}: {}",
            branch[1]
        );
    }
    let route = table_row(
        "Environment-Variables.md",
        &env,
        &format!("`{GRAPH_ROUTE}`"),
    );
    for needle in ["`classified`", "`forced`", &format!("`{GRAPH_BRANCH}`")] {
        assert!(
            route[1].contains(needle),
            "the {GRAPH_ROUTE} row does not say {needle:?}: {}",
            route[1]
        );
    }
    let chat_agent = table_row(
        "Environment-Variables.md",
        &env,
        &format!("`{GRAPH_CHAT_AGENT}`"),
    );
    for needle in [
        "The config agent engaged for the block's `chat.agent`",
        "`turn.completed`",
        "`turn.interrupted`",
        "`turn.failed`",
        "branch was `chat`",
    ] {
        assert!(
            chat_agent[1].contains(needle),
            "the {GRAPH_CHAT_AGENT} row does not say {needle:?}: {}",
            chat_agent[1]
        );
    }
}

#[test]
fn sessions_section_quotes_the_teaching_sentence_and_the_routing_line() {
    let sentence = teaching_sentence();
    assert!(sentence.contains("`session:` block"), "{sentence}");
    let route = src(&["graph", "route.rs"]);
    let last_run = src(&["graph", "last_run.rs"]);
    let code_needles = [
        (&route, "routing: run"),
        (&route, "routing: chat"),
        (&last_run, "Last graph run (completed "),
        (&last_run, "### Output"),
        (&last_run, "### Exposed state"),
        (&last_run, "### Trace"),
    ];
    for (source, needle) in code_needles {
        assert!(
            source.contains(needle),
            "the code no longer spells {needle:?}"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let sessions = flat_unquoted(&section(SENTINEL_PAGE, &page, "# Sessions"));
    assert!(
        sessions.contains(&flat(&sentence)),
        "the Sessions section does not quote the teaching sentence {sentence:?}"
    );
    for (_, needle) in code_needles {
        assert!(
            sessions.contains(needle),
            "the Sessions section does not show {needle:?}"
        );
    }
    for needle in [
        TYPO_CAVEAT,
        "`.run <prompt>`",
        "`.macro run`",
        "`last_run:`",
        &workspace_agent_session_dir_literal(),
        "`.undo`",
        "`agent__spawn`",
        "without `last_run:`",
        "`llm.request.*`",
        &format!("`{GRAPH_BRANCH}`"),
        &format!("`{GRAPH_ROUTE}`"),
    ] {
        assert!(
            sessions.contains(needle),
            "the Sessions section does not say {needle:?}"
        );
    }
    let limitations = flat(&section(SENTINEL_PAGE, &page, "# Limitations / Gotchas"));
    assert!(
        limitations.contains("`sesion:`"),
        "the Limitations list does not carry the mistyped-block-name gotcha"
    );
}

/// The run record's trace lines end in the route tail the console narration
/// prints, so the fallback mark the page documents is the one constant the
/// code spells it with.
#[test]
fn sessions_section_describes_the_trace_line_tails_with_the_code_suffix() {
    let logging = src(&["graph", "logging.rs"]);
    let suffix = const_str(&logging, "FALLBACK_SUFFIX");
    assert!(
        suffix.starts_with(' '),
        "the suffix follows the target: {suffix:?}"
    );
    let route_tail = fn_body(&logging, "pub(super) fn route_suffix");
    assert!(
        route_tail.contains("FALLBACK_SUFFIX"),
        "route_suffix marks a fallback hop with FALLBACK_SUFFIX:\n{route_tail}"
    );
    let last_run = src(&["graph", "last_run.rs"]);
    assert!(
        fn_body(&last_run, "pub fn render(&self)").contains("route_suffix("),
        "the stored trace renders its tails through route_suffix"
    );

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let sessions = flat_unquoted(&section(SENTINEL_PAGE, &page, "# Sessions"));
    for needle in [
        "`-> <node>`".to_string(),
        "`-> END`".to_string(),
        format!("`-> <node>{suffix}`"),
    ] {
        assert!(
            sessions.contains(&needle),
            "the Sessions section does not describe the trace tail {needle}"
        );
    }
    assert!(
        sessions.contains(&format!("`fallback:` edge renders as `-> <node>{suffix}`")),
        "the Sessions section does not tie the suffix to the `fallback:` edge"
    );
}

#[test]
fn only_the_nested_session_keys_are_rejected() {
    let types = src(&["graph", "types.rs"]);
    let deny = "#[serde(deny_unknown_fields)]";
    assert!(
        !struct_attributes(&types, "Graph").iter().any(|a| a == deny),
        "Graph rejects unknown top-level keys; the typo caveat on the wiki is stale"
    );
    for name in ["SessionBlock", "RouteBlock", "ChatBlock"] {
        assert!(
            struct_attributes(&types, name).iter().any(|a| a == deny),
            "{name} accepts unknown keys; the wiki says the nested keys are checked"
        );
    }
    let parser = src(&["graph", "parser.rs"]);
    let hint = fn_body(&parser, "fn enhance_yaml_error");
    assert!(
        hint.contains("Optional top-level block: `session` (keys: expose, route, chat)."),
        "the unknown-field hint names the session block"
    );
    assert!(
        hint.contains(
            "Optional top-level list: `carry` (state keys remembered into the next run of a session)."
        ),
        "the unknown-field hint names the carry list"
    );
}

/// The example documents `carry:` as a commented block whose figures are
/// the ones the code enforces: the string cap and the reserved key names
/// are scraped from their constants rather than trusted as prose.
#[test]
fn graph_example_documents_the_carry_list() {
    let example = read(repo_root().join("graph.example.yaml"));
    let block = example
        .split("# Carried state (optional)\n")
        .nth(1)
        .and_then(|rest| rest.split("\n\n").next())
        .expect("graph.example.yaml has a `Carried state (optional)` banner");
    for needle in [
        "seeded back into `initial_state` on the next run",
        "beat the `initial_state` defaults",
        "lose to a parent node's\n# `inputs:`",
        "must not share a name with a variable",
        "\n# carry:\n#   - final_report",
    ] {
        assert!(
            block.contains(needle),
            "the graph.example.yaml carry block does not say {needle:?}:\n{block}"
        );
    }

    let last_run = src(&["graph", "last_run.rs"]);
    assert!(
        last_run.contains("pub const CARRY_VALUE_BYTES: usize = 16 * 1024;"),
        "CARRY_VALUE_BYTES changed; update the `16 KiB` figure in graph.example.yaml and this pin"
    );
    assert!(
        block.contains("Strings over 16 KiB are cut from the front"),
        "the carry block does not state the 16 KiB string cap:\n{block}"
    );

    let graph_mod = src(&["graph", "mod.rs"]);
    let reserved = graph_mod
        .split("const RESERVED_STATE_KEYS: [&str; 2] = [")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .expect("RESERVED_STATE_KEYS is a two-entry literal in graph/mod.rs");
    for key in reserved.split(',').map(|k| k.trim().trim_matches('"')) {
        assert!(
            block.contains(&format!("`{key}`")),
            "the carry block does not name the reserved key `{key}`:\n{block}"
        );
    }
}

#[test]
fn validation_bullets_quote_the_messages() {
    let validator = src(&["graph", "validator.rs"]);
    let parser = src(&["graph", "parser.rs"]);
    let pass = fn_body(&validator, "fn validate_session_block(&self");
    let tail_start = validator
        .find("pub const CHAT_MEMORY_INLINED_TAIL")
        .expect("validator.rs declares CHAT_MEMORY_INLINED_TAIL");
    let tail = &validator[tail_start..];
    let tail_end = tail
        .find(";\n")
        .expect("the const ends with `;` at the end of a line");
    let tail = tail[..tail_end].to_string();
    let messages = [
        string_literals(&fn_body(&validator, "pub fn denied_chat_tool_message")),
        string_literals(&pass),
        string_literals(&tail),
        string_literals(&fn_body(&parser, "fn validate_session_block(graph")),
        string_literals(&fn_body(&validator, "fn validate_session_chat_agent")),
    ]
    .concat();
    let fragments = [
        "session.chat.instructions must be non-empty",
        "is not declared anywhere (add it to initial_state, or have a node write it via state_updates / output_schema)",
        "is not allowed in the chat turn (the agent__, job__, todo__, user__, memory__ and mesh__ built-in families are refused)",
        "is not allowed in the chat turn (the mesh tools follow .mesh on and .mesh off, not session.chat.tools); drop it from the list and run .mesh on",
        "must name a GLOBAL tool declared for this agent (agent-local tools.* subcommands are not allowed)",
        "references unknown model",
        "tools unavailable on",
        "(no function calling)",
        "; the MEMORY.md section is inlined with the without-tools cap",
        "function calling is disabled (function_calling_support: false), so these tools will not be declared",
        "memory is disabled (memory: false), so no MEMORY.md section and no memory tools",
    ];
    // The delegating messages are quoted twice: in the Validation bullets
    // and in the Sessions subsection that teaches `chat.agent`.
    let delegate_fragments: Vec<String> = [
        "session.chat.agent must be non-empty",
        "session.chat.agent must be a plain agent name (no path separators or reserved names)",
        "session.chat.agent is exclusive with instructions, model, memory and tools",
        "session.chat.agent must not name the graph agent itself",
        "session.chat.variables value for '{key}' must not contain '{INPUT_PLACEHOLDER}'",
        "session.chat.variables requires session.chat.agent",
        "session.chat.agent must name a config agent (config.yaml); '{name}' is a graph agent",
        "session.chat.agent must name a config agent (config.yaml); '{name}' has no config.yaml",
        "session.chat.variables names '{key}', which agent '{name}' does not declare ({declared_text})",
    ]
    .into_iter()
    .map(|fragment| {
        assert!(
            messages.iter().any(|l| l.contains(fragment)),
            "no session message in the code carries {fragment:?}"
        );
        with_placeholders(fragment)
    })
    .collect();
    for fragment in fragments {
        assert!(
            messages.iter().any(|l| l.contains(fragment)),
            "no session message in the code carries {fragment:?}"
        );
    }
    for fragment in &delegate_fragments {
        assert!(
            !fragment.contains(['{', '}']),
            "{fragment:?} still has a format hole; extend with_placeholders"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let validation = flat(&section(SENTINEL_PAGE, &page, "# Validation"));
    let delegate = flat(&section(SENTINEL_PAGE, &page, DELEGATE_HEADING));
    for fragment in fragments {
        assert!(
            validation.contains(fragment),
            "the Validation section does not quote {fragment:?}"
        );
    }
    for fragment in &delegate_fragments {
        assert!(
            validation.contains(fragment),
            "the Validation section does not quote {fragment:?}"
        );
        assert!(
            delegate.contains(fragment),
            "the delegate subsection does not quote {fragment:?}"
        );
    }
    for needle in [
        "**Errors (abort startup)**",
        "**Warnings (printed, execution continues)**",
    ] {
        assert!(
            validation.contains(needle),
            "the Validation section lost {needle:?}"
        );
    }
}

/// The chat turn's no-function-calling warning names what the block asked
/// for and lost: the listed tools, else the memory tools, else the mesh
/// tools (which arrive from the global mesh state, never from the list).
/// The three subjects are distinct, the mesh one ends on where the tools
/// come from, and the Sessions section quotes the listed and mesh forms
/// with `<model>` in place. The code side is checked on every run.
#[test]
fn the_chat_turn_warning_names_the_listed_memory_or_mesh_tools_and_the_wiki_quotes_it() {
    let turn = src(&["graph", "session_turn.rs"]);
    let validator = src(&["graph", "validator.rs"]);
    let memory = const_str(&validator, "CHAT_MEMORY_UNAVAILABLE_PREFIX");
    let mesh = const_str(&turn, "CHAT_MESH_UNAVAILABLE_PREFIX");
    let mesh_tail = const_str(&turn, "CHAT_MESH_FOLLOWS_TAIL");
    let body = fn_body(&turn, "fn warn_tools_unavailable(");
    let listed = string_literals(&body)
        .into_iter()
        .find(|l| l.starts_with("session.chat.tools: "))
        .expect("warn_tools_unavailable keeps the listed-tools subject");
    for (label, subject) in [("listed", &listed), ("memory", &memory), ("mesh", &mesh)] {
        assert!(
            subject.is_ascii(),
            "the {label} subject is not ASCII: {subject}"
        );
        assert!(
            subject.ends_with("tools unavailable"),
            "the {label} subject does not end on `tools unavailable`: {subject}"
        );
    }
    assert_ne!(listed, memory);
    assert_ne!(memory, mesh);
    assert!(mesh.starts_with("session.chat: mesh"), "{mesh}");
    assert!(
        mesh_tail.is_ascii() && mesh_tail.ends_with(".mesh on and .mesh off"),
        "{mesh_tail}"
    );
    for name in [
        "CHAT_MEMORY_UNAVAILABLE_PREFIX",
        "CHAT_MESH_UNAVAILABLE_PREFIX",
        "CHAT_MESH_FOLLOWS_TAIL",
    ] {
        assert!(
            body.contains(name),
            "warn_tools_unavailable does not use {name}"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let sessions = flat(&section(SENTINEL_PAGE, &page, "# Sessions"));
    for quoted in [
        format!("`Warning: {listed} on '<model>' (no function calling)`"),
        format!("`Warning: {mesh} on '<model>' (no function calling){mesh_tail}`"),
    ] {
        assert!(
            sessions.contains(&quoted),
            "the Sessions section does not quote {quoted}"
        );
    }
}

/// The delegate subsection quotes the engage failure, the two resume
/// warnings, the stale-block refusal and the required-variables lead the way
/// the code prints them, and states the exclusivity tolerance and the
/// chat-agent hook variable in the words the other pages use. Its prose
/// claims about what the chat agent keeps (tools, model, variables, the
/// session it is born into) are pinned in their own words.
#[test]
fn delegate_subsection_quotes_the_engage_and_resume_texts() {
    let request_context = src(&["config", "request_context.rs"]);
    let warnings: Vec<String> =
        string_literals(&fn_body(&request_context, "fn chat_agent_mismatch_warning"))
            .into_iter()
            .filter(|l| l.starts_with("Warning: session '{session_name}' was born with "))
            .collect();
    assert_eq!(
        warnings.len(),
        2,
        "chat_agent_mismatch_warning has an inline form and a chat-agent form: {warnings:?}"
    );
    let failure = string_literals(&fn_body(&request_context, "fn chat_agent_engage_failure"));
    assert!(
        failure.len() == 1
            && failure[0].contains("'{delegate_name}'")
            && failure[0].contains("'{graph_agent}'"),
        "chat_agent_engage_failure is one sentence naming both agents: {failure:?}"
    );
    let dispatch = src(&["graph", "dispatch.rs"]);
    let delegated = string_literals(&fn_body(&dispatch, "fn delegated_chat_input"));
    let hint = |head: &str| {
        delegated
            .iter()
            .find(|l| l.starts_with(head))
            .map(|l| with_placeholders(l))
            .unwrap_or_else(|| panic!("delegated_chat_input spells a hint opening {head:?}"))
    };
    let stale = hint("session.chat.agent changed since the agent was engaged")
        .replacen("{}", &hint(".exit agent"), 1)
        .replacen("{}", &hint(".agent {agent_name} {session}"), 1);
    let agent = src(&["config", "agent.rs"]);
    let required = string_literals(&fn_body(&agent, "pub fn init_agent_variables"))
        .into_iter()
        .find(|l| l.starts_with("The following agent variables are required:"))
        .expect("init_agent_variables names the variables it could not seat")
        .lines()
        .next()
        .unwrap()
        .to_string();

    let mut texts: Vec<String> = warnings
        .iter()
        .chain(&failure)
        .map(|l| with_placeholders(l))
        .collect();
    texts.extend([
        stale,
        required,
        "`memory: false` and `tools: []` are the defaults and may stay beside `agent:`".to_string(),
        format!("`{GRAPH_CHAT_AGENT}=<chat-agent>`"),
        "`turn.started` and run turns never carry it".to_string(),
        "none of the `chat.tools` denials apply".to_string(),
        "MCP servers, skills, memory setting".to_string(),
        "The `run` branch and the router keep the graph agent's and the session's model"
            .to_string(),
        "`chat.variables` is the only way to pre-set the chat agent's variables".to_string(),
        "reach the graph agent's own variables only".to_string(),
        "The chat agent is built once, when the graph agent is engaged".to_string(),
        "exactly as `.agent <chat-agent>` would build it: its required variables without a default are prompted for on a terminal"
            .to_string(),
        "(`--info` runs the same pass)".to_string(),
        "the session name is quoted when it has spaces; the command sigil follows `command_prefix`"
            .to_string(),
        "The session is born from the chat agent: the recorded system prompt is the chat agent's rendered instructions"
            .to_string(),
        "its compression settings govern the session".to_string(),
        "its model and tools apply per request only and are never written into the session"
            .to_string(),
        "`COYOTE_AGENT_NAME=<chat-agent>`".to_string(),
    ]);
    for text in &texts {
        assert!(
            !text.contains(['{', '}']),
            "{text:?} still has a format hole; extend with_placeholders"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let delegate = flat(&section(SENTINEL_PAGE, &page, DELEGATE_HEADING));
    for text in &texts {
        assert!(
            delegate.contains(text),
            "the delegate subsection does not quote {text:?}"
        );
    }
    // The chat agent keeps its whole tool pool, so the subsection must not
    // carry any refused family over from `### Tools in the chat turn`.
    for prefix in denied_prefixes() {
        assert!(
            !delegate.contains(&prefix),
            "the delegate subsection names the refused family {prefix}, which does not apply to a chat agent"
        );
    }
}

#[test]
fn sessions_page_describes_completion_for_graph_agents() {
    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join("Sessions.md"));
    let listing = flat(&section("Sessions.md", &page, "## Listing and completion"));
    assert!(
        listing.contains("only when its `graph.yaml` carries a `session:` block"),
        "Sessions.md does not say when a graph agent's sessions are offered"
    );
}

/// The lead of the Hooks.md footnote paragraph about the graph turn variables.
const ROUTED_FOOTNOTE_LEAD: &str = "(routed graph turns)";
/// The lead of the Sessions.md paragraph about what a persisted session
/// carries back, which names the chat agent's recorded fields.
const PERSISTED_LEAD: &str = "Sessions you persist and then load again later";

/// The `chat_agent*` fields of `Session`, in declaration order. The struct's
/// fields are private (no `pub `), so `struct_fields` cannot read them; a
/// `#[serde(rename)]` on any of them would make the wiki's spelling drift, so
/// the attribute lines above each field are checked too.
fn session_chat_agent_fields() -> Vec<String> {
    let source = src(&["config", "session.rs"]);
    let head = "pub struct Session {";
    let start = source
        .find(head)
        .expect("src/config/session.rs declares Session");
    let body = &source[start + head.len()..];
    let end = body.find("\n}").expect("Session ends with a `}` line");
    let lines: Vec<&str> = body[..end].lines().map(str::trim).collect();
    let mut fields = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(name) = line
            .strip_suffix(',')
            .and_then(|l| l.split_once(':'))
            .map(|(name, _)| name.trim())
            .filter(|name| name.starts_with("chat_agent"))
        else {
            continue;
        };
        let attributes: Vec<&&str> = lines[..i]
            .iter()
            .rev()
            .take_while(|l| l.starts_with("#[") || l.starts_with("///"))
            .collect();
        assert!(
            !attributes.iter().any(|a| a.contains("rename")),
            "Session.{name} is renamed for serde; this lint reads Rust names as yaml keys"
        );
        fields.push(name.to_string());
    }
    fields
}

/// A GitHub-wiki anchor for `heading`: lowercase, spaces to hyphens, the
/// `#` marks and punctuation dropped.
fn anchor_of(heading: &str) -> String {
    heading
        .trim_start_matches('#')
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == ' ' || *c == '-')
        .map(|c| if c == ' ' { '-' } else { c })
        .collect()
}

/// Sessions.md says which fields a session engaged under a delegating block
/// carries back, spelled as the `Session` struct serialises them, and points
/// at the Graph-Agents.md subsection that teaches the block; every in-page
/// link to that subsection resolves to its heading.
#[test]
fn sessions_page_names_the_persisted_chat_agent_fields() {
    let fields = session_chat_agent_fields();
    assert_eq!(
        fields,
        [
            "chat_agent",
            "chat_agent_variables",
            "chat_agent_instructions"
        ],
        "Session persists exactly the chat agent's name, variables and rendered prompt"
    );
    let anchor = anchor_of(DELEGATE_HEADING);
    assert_eq!(anchor, "handing-chat-turns-to-a-config-agent");

    let Some(wiki) = wiki_dir() else { return };
    let sessions = read(wiki.join("Sessions.md"));
    let persisted = flat(&paragraph("Sessions.md", &sessions, PERSISTED_LEAD));
    for field in &fields {
        assert!(
            persisted.contains(&format!("`{field}`")),
            "the Sessions.md persisted-configuration paragraph does not name `{field}`: {persisted}"
        );
    }
    for needle in [
        "`chat.agent` names a config agent",
        "in the session yaml",
        &format!("](Graph-Agents#{anchor})"),
    ] {
        assert!(
            persisted.contains(needle),
            "the Sessions.md persisted-configuration paragraph does not say {needle:?}: {persisted}"
        );
    }
    let graph = read(wiki.join(SENTINEL_PAGE));
    assert!(
        graph.contains(&format!("\n{DELEGATE_HEADING}\n")),
        "Graph-Agents.md has no `{DELEGATE_HEADING}` heading for the anchor to resolve to"
    );
    let in_page = graph.matches(&format!("](#{anchor})")).count();
    assert!(
        in_page >= 2,
        "Graph-Agents.md links the delegate subsection from the Validation bullets and the Sessions prose; found {in_page} link(s)"
    );
}

/// The undeclared-variable error's "no variables" form is quoted where the
/// rule is taught, with the parentheses the code wraps it in.
#[test]
fn delegate_texts_quote_the_declares_no_variables_form() {
    let validator = src(&["graph", "validator.rs"]);
    let pass = string_literals(&fn_body(&validator, "fn validate_session_chat_agent"));
    let none = pass
        .iter()
        .find(|l| l.as_str() == "declares no variables")
        .expect("validate_session_chat_agent spells the no-variables form as one literal");
    let quoted = format!("({none})");

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    for heading in ["# Validation", DELEGATE_HEADING] {
        let text = flat(&section(SENTINEL_PAGE, &page, heading));
        assert!(
            text.contains(&format!("`{quoted}`")),
            "the {heading} section does not quote `{quoted}`"
        );
    }
}

/// `chat.agent` dropped from the block after engage: the next chat turn is
/// inline, answered by the graph agent (session model, its own tool pool,
/// the block's inline keys) while the chat agent stays parked (its memory
/// preference still governs and `COYOTE_GRAPH_CHAT_AGENT` still names it),
/// as `usage_probe_delegated_block_dropping_its_chat_agent_runs_inline_with_the_delegate_parked`
/// in `src/repl/mod.rs` pins. The subsection's dropped-key sentence has to
/// say who answers: the graph agent, not the parked chat agent; and every
/// claim it makes about the parked chat agent has to be one that test
/// asserts (session model on the request, the chat agent parked, its memory
/// setting still applied, `COYOTE_GRAPH_CHAT_AGENT` still naming it).
#[test]
fn usage_probe_delegate_subsection_says_the_graph_agent_answers_once_the_key_is_dropped() {
    let repl = src(&["repl", "mod.rs"]);
    let pin = fn_body(
        &repl,
        "fn usage_probe_delegated_block_dropping_its_chat_agent_runs_inline_with_the_delegate_parked",
    );
    // The code pin asserts each half the sentence is allowed to claim.
    for needle in [
        "format!(\"openai:{SESSION_MODEL}\")",
        ".get(\"COYOTE_GRAPH_CHAT_AGENT\")",
        "ctx.memory_config().enabled",
        "parked.is_none()",
    ] {
        assert!(
            pin.contains(needle),
            "the dropped-key code pin no longer asserts {needle:?}"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let delegate = flat(&section(SENTINEL_PAGE, &page, DELEGATE_HEADING));
    let lead = "Dropping the key";
    let start = delegate.find(lead).unwrap_or_else(|| {
        panic!("the delegate subsection does not teach what dropping `chat.agent` does")
    });
    let rest = &delegate[start..];
    let end = rest.find(". ").map(|i| i + 1).unwrap_or(rest.len());
    let sentence = &rest[..end];
    for wrong in [
        "chat agent answering",
        "chat agent answers",
        "chat agent keeps answering",
    ] {
        assert!(
            !sentence.contains(wrong),
            "the dropped-key sentence promises the parked chat agent answers the turn, \
             but the graph agent answers inline once the key is gone: {sentence:?}"
        );
    }
    assert!(
        sentence.contains("graph agent"),
        "the dropped-key sentence does not name the graph agent as the one answering: {sentence:?}"
    );
    // Both halves of the pinned behaviour: who answers with what, and what
    // the parked chat agent still does.
    for needle in [
        "session model",
        "parked",
        "memory setting",
        &format!("`{GRAPH_CHAT_AGENT}`"),
    ] {
        assert!(
            sentence.contains(needle),
            "the dropped-key sentence does not say {needle:?}: {sentence:?}"
        );
    }
    let claim_start = sentence.find(&format!("`{GRAPH_CHAT_AGENT}`")).unwrap();
    assert!(
        sentence[claim_start..].contains("names it"),
        "the sentence must say the env var still names the parked chat agent: {sentence:?}"
    );
    assert!(
        delegate.contains("re-engaged") || delegate.contains("re-engage"),
        "the subsection does not say the parked chat agent lasts until the agent is re-engaged"
    );
}

/// `(label, text)` for every prose section the `session:` block is
/// documented in and every section the child-session pages added; the
/// table rows they touched are `edited_rows`.
fn edited_sections(wiki: &Path) -> Vec<(&'static str, String)> {
    let graph = read(wiki.join(SENTINEL_PAGE));
    let repl = read(wiki.join("REPL.md"));
    let sessions = read(wiki.join("Sessions.md"));
    let hooks = read(wiki.join("Hooks.md"));
    let agents = read(wiki.join("Agents.md"));
    let compression = read(wiki.join("Session-Compression.md"));
    let run_heading = format!("## `.run` - {}", run_command_description());
    vec![
        (
            "Graph-Agents.md # Sessions",
            section(SENTINEL_PAGE, &graph, "# Sessions"),
        ),
        (
            "Graph-Agents.md # Validation",
            section(SENTINEL_PAGE, &graph, "# Validation"),
        ),
        (
            "Graph-Agents.md # Invocation Entry Points",
            section(SENTINEL_PAGE, &graph, "# Invocation Entry Points"),
        ),
        (
            "Graph-Agents.md # Limitations / Gotchas",
            section(SENTINEL_PAGE, &graph, "# Limitations / Gotchas"),
        ),
        ("REPL.md .run", section("REPL.md", &repl, &run_heading)),
        (
            "REPL.md .session",
            section("REPL.md", &repl, "## `.session` - Session management"),
        ),
        (
            "REPL.md .agent",
            section("REPL.md", &repl, "## `.agent` - Chat with an AI agent"),
        ),
        (
            "REPL.md .undo",
            section("REPL.md", &repl, "## `.undo` - Undo the last exchange"),
        ),
        (
            "Sessions.md listing",
            section("Sessions.md", &sessions, "## Listing and completion"),
        ),
        (
            "Sessions.md persisted configuration",
            paragraph("Sessions.md", &sessions, PERSISTED_LEAD),
        ),
        (
            "Hooks.md routed graph turns footnote",
            paragraph("Hooks.md", &hooks, ROUTED_FOOTNOTE_LEAD),
        ),
        (
            "Sessions.md # Child Sessions",
            section("Sessions.md", &sessions, CHILD_SESSIONS_HEADING),
        ),
        (
            "Graph-Agents.md previous_turns",
            section(SENTINEL_PAGE, &graph, PREVIOUS_TURNS_HEADING),
        ),
        (
            "Graph-Agents.md carry bullet",
            paragraph(SENTINEL_PAGE, &graph, CARRY_BULLET_LEAD),
        ),
        (
            "Graph-Agents.md script environment previous_turns note",
            paragraph(SENTINEL_PAGE, &graph, SCRIPT_TURNS_LEAD),
        ),
        (
            "Agents.md resuming a child",
            section("Agents.md", &agents, RESUME_HEADING),
        ),
        (
            "Hooks.md session.deleted paragraph",
            paragraph("Hooks.md", &hooks, SESSION_DELETED_LEAD),
        ),
        (
            "Sessions.md streamed abort paragraph",
            paragraph("Sessions.md", &sessions, STREAMED_ABORT_LEAD),
        ),
        (
            "Sessions.md .recover after Ctrl+C note",
            paragraph("Sessions.md", &sessions, RECOVER_NOTE_LEAD),
        ),
        (
            "Macros.md headless save bullet",
            paragraph("Macros.md", &read(wiki.join("Macros.md")), MACRO_SAVE_LEAD),
        ),
        (
            "Session-Compression.md # Child sessions",
            section("Session-Compression.md", &compression, CHILD_FOLDS_HEADING),
        ),
    ]
}

/// The label prefix of the Hooks.md turn and session rows in `edited_rows`,
/// which must each point at the `COYOTE_ROLE` footnote.
const HOOKS_ROWS_LABEL: &str = "Hooks.md footnoted row";

/// The marker each Hooks.md turn and session row puts after `COYOTE_ROLE`
/// to point at the footnote below the table.
const ROLE_FOOTNOTE_MARKER: &str = "<sup>1</sup>";

/// The Hooks.md turn rows that gained the graph variables, the
/// Environment-Variables.md graph rows, and the rows the child-session
/// pages touched (the Hooks.md agent and base-env rows carry no
/// `ROLE_FOOTNOTE_MARKER`, so they are labelled apart from the turn and
/// session rows), one string each.
fn edited_rows(wiki: &Path) -> Vec<(String, String)> {
    let hooks = read(wiki.join("Hooks.md"));
    let env = read(wiki.join("Environment-Variables.md"));
    let sessions = read(wiki.join("Sessions.md"));
    let agents = read(wiki.join("Agents.md"));
    let mut rows: Vec<(String, String)> = ["turn.completed", "turn.interrupted", "turn.failed"]
        .iter()
        .chain(SESSION_EVENTS)
        .map(|event| {
            (
                format!("{HOOKS_ROWS_LABEL} `{event}`"),
                table_row("Hooks.md", &hooks, &format!("`{event}`")).join(" "),
            )
        })
        .collect();
    rows.extend(GRAPH_TURN_VARS.iter().map(|var| {
        (
            format!("Environment-Variables.md `{var}` row"),
            table_row("Environment-Variables.md", &env, &format!("`{var}`")).join(" "),
        )
    }));
    rows.push((
        format!("Environment-Variables.md `{SESSION_PATH}` row"),
        table_row(
            "Environment-Variables.md",
            &env,
            &format!("`{SESSION_PATH}`"),
        )
        .join(" "),
    ));
    rows.extend(agent_events().into_iter().map(|event| {
        (
            format!("Hooks.md agent row `{event}`"),
            table_row("Hooks.md", &hooks, &format!("`{event}`")).join(" "),
        )
    }));
    rows.push((
        "Hooks.md base env row `COYOTE_SESSION_ID`".to_string(),
        table_row("Hooks.md", &hooks, "`COYOTE_SESSION_ID`").join(" "),
    ));
    rows.extend(["COYOTE_SESSION_ID", "COYOTE_AGENT_SESSION_ID"].map(|var| {
        (
            format!("Environment-Variables.md `{var}` row"),
            table_row("Environment-Variables.md", &env, &format!("`{var}`")).join(" "),
        )
    }));
    rows.push((
        "Sessions.md `child_sessions` row".to_string(),
        table_row("Sessions.md", &sessions, "`child_sessions`").join(" "),
    ));
    rows.push((
        "Agents.md `agent__spawn` row".to_string(),
        table_row("Agents.md", &agents, "`agent__spawn`").join(" "),
    ));
    rows
}

#[test]
fn edited_sections_read_as_if_the_feature_always_existed() {
    let control = phrase_hits("As of today this was previously new in 1.0; areas of it are new.");
    assert_eq!(control, ["as of", "new in", "previously"]);
    assert!(!run_command_description().is_empty());

    let Some(wiki) = wiki_dir() else { return };
    let hits: Vec<String> = edited_texts(&wiki)
        .iter()
        .flat_map(|(label, text)| {
            phrase_hits(text)
                .into_iter()
                .map(move |hit| format!("{label}: {hit:?}"))
        })
        .collect();
    assert!(hits.is_empty(), "{}", hits.join("\n"));
}

/// The needles are assembled at runtime so a sweep of this file never trips
/// on its own text. Each is checked case-insensitively.
fn planning_label_needles() -> Vec<String> {
    vec![
        ["ta", "sk-"].concat(),
        ["pl", "an-"].concat(),
        ["rul", "ing"].concat(),
        ["acc", "eptance criter"].concat(),
    ]
}

/// `label: needle` for every needle `text` carries.
fn planning_label_hits(label: &str, text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    planning_label_needles()
        .into_iter()
        .filter(|needle| lower.contains(needle.as_str()))
        .map(|needle| format!("{label}: {needle:?}"))
        .collect()
}

#[test]
fn no_edited_doc_or_this_lint_carries_a_planning_label() {
    let control = planning_label_hits("fixture", &["see TA", "SK-7 and the rul", "ing"].concat());
    assert_eq!(control.len(), 2, "{control:?}");
    let mut hits = Vec::new();
    for path in ["graph.example.yaml", "tests/graph_sessions_wiki_docs.rs"] {
        hits.extend(planning_label_hits(path, &read(repo_root().join(path))));
    }
    assert!(hits.is_empty(), "{}", hits.join("\n"));

    let Some(wiki) = wiki_dir() else { return };
    let hits: Vec<String> = edited_texts(&wiki)
        .iter()
        .flat_map(|(label, text)| planning_label_hits(label, text))
        .collect();
    assert!(hits.is_empty(), "{}", hits.join("\n"));
}

/// Every edited section and row is ASCII.
#[test]
fn edited_prose_is_ascii() {
    assert!(!run_command_description().is_empty());

    let Some(wiki) = wiki_dir() else { return };
    let mut hits = Vec::new();
    for (label, text) in edited_texts(&wiki) {
        for (i, line) in text.lines().enumerate() {
            if let Some(c) = line.chars().find(|c| !c.is_ascii()) {
                hits.push(format!("{label} line {}: U+{:04X}", i + 1, c as u32));
            }
        }
    }
    assert!(hits.is_empty(), "{}", hits.join("\n"));
}

/// Each Hooks.md turn and session row puts the marker once, right after
/// `COYOTE_ROLE`, and the footnote it points at sits below the table.
#[test]
fn hooks_footnoted_rows_point_at_the_role_footnote() {
    let Some(wiki) = wiki_dir() else { return };
    let on_role = format!("`COYOTE_ROLE`&nbsp;{ROLE_FOOTNOTE_MARKER}");
    let rows: Vec<(String, String)> = edited_rows(&wiki)
        .into_iter()
        .filter(|(label, _)| label.starts_with(HOOKS_ROWS_LABEL))
        .collect();
    assert!(!rows.is_empty(), "no {HOOKS_ROWS_LABEL} found");
    for (label, text) in rows {
        assert_eq!(
            text.matches(ROLE_FOOTNOTE_MARKER).count(),
            1,
            "{label} carries exactly one {ROLE_FOOTNOTE_MARKER} footnote marker"
        );
        assert!(text.contains(&on_role), "{label} puts {on_role}");
    }
    let footnote = format!("{ROLE_FOOTNOTE_MARKER} Every");
    assert!(
        read(wiki.join("Hooks.md"))
            .lines()
            .any(|line| line.starts_with(&footnote)),
        "Hooks.md has a line starting with {footnote:?}"
    );
}

/// The `# Sessions` section says where a workspace session for an agent
/// keeps its `last_run:`; that directory is whatever
/// `paths::workspace_agent_sessions_dir` builds, which the Sessions page's
/// layout tree draws too.
#[test]
fn sessions_section_names_the_real_workspace_session_directory() {
    let real = workspace_agent_session_dir_literal();
    assert_eq!(real, "`.coyote/agents/<agent>/sessions/`");
    // The agent-less workspace session directory with the agent name below
    // it: a shape that does not exist on disk.
    let config = src(&["config", "mod.rs"]);
    let wrong = format!(
        "`{}/{}/<agent>/`",
        const_str(&config, "WORKSPACE_COYOTE_DIR_NAME"),
        const_str(&config, "SESSIONS_DIR_NAME")
    );

    let Some(wiki) = wiki_dir() else { return };
    let tree = section(
        "Sessions.md",
        &read(wiki.join("Sessions.md")),
        "# Workspace Sessions",
    );
    let agents_line = tree.find("agents/").expect("the layout tree draws agents/");
    let agent_sessions_line = tree[agents_line..]
        .find("sessions/")
        .expect("the layout tree draws sessions/ under the agent");
    assert!(
        tree[agents_line..agents_line + agent_sessions_line].contains("<agent-name>/"),
        "the tree nests sessions/ under agents/<agent-name>/:\n{tree}"
    );

    let page = read(wiki.join(SENTINEL_PAGE));
    let text = flat(&section(SENTINEL_PAGE, &page, "# Sessions"));
    assert!(
        text.contains(&real),
        "the Sessions section does not name the agent's workspace session directory {real}"
    );
    assert!(
        !text.contains(&wrong),
        "the Sessions section names a directory that does not exist: {wrong}"
    );
}

/// The `# Child Sessions` section draws the tree with the names the
/// production code writes and states the rules a reader cannot infer from
/// the tree: when the child file is flushed, what a headless parent leaves
/// behind, what `.fork` copies, what the session commands do to children
/// (with the exit wait read from `EXIT_CANCEL_WAIT`), how a graph child
/// runs, when a child's transcript is compressed and written back (with the
/// Hooks.md `session.compressed` row saying REPL only), and the sidecar's
/// prompt head length from `PROMPT_HEAD_CHARS`.
#[test]
fn sessions_child_section_names_the_layout_and_the_lifecycle_rules() {
    let child_sessions = src(&["config", "child_sessions.rs"]);
    let meta_suffix = const_str(&child_sessions, "META_SUFFIX");
    let prefix = const_str(&child_sessions, "SESSION_ID_PREFIX");
    let prompt_head = number_after(
        &child_sessions,
        "pub(crate) const PROMPT_HEAD_CHARS: usize = ",
        ';',
    );
    let production = child_sessions
        .split("#[cfg(test)]")
        .next()
        .expect("split yields the text before the first test gate");
    for literal in ["\"root.yaml\"", "\"children\"", "\"_proc\""] {
        assert!(
            production.contains(&format!(".join({literal})")),
            "child_sessions.rs joins {literal}; the layout names on Sessions.md are read from it"
        );
    }
    let run_history = number_after(
        &child_sessions,
        "pub(crate) const CHILD_RUN_HISTORY: usize = ",
        ';',
    );
    let repl = src(&["repl", "mod.rs"]);
    let exit_wait = number_after(
        &repl,
        "const EXIT_CANCEL_WAIT: Duration = Duration::from_secs(",
        ')',
    );
    // Every bounded drain in the REPL is a session command the subsection
    // lists; the turn driver's one is the sessionless Ctrl-C helper.
    let repl_production = before_test_module(&repl);
    let drains = repl_production
        .matches("cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;")
        .count();
    let driver = src(&["turn", "driver.rs"]);
    let driver_production = before_test_module(&driver);
    assert_eq!(
        driver_production
            .matches("cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;")
            .count(),
        1,
        "the turn driver drains only in the sessionless Ctrl-C helper"
    );
    let sessionless = fn_body(driver_production, "async fn cancel_sessionless_turn_tasks(")
        .matches("cancel_background_tasks_and_wait(EXIT_CANCEL_WAIT).await;")
        .count();
    assert_eq!(sessionless, 1, "the sessionless Ctrl-C helper drains once");
    let command_drains = match drains {
        5 => "Five",
        n => panic!(
            "the REPL drains at {n} session-command sites; update the Session commands list and this pin"
        ),
    };
    let main = src(&["main.rs"]);
    let macro_arm = fn_body(&main, "if let Some(name) = &cli.macro_name {");
    assert!(
        macro_arm.contains("ctx.cancel_background_tasks();")
            && !macro_arm.contains("cancel_background_tasks_and_wait")
            && !macro_arm.contains("exit_session"),
        "the --macro arm signals a cancel without waiting and never exits its session: {macro_arm}"
    );
    // An isolated macro, the default, runs its steps on a new context that
    // carries no session; only a non-isolated one runs on the caller's.
    let macros = src(&["config", "macros.rs"]);
    assert!(
        macros.contains("#[serde(default = \"default_true\")]\n    pub isolated: bool,"),
        "a macro is no longer isolated by default"
    );
    let execute = fn_body(&macros, "pub async fn macro_execute(");
    let (live, isolated) = execute
        .split_once("let role = ctx.extract_role(")
        .expect("macro_execute builds the isolated context after the live path");
    assert!(
        live.contains("if !macro_value.isolated {") && live.contains("MacroModeGuard::new(ctx)"),
        "a non-isolated macro no longer runs on the caller's context"
    );
    assert!(
        isolated.contains("RequestContext::new(") && !isolated.contains(".session ="),
        "an isolated macro's context no longer starts without a session"
    );

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join("Sessions.md"));
    let text = flat(&section("Sessions.md", &page, CHILD_SESSIONS_HEADING));
    for needle in [
        "`root.yaml`",
        "`children/<sid>.yaml`",
        &format!("`children/<sid>{meta_suffix}`"),
        "`sessions/_proc/<pid>-<start>/`",
        &format!("`{prefix}<agent>_<12 hex>`"),
        &format!("first {prompt_head} characters"),
        "`runs` (one entry per spawn or resume",
        &format!("only the most recent {run_history} are kept"),
        "not after every tool round",
        "keeps `running` in its sidecar and reads `crashed` afterwards",
        "`--macro` signals them to cancel as it ends, without waiting for them to record it",
        "A `--macro` run does not exit any session when it ends, so the save at exit does not happen for it",
        "with [`isolated: false`](Macros#isolation) the steps run on the session given with `--session`",
        "an isolated macro (the default) runs them on a fresh context that has no session until a step attaches one with `.session <name>`",
        "a macro whose turns must be kept saves them itself with a `.save session` step",
        "copies as `running` and later reads `crashed` on the fork",
        "always runs its graph",
        "the run is recorded into the same child session file",
    ] {
        assert!(
            text.contains(needle),
            "the Child Sessions section does not say {needle:?}"
        );
    }
    let commands = flat(&section("Sessions.md", &page, SESSION_COMMANDS_HEADING));
    let drain_lead = format!(
        "{command_drains} commands cancel running children the way Ctrl-C does and wait up to {exit_wait} s for them to record `cancelled`"
    );
    for needle in [
        drain_lead.as_str(),
        "**`.exit session`** and **`.exit agent`**, when a session is attached",
        "**Leaving the REPL**, always.",
        "**`.empty`** (`.empty session`), when a session is attached.",
        "**`.session`**, when no session is attached",
        "**`.empty`** clears the transcript and removes the child directory",
        "**`.delete session`** refuses the attached session",
        "`session.deleted`",
    ] {
        assert!(
            commands.contains(needle),
            "the Session commands subsection does not say {needle:?}"
        );
    }
    let macro_save = flat(&paragraph(
        "Macros.md",
        &read(wiki.join("Macros.md")),
        MACRO_SAVE_LEAD,
    ));
    for needle in [
        "A headless run does not exit the session its steps ran in, so the save at exit never happens",
        "With `isolated: false` the steps run on the session given with `--session`",
        "an isolated macro's context has no session until a step attaches one with `.session <name>`",
        "end the macro with a `.save session` step to keep its exchanges",
    ] {
        assert!(
            macro_save.contains(needle),
            "the Macros.md headless save bullet does not say {needle:?}: {macro_save}"
        );
    }
    let written = flat(&section(
        "Sessions.md",
        &page,
        "## When the file is written",
    ));
    for needle in [
        "`compression_threshold`",
        "turn boundary",
        "writes the compressed copy back at once",
        "reaches disk with the next committed turn",
        "`session.compressed`",
    ] {
        assert!(
            written.contains(needle),
            "the When the file is written section does not say {needle:?}"
        );
    }
    let resuming = flat(&section("Sessions.md", &page, "## Resuming"));
    for needle in [
        "compressed once",
        "written back to the child session file at once",
        "A write-back that fails after a successful compression does not refuse the resume",
    ] {
        assert!(
            resuming.contains(needle),
            "the Resuming section does not say {needle:?}"
        );
    }
    let hooks = read(wiki.join("Hooks.md"));
    let compressed = table_row("Hooks.md", &hooks, "`session.compressed`").join(" ");
    assert!(
        compressed.contains("REPL only"),
        "the Hooks.md `session.compressed` row does not say REPL only: {compressed}"
    );
}

/// The knob's name is read from the config template so the row, the
/// `AppConfig` field and the `AgentConfig` field are all held to one
/// spelling; the field carries no serde rename, so its Rust name is the
/// yaml key.
#[test]
fn sessions_configuration_table_names_the_child_sessions_knob() {
    let template = read(repo_root().join("assets").join("config-template.yaml"));
    let field = template
        .split("# ---- Child Sessions ----\n")
        .nth(1)
        .and_then(|rest| rest.lines().find(|line| !line.starts_with('#')))
        .and_then(|line| line.split(':').next())
        .expect("config-template.yaml has a Child Sessions banner over its key")
        .to_string();
    for (parts, name) in [
        (["config", "app_config.rs"], "AppConfig"),
        (["config", "agent.rs"], "AgentConfig"),
    ] {
        let fields = declared_fields(&src(&parts), name);
        let (attributes, _) = fields
            .iter()
            .find(|(_, declared)| *declared == field)
            .unwrap_or_else(|| {
                panic!(
                    "{name} in src/{}/{} declares `{field}`: {:?}",
                    parts[0],
                    parts[1],
                    fields
                        .iter()
                        .map(|(_, declared)| declared)
                        .collect::<Vec<_>>()
                )
            });
        assert!(
            !attributes.iter().any(|a| a.contains("rename")),
            "{name}.{field} is renamed for serde; this lint reads the Rust name as the yaml key"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let sessions = read(wiki.join("Sessions.md"));
    let config = section("Sessions.md", &sessions, "# Configuration");
    let row = table_row(
        "Sessions.md # Configuration",
        &config,
        &format!("`{field}`"),
    );
    assert_eq!(
        row.len(),
        2,
        "the global settings table has two columns: {row:?}"
    );
    for needle in [
        "`null`",
        "`false`",
        "`dry_run: true`",
        "`.set`",
        "config.yaml",
    ] {
        assert!(
            row[1].contains(needle),
            "the `{field}` row does not say {needle:?}: {}",
            row[1]
        );
    }
}

/// The child's session variable is read from `agent_extras` in `src/hooks.rs`
/// and must appear on every `agent.*` row of Hooks.md and in the
/// Environment-Variables.md table; the base `COYOTE_SESSION_ID` row says
/// what it holds inside a child.
#[test]
fn hook_pages_carry_the_child_session_variable() {
    let hooks_rs = src(&["hooks.rs"]);
    let extras = fn_body(&hooks_rs, "fn agent_extras(");
    let var = string_literals(&extras)
        .into_iter()
        .find(|literal| literal.ends_with("_SESSION_ID"))
        .expect("agent_extras pushes a session id variable");
    assert_eq!(var, "COYOTE_AGENT_SESSION_ID");

    let events = agent_events();
    let Some(wiki) = wiki_dir() else { return };
    let hooks = read(wiki.join("Hooks.md"));
    for event in events {
        let row = table_row("Hooks.md", &hooks, &format!("`{event}`")).join(" ");
        assert!(
            row.contains(&format!("`{var}`")),
            "the Hooks.md `{event}` row does not list `{var}`: {row}"
        );
    }
    let base = table_row("Hooks.md", &hooks, "`COYOTE_SESSION_ID`").join(" ");
    assert!(
        base.contains("the child's session id"),
        "the Hooks.md `COYOTE_SESSION_ID` row does not say what a child sees: {base}"
    );
    let env = read(wiki.join("Environment-Variables.md"));
    let row = table_row("Environment-Variables.md", &env, &format!("`{var}`"));
    assert!(
        row[1].contains("child session") && row[1].contains("`agent.*`"),
        "the Environment-Variables.md `{var}` row does not tie the variable to child sessions and `agent.*`: {row:?}"
    );
    let session_row = table_row("Environment-Variables.md", &env, "`COYOTE_SESSION_ID`");
    assert!(
        session_row[1].contains("the child's session id"),
        "the Environment-Variables.md `COYOTE_SESSION_ID` row does not say what a child sees: {session_row:?}"
    );
}

/// `session.deleted` is a real event name, and the hook pages define it,
/// list the path variable it carries, say it fires per session file and
/// which removals stay silent, and the Session commands subsection names it.
#[test]
fn hook_pages_document_the_session_deleted_event() {
    let names = string_literals(&fn_body(&src(&["hooks.rs"]), "pub fn as_str("));
    for event in SESSION_EVENTS {
        assert!(
            names.iter().any(|name| name == event),
            "HookEvent::as_str does not name {event}: {names:?}"
        );
    }
    // `.session` with no name, or the temp name, unlinks the previous temp
    // session file without firing the event.
    let temp = const_str(&src(&["config", "mod.rs"]), "TEMP_SESSION_NAME");
    assert_eq!(temp, "temp");
    let rebuild = fn_body(
        &src(&["config", "request_context.rs"]),
        "async fn use_session_recording_rebuild(",
    );
    assert!(
        rebuild.contains("None | Some(TEMP_SESSION_NAME) =>")
            && rebuild.contains("child_sessions::unlink_parent_yaml(&session_file)")
            && !rebuild.contains("SessionDeleted"),
        "use_session_recording_rebuild no longer replaces the temp session file silently"
    );

    let Some(wiki) = wiki_dir() else { return };
    let hooks = read(wiki.join("Hooks.md"));
    let row = table_row("Hooks.md", &hooks, "`session.deleted`").join(" ");
    assert!(
        row.contains(SESSION_DELETED_DEFINITION),
        "the Hooks.md `session.deleted` row does not say {SESSION_DELETED_DEFINITION:?}: {row}"
    );
    assert!(
        row.contains(&format!("`{SESSION_PATH}`")),
        "the Hooks.md `session.deleted` row does not list `{SESSION_PATH}`: {row}"
    );
    let fired = flat(&paragraph("Hooks.md", &hooks, SESSION_DELETED_LEAD));
    let replaced = format!(
        "the previous `{temp}` session file that `.session` or `--session` (with no name, or `{temp}`) replaces"
    );
    for needle in [
        "fires once per session file an operator command removed (or the child-session directory for `.empty`)",
        "Removals Coyote makes on its own fire nothing",
        replaced.as_str(),
    ] {
        assert!(
            fired.contains(needle),
            "the Hooks.md `session.deleted` paragraph does not say {needle:?}: {fired}"
        );
    }
    assert!(
        !fired.contains("every path"),
        "the Hooks.md `session.deleted` paragraph still says it fires for every path: {fired}"
    );
    let env = read(wiki.join("Environment-Variables.md"));
    let env_row = table_row(
        "Environment-Variables.md",
        &env,
        &format!("`{SESSION_PATH}`"),
    );
    assert!(
        env_row
            .get(1)
            .is_some_and(|cell| cell.contains("`session.deleted`")),
        "the Environment-Variables.md `{SESSION_PATH}` row does not name `session.deleted`: {env_row:?}"
    );
    let sessions = read(wiki.join("Sessions.md"));
    let commands = section("Sessions.md", &sessions, SESSION_COMMANDS_HEADING);
    assert!(
        commands.contains("`session.deleted`"),
        "the Sessions.md Session commands subsection does not mention `session.deleted`"
    );
}

/// Graph-Agents.md documents `carry:` as a top-level field and
/// `previous_turns` as a seeded key: the reserved-key errors are the
/// parser's literals, the byte budget is `PREVIOUS_TURNS_BYTES`, and the
/// `carry` bullet says the bundled coder carries nothing, matching its
/// graph, which declares no `carry:` list.
#[test]
fn graph_page_documents_carry_and_previous_turns() {
    let parser = src(&["graph", "parser.rs"]);
    let reserved: Vec<String> =
        string_literals(&fn_body(&parser, "fn validate_structure(graph: &Graph)"))
            .into_iter()
            .filter(|literal| literal.contains("'previous_turns' is reserved"))
            .collect();
    assert_eq!(
        reserved.len(),
        2,
        "validate_structure refuses previous_turns in initial_state and in variables[]: {reserved:?}"
    );
    let transcript = src(&["graph", "transcript.rs"]);
    assert!(
        transcript.contains("pub(crate) const PREVIOUS_TURNS_BYTES: usize = 24 * 1024;"),
        "PREVIOUS_TURNS_BYTES changed; update the `24 KiB` figure on Graph-Agents.md and this pin"
    );
    let coder = read(repo_root().join("assets/agents/coder/graph.yaml"));
    assert!(
        !coder.contains("\ncarry:") && !coder.starts_with("carry:"),
        "the coder graph declares a top-level carry: list; update the carry bullet and this pin"
    );

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let bullet = flat(&paragraph(SENTINEL_PAGE, &page, CARRY_BULLET_LEAD));
    let lead = "The bundled `coder` carries nothing";
    assert!(
        bullet.contains(lead),
        "the carry bullet does not say {lead:?}: {bullet}"
    );
    assert!(
        bullet.contains("`{{previous_turns}}`"),
        "the carry bullet does not say the coder reads `{{{{previous_turns}}}}` instead: {bullet}"
    );
    for key in ["plan_summary", "files_to_modify", "files_to_create"] {
        assert!(
            !bullet.contains(&format!("`{key}`")),
            "the carry bullet still names `{key}` as a coder key: {bullet}"
        );
    }
    let turns = flat(&section(SENTINEL_PAGE, &page, PREVIOUS_TURNS_HEADING));
    for literal in &reserved {
        assert!(
            turns.contains(&format!("`{literal}`")),
            "the previous_turns subsection does not quote `{literal}`"
        );
    }
    for needle in [
        "24 KiB",
        "`[N earlier turn(s) omitted]`",
        "compressed session renders only its kept tail",
    ] {
        assert!(
            turns.contains(needle),
            "the previous_turns subsection does not say {needle:?}"
        );
    }
    let scripts = flat(&section(SENTINEL_PAGE, &page, "### Environment"));
    assert!(
        scripts.contains("`previous_turns`") && scripts.contains("24 KiB"),
        "the script Environment section does not warn that previous_turns pushes state into GRAPH_STATE_FILE"
    );
}

/// The `agent__spawn` row quotes the parameter description's `null`
/// sentence verbatim, and the resume subsection names the other results
/// that carry `session_id`, the refusals in the code's words, the
/// unknown-id hint's length from `recent_child_ids_hint`, and the one
/// policy sentence the bundled prompts repeat.
#[test]
fn agents_page_quotes_the_spawn_session_id_contract() {
    let agents = src(&["function", "agents.rs"]);
    let declarations = fn_body(&agents, "pub fn agent_function_declarations()");
    let description = string_literals(&declarations)
        .into_iter()
        .find(|literal| {
            literal.starts_with("Resume a child session returned by an earlier spawn/collect")
        })
        .expect("agents.rs describes the session_id parameter of agent__spawn");
    let lead = "`null` on a spawn result";
    let at = description
        .find(lead)
        .expect("the session_id description explains a null result");
    let end = description[at..]
        .find('.')
        .expect("the null sentence ends with a period");
    let sentence = &description[at..=at + end];
    assert_eq!(
        sentence,
        "`null` on a spawn result means that child cannot be resumed (child sessions are off)."
    );
    let refusals: Vec<String> = [
        fn_body(&agents, "fn resume_child_session("),
        fn_body(&agents, "fn load_and_gate("),
    ]
    .iter()
    .flat_map(|body| string_literals(body))
    .filter(|literal| literal.starts_with('\''))
    .collect();
    let fragments = [
        "expected sess_<agent>_<12 hex>",
        "collect or cancel it first",
        "may still be running (its process start time is unknown); collect or cancel it first",
        "even after compression - spawn fresh",
        "could not be compressed",
    ];
    for fragment in fragments {
        assert!(
            refusals.iter().any(|literal| literal.contains(fragment)),
            "neither resume_child_session nor load_and_gate refuses with {fragment:?}: {refusals:?}"
        );
    }
    let recent = format!(
        "up to {} recent ids",
        number_after(
            &fn_body(&agents, "fn recent_child_ids_hint("),
            "root.recent_children(",
            ')',
        )
    );
    let page_size = format!(
        "default {}",
        number_after(&agents, "const LIST_SESSIONS_PAGE_SIZE: usize =", ';')
    );
    let page_cap = format!(
        "max {}",
        number_after(&agents, "const LIST_SESSIONS_PAGE_CAP: usize =", ';')
    );
    let policy = resume_policy_sentence();
    assert_eq!(
        policy,
        "A fix or follow-up to a child's work resumes that child's `session_id`; a fresh spawn is for new work."
    );
    let run_history = number_after(
        &src(&["config", "child_sessions.rs"]),
        "pub(crate) const CHILD_RUN_HISTORY: usize = ",
        ';',
    );
    assert!(
        fn_body(&agents, "fn handle_list_sessions(").contains("\"runs\": meta.runs.len(),"),
        "agent__list_sessions no longer reports the sidecar's run count as `runs`"
    );
    let runs_cap = format!(
        "the sidecar keeps only the most recent {run_history}, so `runs` stops at {run_history}"
    );
    let process = src(&["utils", "process.rs"]);
    assert!(
        fn_body(&process, "pub(crate) fn is_alive_or_start_unknown(").contains("self.pid != 0 &&"),
        "is_alive_or_start_unknown no longer refuses pid 0 up front"
    );
    assert!(
        fn_body(&agents, "fn resume_child_session(").contains(".is_alive_or_start_unknown()"),
        "resume_child_session no longer refuses a start-unknown stamp under a live pid"
    );

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join("Agents.md"));
    let row = table_row("Agents.md", &page, "`agent__spawn`").join(" ");
    assert!(
        row.contains("`session_id`"),
        "the `agent__spawn` row does not name `session_id`: {row}"
    );
    assert!(
        row.contains(sentence),
        "the `agent__spawn` row does not quote {sentence:?}: {row}"
    );
    let sessions = table_row("Agents.md", &page, "`agent__list_sessions`").join(" ");
    for needle in [
        "`session_id`",
        "`crashed`",
        "`page_size`",
        "`cursor`",
        page_size.as_str(),
        page_cap.as_str(),
    ] {
        assert!(
            sessions.contains(needle),
            "the `agent__list_sessions` row does not say {needle:?}: {sessions}"
        );
    }
    let resume = flat(&section("Agents.md", &page, RESUME_HEADING));
    let mut needles = vec![
        "`agent__check`",
        "`agent__collect`",
        "`agent__cancel`",
        "`agent__list_running`",
        "`auto_dispatched`",
        "belongs to another agent",
        &recent,
        &policy,
        "To find the id of an earlier child, call `agent__list_sessions`",
        &runs_cap,
        "`pid_start` 0",
        "pid 0 never counts as a live process",
        "a chat child folds its older turns into a summary",
        "at a turn boundary or right after a tool-loop checkpoint",
        "once per run before retrying a failed request (the model rejected it as too long, or the safety valve had tripped)",
        "any child is compressed once at resume",
        "[Session Compression](Session-Compression#child-sessions)",
    ];
    needles.extend(fragments);
    for needle in needles {
        assert!(
            resume.contains(needle),
            "the Resuming a child subsection does not say {needle:?}"
        );
    }
}

/// The Session-Compression.md `# Child sessions` section names the four
/// points a child's session folds at, each read against the code that
/// folds there: the turn-boundary and post-checkpoint calls of
/// `maybe_compress_child_turn` in the child's run loop, the once-per-run
/// retry of `compress_child_for_error_retry`, and the resume gate in
/// `load_and_gate`. The Agents.md link to the section resolves.
#[test]
fn compression_page_names_where_a_child_folds() {
    let agents = src(&["function", "agents.rs"]);
    let run_loop = before_test_module(&agents);
    assert_eq!(
        run_loop
            .matches("maybe_compress_child_turn(&mut child_ctx")
            .count(),
        2,
        "the child run loop folds at a turn boundary and after a checkpoint"
    );
    assert!(
        run_loop.contains("if checkpoint.is_some() && maybe_compress_child_turn("),
        "the second fold no longer follows a checkpoint"
    );
    let retry = fn_body(run_loop, "async fn compress_child_for_error_retry(");
    assert!(
        retry.contains("if already_retried || abort_signal.aborted() {"),
        "the overflow retry is no longer once per run and skipped after a cancel"
    );
    assert!(
        fn_body(run_loop, "async fn load_and_gate(").contains("compress_child_session(child_ctx)"),
        "a resume no longer compresses an over-window transcript"
    );
    assert_eq!(anchor_of(CHILD_FOLDS_HEADING), "child-sessions");

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join("Session-Compression.md"));
    let text = flat(&section(
        "Session-Compression.md",
        &page,
        CHILD_FOLDS_HEADING,
    ));
    for needle in [
        "A child has no pre-request check of its own",
        "**At a turn boundary.**",
        "**After a checkpoint.**",
        "**Before an overflow retry.**",
        "This happens once per child run, not once per input",
        "**At resume.**",
        "is written back to the child session file at once",
        "no `session.compressed` hook fires for them",
        "A graph agent spawned as a child folds only at resume",
    ] {
        assert!(
            text.contains(needle),
            "the Session-Compression.md Child sessions section does not say {needle:?}"
        );
    }
}

/// The `## Sweep at startup` bullets are held to the sweep's own arms: one
/// bullet per reason string `remove_unless_adopted` / the `_proc` sweep log
/// (four arms, in the code's order), the identity grace quoted as "an hour"
/// from `ORPHAN_IDENTITY_GRACE`, the exemption file by its literal name, and
/// the re-read before a removal plus the logging promise, all spelled on the
/// page. The sweep runs only from the REPL arm of `main.rs`, which the
/// section says in as many words.
#[test]
fn usage_probe_sessions_sweep_bullets_match_the_sweep_arms() {
    let child_sessions = src(&["config", "child_sessions.rs"]);
    // The uid arms live in `orphan_reason`, the `_proc` arm in the
    // process-root sweep; the file's test module is left out of the scan.
    let mut arms: Vec<String> = Vec::new();
    for head in ["fn orphan_reason(", "fn sweep_dead_process_roots("] {
        arms.extend(
            string_literals(&fn_body(&child_sessions, head))
                .into_iter()
                .filter(|literal| literal.starts_with("orphan sweep arm ")),
        );
    }
    assert_eq!(
        arms.len(),
        4,
        "the sweep has four removal arms (0..=3): {arms:?}"
    );
    for n in 0..4 {
        assert!(
            arms.iter()
                .any(|arm| arm.starts_with(&format!("orphan sweep arm {n}:"))),
            "arm {n} is missing from {arms:?}"
        );
    }
    assert!(
        child_sessions.contains(
            "const ORPHAN_IDENTITY_GRACE: std::time::Duration = std::time::Duration::from_secs(60 * 60);"
        ),
        "ORPHAN_IDENTITY_GRACE changed; update the `an hour` wording on Sessions.md and this pin"
    );
    assert!(
        child_sessions.contains(".join(\"recovery.yaml\").exists()"),
        "the sweep's exemption file is no longer recovery.yaml"
    );
    let main = src(&["main.rs"]);
    assert_eq!(
        main.matches("child_sessions::sweep_orphans()").count(),
        1,
        "sweep_orphans has one production caller, the REPL arm of main.rs"
    );

    let Some(wiki) = wiki_dir() else { return };
    let sessions = read(wiki.join("Sessions.md"));
    let sweep = section("Sessions.md", &sessions, "## Sweep at startup");
    let bullets: Vec<String> = sweep
        .lines()
        .filter(|line| line.starts_with("- "))
        .map(flat)
        .collect();
    assert_eq!(bullets.len(), 4, "one bullet per sweep arm: {bullets:?}");
    // The page lists the arms in the code's order: 0, 1, 2, 3.
    for (bullet, needle) in bullets.iter().zip([
        "without a usable `root.yaml` goes an hour after its last change",
        "whose recorded parent files are all gone goes",
        "with no parent recorded goes once the process that wrote it is dead, unless `recovery.yaml`",
        "`_proc/<pid>-<start>/` directories go when their process is dead",
    ]) {
        assert!(
            bullet.contains(needle),
            "sweep bullet does not say {needle:?}: {bullet}"
        );
    }
    let text = flat(&sweep);
    for needle in [
        "The REPL sweeps `<cache dir>/sessions/` once at start",
        "the sweep never fails the start",
        "a parent directory that itself does not exist counts as unreachable",
        "`root.yaml` is re-read and a root a live process adopted in the meantime is kept",
        "Every removal is logged",
    ] {
        assert!(
            text.contains(needle),
            "the sweep section does not say {needle:?}"
        );
    }
}

/// The REPL's Ctrl-C wording and the wiki agree on the session split: in a
/// session the press that interrupts a turn leaves its background work
/// running for a second press at the idle prompt, and without one that
/// first press cancels it. The repo half pins the welcome hint, the `.help`
/// footer and the sessionless notices; the wiki half pins the Sessions.md
/// section, the REPL.md bullet and the Agents.md sentence.
#[test]
fn ctrl_c_wording_names_the_session_split() {
    let repl = src(&["repl", "mod.rs"]);
    let welcome = const_str(&repl, "WELCOME_INTERRUPT_HINT");
    assert!(
        welcome
            .lines()
            .nth(1)
            .is_some_and(|line| line.starts_with("In a session, press it again at the idle prompt")),
        "{welcome:?}"
    );
    // The `.help` text is one raw string, which `string_literals` does not
    // parse, so its footer is matched in the source.
    assert!(
        repl.contains(
            "interrupt the turn; in a session, press it again at the idle prompt to cancel background work it left running (without a session, the first press cancels it)."
        ),
        "the .help footer lost its session qualifier"
    );
    let driver = src(&["turn", "driver.rs"]);
    let mut literals = string_literals(&fn_body(&driver, "fn sessionless_cancelling_notice("));
    literals.extend(string_literals(&fn_body(
        &driver,
        "fn sessionless_still_running_notice(",
    )));
    for notice in [
        "Turn interrupted; cancelling {unfinished} background task(s).",
        "Turn interrupted; cancelling the background work.",
        "{} background agent(s) still running after {}s: {}. Press Ctrl-C again at the idle prompt to cancel them.",
    ] {
        assert!(
            literals.iter().any(|literal| literal == notice),
            "the REPL no longer prints {notice:?}"
        );
    }
    // A request aborted as an error prints the same notice as a streamed
    // abort, in a session or not. Only that error branch checkpoints the
    // failed turn; the graph turn prints the notice and returns its error
    // before it, so it checkpoints nothing.
    let driver_production = before_test_module(&driver);
    assert!(
        driver_production.contains(
            "                        if abort_signal.aborted_ctrlc() {\n                            emit_turn_notice(ctx, turn_interrupt_notice(ctx, &abort_signal).await);\n                        }\n                        ctx.on_chat_completion_error(app.as_ref(), &input);\n"
        ),
        "the error branch of the ask loop no longer prints the interrupt notice in every turn"
    );
    assert!(
        !driver_production.contains("aborted_ctrlc() && ctx.session.is_none()"),
        "an interrupt notice is limited to sessionless turns again"
    );
    assert_eq!(
        driver_production
            .matches("ctx.on_chat_completion_error(app.as_ref(), &input);")
            .count(),
        1,
        "the ask loop checkpoints a failed request at one site"
    );
    assert!(
        driver_production.contains(
            "                    Err(err) => {\n                        if abort_signal.aborted_ctrlc() {\n                            emit_turn_notice(ctx, turn_interrupt_notice(ctx, &abort_signal).await);\n                        }\n                        return Err(err);\n                    }\n                };\n                match turn {\n"
        ),
        "the graph turn no longer returns its error before the checkpointing branch"
    );

    let Some(wiki) = wiki_dir() else { return };
    let sessions = read(wiki.join("Sessions.md"));
    let section = flat(&section("Sessions.md", &sessions, INTERRUPT_HEADING));
    for needle in [
        "In a session, Ctrl+C works in two stages",
        "the second press, at the idle prompt, cancels whatever the turn left running",
        "**Without a session, the first press cancels.**",
        "the press that interrupts the turn, during a tool round or while the model is still answering, also cancels every background agent",
        "waits up to 5 s for the agents to finish; jobs are signalled, not waited on",
        "A press while the turn is still loading [RAG](RAG) embeddings cancels the same way",
        "Coyote prints, before the wait, `Turn interrupted; cancelling N background task(s).`, with N the number of tasks still running at the press",
        "`Turn interrupted; cancelling the background work.` when only a sub-agent's own children were alive",
        "Nothing more prints when every agent stops in time; when the wait gives up first, a second line names the agents still running",
        "`1 background agent(s) still running after 5s: a2. Press Ctrl-C again at the idle prompt to cancel them.`",
        "When streaming is off (or the model does not stream), the Ctrl+C ends the request as an error",
        "the turn is checkpointed with the `[Response interrupted due to error]` marker",
        "during the route call a graph agent makes before the turn, the Ctrl+C ends the turn with the error and nothing is checkpointed",
        "Both print the same \"still running\" notice when tasks are running, as does a press while the turn is still loading [RAG](RAG) embeddings",
    ] {
        assert!(
            section.contains(needle),
            "the Sessions.md Ctrl+C section does not say {needle:?}"
        );
    }
    assert!(
        !section.contains("no \"still running\" notice"),
        "the Sessions.md Ctrl+C section still says a non-streamed abort prints no notice"
    );
    assert!(
        !section.contains("`Turn interrupted; cancelled "),
        "the Sessions.md Ctrl+C section still quotes the old after-the-wait notice"
    );
    let recover = flat_unquoted(&paragraph("Sessions.md", &sessions, RECOVER_NOTE_LEAD));
    assert!(
        recover.contains("Interrupting a streamed turn with Ctrl+C does not write the `[Response interrupted due to error]` checkpoint"),
        "the Sessions.md `.recover` after Ctrl+C note does not limit itself to streamed turns: {recover}"
    );
    let repl_page = read(wiki.join("REPL.md"));
    let bullet = flat(&paragraph("REPL.md", &repl_page, "* **Two-stage Ctrl-C:**"));
    for needle in [
        "In a session, pressing it again at the idle prompt cancels any background work",
        "without a session, the first press cancels that work as well",
    ] {
        assert!(
            bullet.contains(needle),
            "the REPL.md Ctrl-C bullet does not say {needle:?}"
        );
    }
    let agents = read(wiki.join("Agents.md"));
    let sentence = flat(&paragraph(
        "Agents.md",
        &agents,
        "Ctrl-C in the REPL is two-stage",
    ));
    for needle in [
        "Ctrl-C in the REPL is two-stage around spawned children in a session:",
        "Without a session, the first press cancels them too",
    ] {
        assert!(
            sentence.contains(needle),
            "the Agents.md Ctrl-C sentence does not say {needle:?}"
        );
    }
}

/// Both collect tools stop on a line the user sends under the TUI, and
/// their rows say so.
#[test]
fn wiki_documents_the_collect_tools_user_message_status() {
    let status = "{\"status\":\"user_message\"}";
    assert!(
        wake_status_source().contains("Wake::UserMessage => \"user_message\""),
        "Wake::status no longer maps Wake::UserMessage to \"user_message\""
    );
    for (file, page, heading, tool) in [
        ("agents.rs", "Agents.md", None, "`agent__collect`"),
        (
            "jobs.rs",
            "Background-Jobs.md",
            Some("## The Six Tools"),
            "`job__collect`",
        ),
    ] {
        let collect = fn_body(&src(&["function", file]), "async fn handle_collect(");
        assert!(
            collect.contains("\"status\": wake.status()"),
            "{file} handle_collect no longer reports the status of the wake that ended it"
        );
        let Some(wiki) = wiki_dir() else { continue };
        let text = read(wiki.join(page));
        let scope = heading.map_or(text.clone(), |heading| section(page, &text, heading));
        let row = table_row(page, &scope, tool);
        assert!(
            row[1].contains(status),
            "the {page} {tool} row does not name {status}: {row:?}"
        );
    }
}

/// `Wake::status`, which spells the status a wait or collect reports when it
/// hands the turn back early.
fn wake_status_source() -> String {
    let wake = fn_body(&src(&["config", "request_context.rs"]), "impl Wake {");
    fn_body(&wake, "fn status(self)")
}

/// The text that spells a wait tool's statuses: `handle_wait` itself, plus the
/// file's `wait_interrupted` body when `handle_wait` builds its interrupted
/// reply through that helper.
fn wait_status_source(file_src: &str, handle_wait: &str) -> String {
    if handle_wait.contains("wait_interrupted(") {
        format!(
            "{handle_wait}\n{}",
            fn_body(file_src, "fn wait_interrupted(")
        )
    } else {
        handle_wait.to_string()
    }
}

#[test]
fn wiki_documents_the_wait_tools() {
    let Some(wiki) = wiki_dir() else { return };
    let jobs_rs = src(&["function", "jobs.rs"]);
    let handle_wait = fn_body(&jobs_rs, "async fn handle_wait(");
    let wait_statuses = wait_status_source(&jobs_rs, &handle_wait);
    let jobs = read(wiki.join("Background-Jobs.md"));
    let tools = section("Background-Jobs.md", &jobs, "## The Six Tools");
    let row = table_row("Background-Jobs.md", &tools, "`job__wait`");
    for needle in [
        "Block until ANY of the given jobs (default: every job you started)",
        "Returns immediately if one is already finished.",
        "Consumes nothing",
        "An agent id lands under `unknown`",
    ] {
        assert!(
            row[1].contains(needle),
            "the Background-Jobs.md job__wait row does not say {needle:?}: {row:?}"
        );
    }

    let lead = "`job__wait` answers with a `status`";
    let statuses = flat(&paragraph("Background-Jobs.md", &tools, lead));
    for needle in [
        "`ready`, `timeout`, `interrupted`, `pending`, `user_message`, `steer` or `none`",
        "an `outcome` of `success` or `failed`",
        "When a steer from another session arrives while the wait runs, `job__wait` and `job__collect` return early with `{\"status\":\"steer\"}` instead: the steer is in that tool round's notifications, and the jobs keep running.",
    ] {
        assert!(
            statuses.contains(needle),
            "the Background-Jobs.md job__wait result sentence does not list {needle}"
        );
    }
    for status in ["ready", "timeout", "interrupted", "pending", "none"] {
        assert!(
            wait_statuses.contains(&format!("\"status\": \"{status}\"")),
            "handle_wait no longer returns status {status:?}"
        );
    }
    assert!(
        handle_wait.contains("\"status\": wake.status()")
            && wake_status_source().contains("Wake::UserMessage => \"user_message\"")
            && wake_status_source().contains("Wake::Steer => \"steer\""),
        "handle_wait no longer returns status \"user_message\" and \"steer\" through Wake::status"
    );
    for outcome in ["success", "failed"] {
        assert!(
            handle_wait.contains(&format!("=> \"{outcome}\"")),
            "handle_wait no longer reports outcome {outcome:?}"
        );
    }
    assert!(
        !handle_wait.contains("\"finished\""),
        "handle_wait reports an outcome the Background-Jobs.md sentence does not list"
    );

    let after = &tools[tools
        .find(lead)
        .expect("the result sentence is in the section")..];
    let open = after
        .find("```json\n")
        .expect("a ```json block follows the job__wait result sentence");
    let json_block = &after[open + "```json\n".len()..];
    let json_block = &json_block[..json_block
        .find("\n```")
        .expect("the job__wait result example is closed")];
    let example: serde_json::Value = serde_json::from_str(json_block)
        .unwrap_or_else(|e| panic!("the job__wait result example is not JSON: {e}"));
    let keys: BTreeSet<&str> = example
        .as_object()
        .expect("the job__wait result example is an object")
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        BTreeSet::from(["status", "ready", "running", "unknown", "message"]),
        "the job__wait result example keys"
    );
    assert_eq!(example["status"], "ready");
    let ready = example["ready"]
        .as_array()
        .expect("the example's `ready` is a list");
    assert!(!ready.is_empty(), "the job__wait ready example lists no id");
    for entry in ready {
        let entry_keys: BTreeSet<&str> = entry
            .as_object()
            .expect("a job__wait ready entry is an object")
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            entry_keys,
            BTreeSet::from([
                "id",
                "name",
                "outcome",
                "next_action",
                "output_bytes_captured"
            ]),
            "the job__wait ready entry keys"
        );
        let id = entry["id"].as_str().expect("a ready id is a string");
        assert_eq!(
            entry["next_action"],
            format!("job__collect --id {id}"),
            "the job__wait ready entry next_action"
        );
    }
    let template = string_literals(&handle_wait)
        .into_iter()
        .find(|literal| literal.starts_with("Finished: {id_list}."))
        .expect("handle_wait spells the ready message");
    let ids: Vec<&str> = ready
        .iter()
        .map(|entry| entry["id"].as_str().expect("a ready id is a string"))
        .collect();
    assert_eq!(
        example["message"],
        template.replace("{id_list}", &ids.join(", ")),
        "the job__wait result example message"
    );

    let start_message = string_literals(&fn_body(&jobs_rs, "async fn handle_start("))
        .into_iter()
        .find(|literal| literal.starts_with("Running in background."))
        .expect("handle_start spells the running message");
    assert!(start_message.contains("job__wait"));
    assert!(
        tools.contains(&format!("\"message\": \"{start_message}\"")),
        "the Background-Jobs.md job__start example message differs from handle_start"
    );

    let table_and_examples = &tools[..tools
        .find("\n### ")
        .expect("the Six Tools section has a worked example")];
    let collect_step = paragraph("Background-Jobs.md", &tools, "4. **Collect:**");
    for (region, text) in [
        (
            "the Six Tools table and result examples",
            table_and_examples,
        ),
        ("the worked example's collect step", collect_step.as_str()),
        ("the job__wait result example", json_block),
    ] {
        for line in text.lines() {
            assert!(
                line.is_ascii(),
                "Background-Jobs.md has a non-ASCII line in {region}: {line}"
            );
        }
    }
    let sidebar = read(wiki.join("_Sidebar.md"));
    assert!(
        sidebar.contains("(Background-Jobs#the-six-tools)"),
        "_Sidebar.md does not link the Six Tools heading"
    );
    for page in markdown_pages(&wiki) {
        assert!(
            !read(&page).contains("the-five-tools"),
            "{} still links the old Five Tools anchor",
            page.display()
        );
    }

    let agents = read(wiki.join("Agents.md"));
    let row = table_row("Agents.md", &agents, "`agent__wait`");
    for needle in [
        "Block until ANY of several agents (default: every agent you started)",
        "Returns immediately if one is already finished.",
        "Consumes nothing",
        "A job id lands under `unknown`",
    ] {
        assert!(
            row[1].contains(needle),
            "the Agents.md agent__wait row does not say {needle:?}: {row:?}"
        );
    }
    for cell in &row {
        assert!(cell.is_ascii(), "the Agents.md agent__wait row: {cell}");
    }
    let prompts = src(&["config", "prompts.rs"]);
    let step_comment = prompts
        .lines()
        .map(str::trim)
        .find(|line| line.starts_with("# 3b."))
        .expect("the spawn instructions carry the agent__wait example step");
    let lines: Vec<&str> = agents.lines().map(str::trim).collect();
    let step = lines
        .windows(2)
        .find(|pair| pair[1] == "agent__wait")
        .expect("the Agents.md spawn example has no agent__wait step");
    assert_eq!(
        step[0], step_comment,
        "the Agents.md agent__wait step comment differs from the spawn instructions"
    );
    for line in step {
        assert!(line.is_ascii(), "the Agents.md agent__wait step: {line}");
    }
    let agents_rs = src(&["function", "agents.rs"]);
    let agent_wait = fn_body(&agents_rs, "async fn handle_wait(");
    let agent_wait_statuses = wait_status_source(&agents_rs, &agent_wait);
    let agent_lead = "`agent__wait` answers with a `status`";
    let agent_statuses = flat(&paragraph("Agents.md", &agents, agent_lead));
    for needle in [
        "`ready`, `timeout`, `interrupted`, `pending`, `user_message`, `steer` or `none`",
        "an `outcome` of `success`, `failed`, or `finished`",
        "(Background-Jobs#the-six-tools)",
        "When a steer from another session arrives while the wait runs, `agent__wait` and `agent__collect` return early with `{\"status\":\"steer\"}` instead: the steer is in that tool round's notifications, and the agents keep running.",
    ] {
        assert!(
            agent_statuses.contains(needle),
            "the Agents.md agent__wait result sentence does not say {needle}"
        );
    }
    for status in ["ready", "timeout", "interrupted", "pending", "none"] {
        assert!(
            agent_wait_statuses.contains(&format!("\"status\": \"{status}\"")),
            "agents.rs handle_wait no longer returns status {status:?}"
        );
    }
    assert!(
        agent_wait.contains("\"status\": wake.status()")
            && wake_status_source().contains("Wake::UserMessage => \"user_message\"")
            && wake_status_source().contains("Wake::Steer => \"steer\""),
        "agents.rs handle_wait no longer returns status \"user_message\" and \"steer\" through Wake::status"
    );
    for outcome in [
        "=> \"success\"",
        "=> \"failed\"",
        ".unwrap_or(\"finished\")",
    ] {
        assert!(
            agent_wait.contains(outcome),
            "agents.rs handle_wait no longer reports outcome {outcome}"
        );
    }

    let sessions = read(wiki.join("Sessions.md"));
    let interrupt = flat(&section("Sessions.md", &sessions, INTERRUPT_HEADING));
    for needle in [
        "If the model was blocked in `agent__collect`, `job__collect`, `agent__wait` or `job__wait`, that call returns",
        "(including the `interrupted` collect or wait result)",
        "its own `agent__collect` / `job__collect` / `agent__wait` / `job__wait` calls keep waiting until their target finishes (or a wait's `timeout_secs` passes)",
    ] {
        assert!(
            interrupt.contains(needle),
            "the Sessions.md Ctrl+C section does not say {needle:?}"
        );
    }
    for lead in [
        "**First press, mid-turn.**",
        "**Type to continue.**",
        "A background child started with `agent__spawn`",
    ] {
        for line in paragraph("Sessions.md", &sessions, lead).lines() {
            assert!(
                line.is_ascii(),
                "the Sessions.md paragraph opening {lead:?} has a non-ASCII line: {line}"
            );
        }
    }

    for page in [
        "Background-Jobs.md",
        "Agents.md",
        "Sessions.md",
        "_Sidebar.md",
    ] {
        for line in read(wiki.join(page)).lines() {
            if line.contains("agent__wait") || line.contains("job__wait") {
                assert!(
                    line.is_ascii(),
                    "{page} names a wait tool on a non-ASCII line: {line}"
                );
            }
        }
    }
}

/// `paragraph` hands back the lead line and its continuation lines only: a
/// blank line ends it, and so does a list item set directly under it (both
/// `-` and `*` bullets, at any indent), so a lead that is itself a bullet
/// never swallows the bullets that follow it in the same list. Runs without
/// a wiki checkout.
#[test]
fn paragraph_stops_at_a_blank_line_or_the_next_bullet() {
    let page = "intro\n\
                - **`carry`:** Optional. A list of state keys\n\
                \x20 remembered into the record.\n\
                - **`max_concurrency`:** Caps the branches.\n\
                \x20 Default 8.\n\
                \n\
                Under a session, the key is seeded\n\
                before any node runs.\n\
                  * nested bullet after the note\n\
                tail\n";
    assert_eq!(
        paragraph("page", page, "- **`carry`:**"),
        "- **`carry`:** Optional. A list of state keys\n  remembered into the record."
    );
    assert_eq!(
        paragraph("page", page, "- **`max_concurrency`:**"),
        "- **`max_concurrency`:** Caps the branches.\n  Default 8."
    );
    assert_eq!(
        paragraph("page", page, "Under a session,"),
        "Under a session, the key is seeded\nbefore any node runs."
    );
}

/// The `inputs:` subsection quotes the agent-node `inputs:` errors the
/// runtime and the validator share, with both location prefixes, and no
/// longer teaches that `inputs:` needs a graph agent.
#[test]
fn inputs_section_quotes_the_shared_inputs_errors() {
    let graph = src(&["graph", "mod.rs"]);
    let validator = src(&["graph", "validator.rs"]);
    let agents = src(&["function", "agents.rs"]);
    let rule = const_str(&graph, "CONFIG_INPUTS_RULE");
    let bodies = string_literals(&fn_body(&graph, "pub(crate) fn agent_inputs_errors<'a>("));
    let unparsable = string_literals(&fn_body(&validator, "fn unparsable_config_error("));
    let quoted = |literals: &[String], literal: &str| -> String {
        assert!(
            literals.iter().any(|l| l == literal),
            "no inputs message in the code is {literal:?}"
        );
        literal
            .replace("{agent}", "<name>")
            .replace("{CONFIG_INPUTS_RULE}", &rule)
            .replace("{}", "<keys>")
            .replace("{err:#}", "<error>")
    };
    let reserved = "`inputs.{key}` is reserved (the dispatcher seeds it{seeded_from})";
    quoted(&bodies, reserved);
    let seeded_from = quoted(&bodies, " from `prompt:`");
    let mut fragments: Vec<String> = const_str_array(&graph, "RESERVED_STATE_KEYS")
        .into_iter()
        .map(|key| {
            let seeded = if key == "initial_prompt" {
                seeded_from.as_str()
            } else {
                ""
            };
            reserved
                .replace("{key}", &key)
                .replace("{seeded_from}", seeded)
        })
        .collect();
    fragments.extend([
        quoted(
            &bodies,
            "`inputs:` is empty and agent '{agent}' has no graph.yaml; {CONFIG_INPUTS_RULE}",
        ),
        quoted(
            &bodies,
            "`inputs` names variable(s) agent '{agent}' does not declare: {}; {CONFIG_INPUTS_RULE}",
        ),
        quoted(
            &unparsable,
            "config.yaml of agent '{agent}' does not parse, so its declared variables are unknown: {err:#}",
        ),
    ]);
    for (label, source, prefix) in [
        (
            "validator.rs",
            &validator,
            "\"agent node '{node_id}': {body}\"",
        ),
        ("agents.rs", &agents, "\"agent '{agent_name}': {body}\""),
    ] {
        assert!(
            source.contains(prefix),
            "{label} no longer prefixes the inputs errors with {prefix}"
        );
    }

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let inputs = flat(&section(SENTINEL_PAGE, &page, INPUTS_HEADING));
    for fragment in &fragments {
        assert!(
            inputs.contains(fragment.as_str()),
            "the inputs section does not quote {fragment:?}"
        );
    }
    for prefix in ["agent node '<id>': ", "agent '<name>': "] {
        assert!(
            inputs.contains(prefix),
            "the inputs section does not name the {prefix:?} prefix"
        );
    }
    let flat_page = flat(&page);
    for stale in [
        "requires agent '<name>' to be a graph agent",
        "only when the child is a GRAPH agent",
        "Only valid when `agent` names a graph agent",
        "the only thing an agent node hands to a config-only child",
        "Passing state into a child graph agent",
    ] {
        assert!(
            !flat_page.contains(stale),
            "{SENTINEL_PAGE} still says {stale:?}"
        );
    }
}

/// The `///` doc comment directly above `head` in `source`, flattened.
fn doc_comment(source: &str, head: &str) -> String {
    let start = source
        .find(head)
        .unwrap_or_else(|| panic!("the source defines {head}"));
    let mut lines: Vec<&str> = source[..start]
        .lines()
        .rev()
        .map(str::trim)
        .take_while(|line| line.starts_with("///"))
        .map(|line| line.trim_start_matches("///"))
        .collect();
    lines.reverse();
    flat(&lines.join(" "))
}

/// The `inputs:` subsection states how a child's variables are seated: it
/// inherits the parent's, declared inputs override them, and a resume
/// re-resolves them in the order `resolve_resumed_variables` documents and
/// re-renders the instructions from them.
#[test]
fn inputs_section_states_inheritance_and_the_resume_order() {
    let agents = src(&["function", "agents.rs"]);
    let doc = doc_comment(&agents, "\nfn resolve_resumed_variables(");
    let order = doc
        .split_once("the order is: ")
        .and_then(|(_, rest)| rest.split_once(", the last resort"))
        .map(|(order, _)| format!("the order is: {order}"))
        .unwrap_or_else(|| panic!("the resolve_resumed_variables doc names the order: {doc}"));

    let Some(wiki) = wiki_dir() else { return };
    let page = read(wiki.join(SENTINEL_PAGE));
    let inputs = flat(&section(SENTINEL_PAGE, &page, INPUTS_HEADING));
    for needle in [
        "A child inherits the variables its parent runs with",
        "overriding the inherited value",
        order.as_str(),
        "is read as all explicit",
        "its instructions are re-rendered from the re-resolved values",
    ] {
        assert!(
            inputs.contains(needle),
            "the inputs section does not say {needle:?}"
        );
    }
    assert!(
        !inputs.contains("nothing about `inputs` persists past the child's executor start"),
        "the inputs section still says no part of `inputs` outlives the child's start"
    );
}

/// The `inputs:` comment on the agent node in graph.example.yaml teaches
/// the variable side too: inheritance, seating and the resume override.
#[test]
fn graph_example_inputs_comment_covers_variables_and_resume() {
    let example = read(repo_root().join("graph.example.yaml"));
    let start = example
        .find("    # inputs:")
        .expect("graph.example.yaml has a commented `inputs:` on its agent node");
    let text: Vec<&str> = example[start..]
        .lines()
        .map(str::trim_start)
        .take_while(|line| line.starts_with('#'))
        .filter_map(|line| line[1..].split_once('#').map(|(_, text)| text))
        .collect();
    let comment = flat(&text.join(" "));
    for needle in [
        "A child inherits the variables its parent runs with",
        "is also seated as that variable",
        "the inputs win over the values the session stored",
    ] {
        assert!(
            comment.contains(needle),
            "the graph.example.yaml `inputs:` comment does not say {needle:?}:\n{comment}"
        );
    }
}
