//! The worker's profiles compiled from `mesh.worker.profiles`: the steps each runs, the
//! params a task may pass and the descriptors a card lists. Nothing else reads that config.

use super::area::WorkArea;
use super::fields::{FieldsRefusal, ParamDescriptor, ParamType, ParamViolation, ProfileDescriptor};
use super::task::TerminalOutcome;
use crate::config::CommandPrefix;
use crate::config::mesh_config::{
    self, ParamConfig, ProfileConfig, WORKER_PARAM_NAME_MAX_CHARS, WORKER_PARAM_VALUE_MAX_CHARS,
    WORKER_PROFILE_NAME_MAX_CHARS, WORKER_RESERVED_PARAM_NAMES, WorkerConfig, WorkerConfigError,
};
use crate::mesh::text::display_text;
use crate::repl::{is_shell_line, parse_command, unfence};
use crate::worker_run::protocol::{self, InteractionPolicy, PROTOCOL_VERSION, RunPlan};

use fancy_regex::{Regex, RegexBuilder};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fmt;

/// The commands a profile step may run; the wiki's Mesh-Workers page lists the same.
pub(crate) const PROFILE_VERBS: [&str; 4] = ["agent", "model", "role", "skill"];

/// Longest value a str param used as a command argument may take.
const COMMAND_TOKEN_MAX_CHARS: usize = 256;
const PATTERN_MAX_CHARS: usize = 256;
const PATTERN_BACKTRACK_LIMIT: usize = 10_000;
/// A line that any prefix setting would dispatch is read as a command, never as a prompt.
const PREFIX: CommandPrefix = CommandPrefix::Both;
const PROMPT: &str = WORKER_RESERVED_PARAM_NAMES[0];
const WORK_DIR: &str = WORKER_RESERVED_PARAM_NAMES[1];

/// One macro line, parsed before anything is substituted into it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// Sent as text; a value substituted into it is never read as a command.
    Prompt(Template),
    Command {
        verb: &'static str,
        args: Vec<Slot>,
    },
}

/// A prompt line as runs of literal text and placeholders.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Template(pub Vec<Slot>);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Slot {
    Literal(String),
    /// A `{{name}}` placeholder: a declared param or a builtin.
    Param(String),
}

/// One declared param as the validator enforces it; `descriptor` is what a card shows.
#[derive(Debug, Clone)]
pub(crate) struct ParamSchema {
    pub descriptor: ParamDescriptor,
    /// The allowed values when a card cannot show one of them exactly: the descriptor
    /// leaves them out and sets `pattern`, and `check` still holds a value to them.
    unshown_values: Option<Vec<String>>,
    pattern: Option<Regex>,
    /// A command step takes the value as an argument, so it must be one plain token.
    token: bool,
    path: bool,
}

impl ParamSchema {
    fn new(name: &str, config: &ParamConfig, pattern: Option<Regex>, in_command: bool) -> Self {
        let token = in_command && config.kind == mesh_config::ParamType::Str;
        let shown = config
            .values
            .iter()
            .flatten()
            .all(|value| shows_as_written(value, WORKER_PARAM_VALUE_MAX_CHARS));
        let (values, unshown_values) = if shown {
            (config.values.clone(), None)
        } else {
            (None, config.values.clone())
        };
        Self {
            descriptor: ParamDescriptor {
                name: name.to_string(),
                kind: wire_type(config.kind),
                required: config.required,
                max_chars: config.max_chars,
                values,
                pattern: pattern.is_some() || token || config.path || unshown_values.is_some(),
            },
            unshown_values,
            pattern,
            token,
            path: config.path,
        }
    }

    fn check(&self, value: &Value) -> Result<(), ParamFault> {
        self.descriptor
            .check(value)
            .map_err(ParamFault::Violation)?;
        let Value::String(text) = value else {
            return Ok(());
        };
        if let Some(values) = &self.unshown_values
            && !values.contains(text)
        {
            return Err(ParamFault::Violation(ParamViolation::NotAllowed));
        }
        if self.token && !is_command_token(text) {
            return Err(ParamFault::NotAToken);
        }
        if self.path && !is_relative_path(text) {
            return Err(ParamFault::NotARelativePath);
        }
        let Some(pattern) = &self.pattern else {
            return Ok(());
        };
        match pattern.is_match(text) {
            Ok(true) => Ok(()),
            Ok(false) => Err(ParamFault::NoMatch),
            Err(_) => Err(ParamFault::PatternGaveUp),
        }
    }
}

fn wire_type(kind: mesh_config::ParamType) -> ParamType {
    match kind {
        mesh_config::ParamType::Str => ParamType::Str,
        mesh_config::ParamType::Uint => ParamType::Uint,
        mesh_config::ParamType::Bool => ParamType::Bool,
    }
}

/// `^[A-Za-z0-9_][A-Za-z0-9_.:/@+=-]*$` up to `COMMAND_TOKEN_MAX_CHARS`: never a second
/// argument, never a leading `.` or `/` that would read as a command, and never a `/`
/// segment that is empty, `.` or `..`, which a name joined into a path would escape through.
fn is_command_token(text: &str) -> bool {
    let mut chars = text.chars();
    text.chars().count() <= COMMAND_TOKEN_MAX_CHARS
        && chars
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || "_.:/@+=-".contains(c))
        && text
            .split('/')
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

/// A relative path that stays below where it starts. Only the spelling is checked here;
/// where it may point is judged when the task runs.
fn is_relative_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    !text.is_empty()
        && !text.starts_with(['/', '\\'])
        && !drive
        && !text.chars().any(char::is_control)
        && text
            .split(['/', '\\'])
            .all(|segment| !matches!(segment, "" | "." | ".."))
}

/// Whether a card can show `name` exactly as the owner wrote it.
fn shows_as_written(name: &str, max_chars: usize) -> bool {
    display_text(name, max_chars).as_deref() == Some(name)
}

/// The params a task passed, every one declared and accepted.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ValidatedParams(Map<String, Value>);

impl ValidatedParams {
    pub(crate) fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }
}

/// Why a task's `fields.work.params` were refused; each is sent as `invalid_params`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InvalidParams {
    Undeclared { param: String },
    Missing { param: String },
    Rejected { param: String, fault: ParamFault },
}

impl From<InvalidParams> for TerminalOutcome {
    fn from(_: InvalidParams) -> Self {
        FieldsRefusal::InvalidParams.into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ParamFault {
    Violation(ParamViolation),
    NotAToken,
    NotARelativePath,
    NoMatch,
    /// The pattern hit its backtrack limit before it could decide.
    PatternGaveUp,
    /// `WorkArea::confine` refused a path param.
    OutsideWorkArea,
}

/// What a run fills in beside the task's params.
pub(crate) struct Builtins<'a> {
    pub prompt: &'a str,
    /// The session dir as the run sees it.
    pub work_dir: &'a str,
    pub area: &'a WorkArea,
    /// Only `RunPlan::session` carries it: the executor owns the session, so no step names it.
    pub session: String,
    pub expires_at_secs: Option<u64>,
}

/// A validated value is a str, a uint or a bool, and JSON spells the last two as plain text.
fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    }
}

/// A profile compiled for running and describing.
#[derive(Debug, Clone)]
pub(crate) struct CompiledProfile {
    name: String,
    default: bool,
    steps: Vec<Step>,
    params: Vec<ParamSchema>,
    run_timeout_secs: Option<u64>,
    /// Globs over the session dir, as `WorkArea::collect_outputs` takes them.
    outputs: Vec<String>,
    /// Whether restart reconcile runs a task again when its run died without an outcome.
    restartable: bool,
}

impl CompiledProfile {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    #[cfg(test)]
    pub(crate) fn steps(&self) -> &[Step] {
        &self.steps
    }

    #[cfg(test)]
    pub(crate) fn params(&self) -> &[ParamSchema] {
        &self.params
    }

    /// The profile's own run timeout, which wins over a grant's and the worker's.
    pub(crate) fn run_timeout_secs(&self) -> Option<u64> {
        self.run_timeout_secs
    }

    pub(crate) fn outputs(&self) -> &[String] {
        &self.outputs
    }

    /// Whether a task whose run died with a worker restart runs again rather than
    /// failing interrupted; its input is kept until it ends for that.
    pub(crate) fn restartable(&self) -> bool {
        self.restartable
    }

    /// Refuses an undeclared key, a missing required param and a value the param's schema
    /// rejects. A nil value reads as absent.
    pub(crate) fn validate(
        &self,
        raw: &Map<String, Value>,
    ) -> Result<ValidatedParams, InvalidParams> {
        if let Some(key) = raw.keys().find(|key| {
            !self
                .params
                .iter()
                .any(|schema| &schema.descriptor.name == *key)
        }) {
            return Err(InvalidParams::Undeclared { param: key.clone() });
        }
        let mut accepted = Map::new();
        for schema in &self.params {
            let name = &schema.descriptor.name;
            match raw.get(name).filter(|value| !value.is_null()) {
                None if schema.descriptor.required => {
                    return Err(InvalidParams::Missing {
                        param: name.clone(),
                    });
                }
                None => {}
                Some(value) => {
                    schema
                        .check(value)
                        .map_err(|fault| InvalidParams::Rejected {
                            param: name.clone(),
                            fault,
                        })?;
                    accepted.insert(name.clone(), value.clone());
                }
            }
        }
        Ok(ValidatedParams(accepted))
    }

    /// Always carries `params`: the shapes a descriptor cannot express (too many params, a
    /// name `display_text` would change, a str-only key on another type) never load.
    pub(crate) fn descriptor(&self) -> ProfileDescriptor {
        ProfileDescriptor {
            name: self.name.clone(),
            default: self.default,
            params: Some(
                self.params
                    .iter()
                    .map(|schema| schema.descriptor.clone())
                    .collect(),
            ),
        }
    }

    /// Each path param the task passed, by name, as `area` confines it. Intake checks this
    /// once the session is known and `render` again, since the session dir can change in
    /// between.
    pub(crate) fn confined_paths(
        &self,
        params: &ValidatedParams,
        area: &WorkArea,
    ) -> Result<BTreeMap<String, String>, InvalidParams> {
        let mut confined = BTreeMap::new();
        for schema in self.params.iter().filter(|schema| schema.path) {
            let name = &schema.descriptor.name;
            if let Some(Value::String(text)) = params.get(name) {
                let wire = area.confine(text).map_err(|refused| {
                    debug!(
                        "Path param `{name}` is outside the work area, refused as {}",
                        refused.as_str()
                    );
                    InvalidParams::Rejected {
                        param: name.clone(),
                        fault: ParamFault::OutsideWorkArea,
                    }
                })?;
                confined.insert(name.clone(), wire.as_str().to_string());
            }
        }
        Ok(confined)
    }

    /// The plan for one run. Every path param the task passed is confined first, so one the
    /// work area refuses fails here with no plan. A value fills one command argument or one
    /// span of prompt text and is never parsed again. A command naming a param the task left
    /// out is dropped, so the run keeps its default; in a prompt that param is empty text.
    pub(crate) fn render(
        &self,
        params: &ValidatedParams,
        builtins: &Builtins,
    ) -> Result<RunPlan, InvalidParams> {
        let confined = self.confined_paths(params, builtins.area)?;
        let text = |slot: &Slot| match slot {
            Slot::Literal(text) => Some(text.clone()),
            Slot::Param(name) if name == PROMPT => Some(builtins.prompt.to_string()),
            Slot::Param(name) if name == WORK_DIR => Some(builtins.work_dir.to_string()),
            Slot::Param(name) => confined
                .get(name.as_str())
                .cloned()
                .or_else(|| params.get(name).map(value_text)),
        };
        let steps = self
            .steps
            .iter()
            .filter_map(|step| match step {
                Step::Prompt(Template(slots)) => Some(protocol::Step::Prompt {
                    text: slots
                        .iter()
                        .map(|slot| text(slot).unwrap_or_default())
                        .collect(),
                }),
                Step::Command { verb, args } => args
                    .iter()
                    .map(text)
                    .collect::<Option<Vec<_>>>()
                    .map(|args| protocol::Step::Command {
                        verb: verb.to_string(),
                        args,
                    }),
            })
            .collect();
        Ok(RunPlan {
            v: PROTOCOL_VERSION,
            profile: self.name.clone(),
            steps,
            session: builtins.session.clone(),
            interaction: InteractionPolicy::Deny,
            expires_at_secs: builtins.expires_at_secs,
            path_params: confined,
        })
    }

    fn compile(profile: &ProfileConfig, default: bool) -> Result<Self, Vec<ProfileError>> {
        let name = &profile.name;
        let mut errors = Vec::new();
        if !shows_as_written(name, WORKER_PROFILE_NAME_MAX_CHARS) {
            errors.push(ProfileError::ProfileNameChanged {
                profile: name.clone(),
            });
        }
        let mut patterns = Vec::new();
        for (param, config) in &profile.params {
            if !shows_as_written(param, WORKER_PARAM_NAME_MAX_CHARS) {
                errors.push(ProfileError::ParamNameChanged {
                    profile: name.clone(),
                    param: param.clone(),
                });
            }
            let pattern = config
                .pattern
                .as_deref()
                .map(|text| compile_pattern(text).map_err(|fault| fault.into_error(name, param)));
            patterns.push(match pattern {
                Some(Err(error)) => {
                    errors.push(error);
                    None
                }
                Some(Ok(regex)) => Some(regex),
                None => None,
            });
        }

        let mut steps = Vec::new();
        let mut in_command = HashSet::new();
        let mut after_command = false;
        for (index, text) in profile.macro_lines.iter().enumerate() {
            let line = Line { profile, index };
            match line.parse(text, after_command) {
                Ok(step) => {
                    if let Step::Command { args, .. } = &step {
                        in_command.extend(args.iter().filter_map(|slot| match slot {
                            Slot::Param(param) => Some(param.clone()),
                            Slot::Literal(_) => None,
                        }));
                    }
                    steps.push(step);
                }
                Err(error) => errors.push(error),
            }
            after_command |= parse_command(unfence(text), PREFIX).is_some();
        }
        if !errors.is_empty() {
            return Err(errors);
        }

        let params = profile
            .params
            .iter()
            .zip(patterns)
            .map(|((param, config), pattern)| {
                ParamSchema::new(param, config, pattern, in_command.contains(param))
            })
            .collect();
        Ok(Self {
            name: name.clone(),
            default,
            steps,
            params,
            run_timeout_secs: profile.run_timeout_secs,
            outputs: profile.outputs.clone(),
            restartable: profile.restartable,
        })
    }
}

enum PatternFault {
    TooLong { chars: usize },
    Invalid { reason: String },
}

impl PatternFault {
    fn into_error(self, profile: &str, param: &str) -> ProfileError {
        let (profile, param) = (profile.to_string(), param.to_string());
        match self {
            Self::TooLong { chars } => ProfileError::PatternTooLong {
                profile,
                param,
                chars,
            },
            Self::Invalid { reason } => ProfileError::PatternInvalid {
                profile,
                param,
                reason,
            },
        }
    }
}

fn compile_pattern(text: &str) -> Result<Regex, PatternFault> {
    let chars = text.chars().count();
    if chars > PATTERN_MAX_CHARS {
        return Err(PatternFault::TooLong { chars });
    }
    RegexBuilder::new(text)
        .backtrack_limit(PATTERN_BACKTRACK_LIMIT)
        .build()
        .map_err(|error| PatternFault::Invalid {
            reason: error.to_string(),
        })
}

/// One macro line of a profile, for parsing and for naming it in an error.
struct Line<'a> {
    profile: &'a ProfileConfig,
    index: usize,
}

impl Line<'_> {
    fn parse(&self, text: &str, after_command: bool) -> Result<Step, ProfileError> {
        if is_shell_line(text) {
            return Err(ProfileError::ShellStep {
                profile: self.profile_name(),
                line: self.index,
            });
        }
        match parse_command(unfence(text), PREFIX) {
            Some((head, args)) => self.command(&head, args.unwrap_or(""), after_command),
            None => self.prompt(text),
        }
    }

    fn profile_name(&self) -> String {
        self.profile.name.clone()
    }

    fn prompt(&self, text: &str) -> Result<Step, ProfileError> {
        if text.trim() == format!("{{{{{PROMPT}}}}}") {
            return Ok(Step::Prompt(Template(vec![Slot::Param(
                PROMPT.to_string(),
            )])));
        }
        let pieces = self.pieces(text)?;
        if pieces.contains(&Slot::Param(PROMPT.to_string())) {
            return Err(self.misplaced_prompt());
        }
        Ok(Step::Prompt(Template(pieces)))
    }

    fn command(&self, head: &str, args: &str, after_command: bool) -> Result<Step, ProfileError> {
        let named = head.strip_prefix('.').unwrap_or(head);
        if named.contains("{{") || named.contains("}}") {
            return Err(ProfileError::PlaceholderInVerb {
                profile: self.profile_name(),
                line: self.index,
            });
        }
        let Some(verb) = PROFILE_VERBS.into_iter().find(|verb| *verb == named) else {
            return Err(ProfileError::VerbNotAllowed {
                profile: self.profile_name(),
                line: self.index,
                verb: named.to_string(),
            });
        };
        let args = args
            .split_whitespace()
            .map(|token| self.slot(token))
            .collect::<Result<Vec<_>, _>>()?;
        // The REPL reads a first option without `=` as a session name and `model=` as a
        // raw model pick, so a task never fills an option.
        if verb == "agent"
            && let Some(Slot::Param(param)) = args
                .iter()
                .skip(1)
                .find(|slot| matches!(slot, Slot::Param(_)))
        {
            return Err(ProfileError::PlaceholderInAgentOption {
                profile: self.profile_name(),
                line: self.index,
                param: param.clone(),
            });
        }
        let fits = match (verb, args.as_slice()) {
            ("role" | "model", [_]) => true,
            ("skill", [Slot::Literal(load), _]) => load == "load",
            ("agent", [_, options @ ..]) => options.iter().all(is_agent_option),
            _ => false,
        };
        if !fits {
            return Err(ProfileError::CommandShape {
                profile: self.profile_name(),
                line: self.index,
                usage: usage(verb),
            });
        }
        if verb == "agent" && after_command {
            return Err(ProfileError::AgentNotFirst {
                profile: self.profile_name(),
                line: self.index,
            });
        }
        if let ("agent" | "model" | "role", [Slot::Param(param), ..])
        | ("skill", [_, Slot::Param(param)]) = (verb, args.as_slice())
        {
            // `work_dir` is a builtin and never in `params`, so it gets its own error first.
            if param == WORK_DIR && matches!(verb, "role" | "skill") {
                return Err(ProfileError::WorkDirInName {
                    profile: self.profile_name(),
                    line: self.index,
                    verb,
                });
            }
            if self
                .profile
                .params
                .get(param)
                .is_none_or(|config| config.values.is_none())
            {
                return Err(ProfileError::ChoiceWithoutValues {
                    profile: self.profile_name(),
                    line: self.index,
                    verb,
                    param: param.clone(),
                });
            }
        }
        Ok(Step::Command { verb, args })
    }

    /// A command argument: plain text or exactly one whole placeholder.
    fn slot(&self, token: &str) -> Result<Slot, ProfileError> {
        let mut pieces = self.pieces(token)?;
        let prompt = Slot::Param(PROMPT.to_string());
        if pieces.contains(&prompt) {
            return Err(self.misplaced_prompt());
        }
        match pieces.pop() {
            Some(slot) if pieces.is_empty() => Ok(slot),
            _ => Err(ProfileError::PlaceholderNotWholeToken {
                profile: self.profile_name(),
                line: self.index,
                token: token.to_string(),
            }),
        }
    }

    /// `text` split at its `{{name}}` placeholders. Braces that do not form one, such as
    /// an unclosed `{{`, a stray `}}` or a name with spaces, are refused.
    fn pieces(&self, text: &str) -> Result<Vec<Slot>, ProfileError> {
        let malformed = || ProfileError::MalformedPlaceholder {
            profile: self.profile_name(),
            line: self.index,
        };
        let mut pieces = Vec::new();
        let mut rest = text;
        loop {
            let open = rest.find("{{");
            let close = rest.find("}}");
            if close.is_some_and(|close| open.is_none_or(|open| close < open)) {
                return Err(malformed());
            }
            let Some(open) = open else {
                if !rest.is_empty() {
                    pieces.push(Slot::Literal(rest.to_string()));
                }
                return Ok(pieces);
            };
            if open > 0 {
                pieces.push(Slot::Literal(rest[..open].to_string()));
            }
            let after = &rest[open + 2..];
            let end = after.find("}}").ok_or_else(malformed)?;
            let name = &after[..end];
            if name.is_empty()
                || name
                    .chars()
                    .any(|c| c.is_whitespace() || c == '{' || c == '}')
            {
                return Err(malformed());
            }
            if !WORKER_RESERVED_PARAM_NAMES.contains(&name)
                && !self.profile.params.contains_key(name)
            {
                return Err(ProfileError::UndeclaredPlaceholder {
                    profile: self.profile_name(),
                    line: self.index,
                    name: name.to_string(),
                });
            }
            pieces.push(Slot::Param(name.to_string()));
            rest = &after[end + 2..];
        }
    }

    fn misplaced_prompt(&self) -> ProfileError {
        ProfileError::MisplacedPrompt {
            profile: self.profile_name(),
            line: self.index,
        }
    }
}

fn is_agent_option(slot: &Slot) -> bool {
    match slot {
        Slot::Param(_) => false,
        Slot::Literal(token) => token
            .split_once('=')
            .is_some_and(|(key, _)| !key.is_empty()),
    }
}

fn usage(verb: &str) -> &'static str {
    match verb {
        "agent" => ".agent <name> [key=value...]",
        "model" => ".model <name>",
        "role" => ".role <name>",
        _ => ".skill load <name>",
    }
}

/// Every profile the worker offers, compiled.
#[derive(Debug, Clone)]
pub(crate) struct ProfileSet {
    profiles: Vec<CompiledProfile>,
}

impl ProfileSet {
    /// Refuses the config with every error found; bounds are checked first, by
    /// `WorkerConfig::validate`, and stop the compile on their own.
    pub(crate) fn compile(config: &WorkerConfig) -> Result<Self, Vec<ProfileError>> {
        config
            .validate()
            .map_err(|error| vec![ProfileError::Config(error)])?;
        let mut errors = Vec::new();
        if let Some(name) = &config.default_profile
            && !config.profiles.iter().any(|profile| &profile.name == name)
        {
            errors.push(ProfileError::UnknownDefaultProfile { name: name.clone() });
        }
        let mut profiles = Vec::new();
        for profile in &config.profiles {
            let default = config.default_profile.as_ref() == Some(&profile.name);
            match CompiledProfile::compile(profile, default) {
                Ok(compiled) => profiles.push(compiled),
                Err(found) => errors.extend(found),
            }
        }
        if errors.is_empty() {
            Ok(Self { profiles })
        } else {
            Err(errors)
        }
    }

    pub(crate) fn get(&self, name: &str) -> Option<&CompiledProfile> {
        self.profiles.iter().find(|profile| profile.name == name)
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.get(name).is_some()
    }

    /// The profile a task naming none runs, when `default_profile` is set.
    pub(crate) fn default_profile(&self) -> Option<&CompiledProfile> {
        self.profiles.iter().find(|profile| profile.default)
    }

    pub(crate) fn descriptors(&self) -> Vec<ProfileDescriptor> {
        self.profiles
            .iter()
            .map(CompiledProfile::descriptor)
            .collect()
    }
}

/// Why `mesh.worker.profiles` was refused at load, naming the profile and key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProfileError {
    Config(WorkerConfigError),
    UnknownDefaultProfile {
        name: String,
    },
    ProfileNameChanged {
        profile: String,
    },
    ParamNameChanged {
        profile: String,
        param: String,
    },
    PatternTooLong {
        profile: String,
        param: String,
        chars: usize,
    },
    PatternInvalid {
        profile: String,
        param: String,
        reason: String,
    },
    ShellStep {
        profile: String,
        line: usize,
    },
    VerbNotAllowed {
        profile: String,
        line: usize,
        verb: String,
    },
    PlaceholderInVerb {
        profile: String,
        line: usize,
    },
    PlaceholderNotWholeToken {
        profile: String,
        line: usize,
        token: String,
    },
    MalformedPlaceholder {
        profile: String,
        line: usize,
    },
    UndeclaredPlaceholder {
        profile: String,
        line: usize,
        name: String,
    },
    MisplacedPrompt {
        profile: String,
        line: usize,
    },
    CommandShape {
        profile: String,
        line: usize,
        usage: &'static str,
    },
    AgentNotFirst {
        profile: String,
        line: usize,
    },
    PlaceholderInAgentOption {
        profile: String,
        line: usize,
        param: String,
    },
    /// A model, agent, role or skill a task would pick through a param with no `values` list.
    ChoiceWithoutValues {
        profile: String,
        line: usize,
        verb: &'static str,
        param: String,
    },
    /// A role or skill named by the session dir, which is a path and never a name.
    WorkDirInName {
        profile: String,
        line: usize,
        verb: &'static str,
    },
}

fn verb_list() -> String {
    let verbs: Vec<String> = PROFILE_VERBS
        .iter()
        .map(|verb| format!(".{verb}"))
        .collect();
    verbs.join(", ")
}

impl fmt::Display for ProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(error) => fmt::Display::fmt(error, f),
            Self::UnknownDefaultProfile { name } => write!(
                f,
                "mesh.worker.default_profile is '{name}', which no profile declares; use a name from mesh.worker.profiles, or unset it"
            ),
            Self::ProfileNameChanged { profile } => write!(
                f,
                "mesh.worker.profiles[{profile}].name has characters a card cannot show as written; use printable text with no leading or trailing space"
            ),
            Self::ParamNameChanged { profile, param } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}] has a name a card cannot show as written; use printable text with no leading or trailing space"
            ),
            Self::PatternTooLong {
                profile,
                param,
                chars,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}].pattern is {chars} characters, which is over the cap; use {PATTERN_MAX_CHARS} or fewer"
            ),
            Self::PatternInvalid {
                profile,
                param,
                reason,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].params[{param}].pattern does not compile ({reason}); fix the regex"
            ),
            Self::ShellStep { profile, line } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] is a shell command; a profile runs only prompts and {}",
                verb_list()
            ),
            Self::VerbNotAllowed {
                profile,
                line,
                verb,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] runs .{verb}, which a profile may not run; use one of {}, or start a prompt line with something other than . or /",
                verb_list()
            ),
            Self::PlaceholderInVerb { profile, line } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] has a placeholder in its command name; write the command name out"
            ),
            Self::PlaceholderNotWholeToken {
                profile,
                line,
                token,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] argument '{token}' mixes a placeholder with other text; make each argument one {{{{name}}}} or plain text"
            ),
            Self::MalformedPlaceholder { profile, line } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] has braces that do not form a placeholder; write placeholders as {{{{name}}}} with no spaces"
            ),
            Self::UndeclaredPlaceholder {
                profile,
                line,
                name,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] uses {{{{{name}}}}}, which is not a param of this profile; declare it under params, or use {}",
                WORKER_RESERVED_PARAM_NAMES.join(" or ")
            ),
            Self::MisplacedPrompt { profile, line } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] uses {{{{{PROMPT}}}}} inside other text or a command; put it alone on a line of its own"
            ),
            Self::CommandShape {
                profile,
                line,
                usage,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] does not have the form {usage}; write it that way"
            ),
            Self::AgentNotFirst { profile, line } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] runs .agent after another command; use at most one .agent, as the first command"
            ),
            Self::PlaceholderInAgentOption {
                profile,
                line,
                param,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] passes {{{{{param}}}}} as an .agent option, which a task may not set; write each option out as key=value"
            ),
            Self::ChoiceWithoutValues {
                profile,
                line,
                verb,
                param,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] lets a task pick the .{verb} through '{param}', which lists no values; give the param a values list, or write the name out"
            ),
            Self::WorkDirInName {
                profile,
                line,
                verb,
            } => write!(
                f,
                "mesh.worker.profiles[{profile}].macro[{line}] names the .{verb} with {{{{{WORK_DIR}}}}}, which is a path and not a name; write the name out, or pass it through a declared param"
            ),
        }
    }
}

impl Error for ProfileError {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::ParamType as ConfigType;
    use crate::mesh::card::{RequesterCard, work_view};
    use crate::mesh::test_support::{TempDir, t_epoch};
    use crate::mesh::trust::parse_hash;
    use crate::mesh::work::card::WorkOffer;
    use crate::mesh::work::constants::WORK_PROFILES_MAX;
    use crate::mesh::work::grant::{Acceptance, BudgetOverrides, ProfileScope, WorkGrant};
    use crate::mesh::work::isolation::WorkSessionKey;
    use indexmap::IndexMap;
    use serde_json::json;
    use std::fs;

    fn param(kind: ConfigType) -> ParamConfig {
        ParamConfig {
            kind,
            required: false,
            max_chars: None,
            values: None,
            pattern: None,
            path: false,
        }
    }

    fn choice(values: &[&str]) -> ParamConfig {
        ParamConfig {
            values: Some(values.iter().map(|value| value.to_string()).collect()),
            ..param(ConfigType::Str)
        }
    }

    fn profile_with(name: &str, lines: &[&str], params: Vec<(&str, ParamConfig)>) -> ProfileConfig {
        ProfileConfig {
            name: name.to_string(),
            macro_lines: lines.iter().map(|line| line.to_string()).collect(),
            params: params
                .into_iter()
                .map(|(name, config)| (name.to_string(), config))
                .collect::<IndexMap<_, _>>(),
            run_timeout_secs: None,
            outputs: Vec::new(),
            restartable: false,
        }
    }

    /// Profile `p` with a free str `r`, strs `m` and `k` with values and a uint `n`.
    fn profile(lines: &[&str]) -> ProfileConfig {
        profile_with(
            "p",
            lines,
            vec![
                ("r", param(ConfigType::Str)),
                ("m", choice(&["gpt", "claude"])),
                ("k", choice(&["reviewer", "lint"])),
                ("n", param(ConfigType::Uint)),
            ],
        )
    }

    fn worker(profiles: Vec<ProfileConfig>) -> WorkerConfig {
        WorkerConfig {
            profiles,
            ..WorkerConfig::default()
        }
    }

    fn compile_one(profile: ProfileConfig) -> CompiledProfile {
        let set = ProfileSet::compile(&worker(vec![profile])).unwrap();
        set.profiles.into_iter().next().unwrap()
    }

    fn errors(config: &WorkerConfig) -> Vec<ProfileError> {
        ProfileSet::compile(config).unwrap_err()
    }

    fn params(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    /// The parts of a refusal's message that point the owner at the offending key.
    fn named_in_message(error: &ProfileError) -> Vec<String> {
        use ProfileError as E;
        use WorkerConfigError as C;
        let at =
            |profile: &str, line: &usize| format!("mesh.worker.profiles[{profile}].macro[{line}]");
        match error {
            E::Config(C::TooManyProfiles { count }) => {
                vec![format!("mesh.worker.profiles is {count} entries")]
            }
            E::Config(C::DuplicateProfileName { name } | C::ProfileNameLength { name, .. })
            | E::ProfileNameChanged { profile: name } => {
                vec![format!("mesh.worker.profiles[{name}].name")]
            }
            E::Config(C::EmptyMacro { profile }) => {
                vec![format!("mesh.worker.profiles[{profile}].macro")]
            }
            E::Config(C::TooManyParams { profile, .. }) => {
                vec![format!("mesh.worker.profiles[{profile}].params is")]
            }
            E::Config(
                C::ParamNameLength { profile, param, .. } | C::ReservedParamName { profile, param },
            )
            | E::ParamNameChanged { profile, param } => {
                vec![format!("mesh.worker.profiles[{profile}].params[{param}] ")]
            }
            E::Config(
                C::EmptyValues { profile, param }
                | C::TooManyValues { profile, param, .. }
                | C::ValueLength { profile, param, .. },
            ) => vec![format!(
                "mesh.worker.profiles[{profile}].params[{param}].values"
            )],
            E::Config(C::StrOnlyKey {
                profile,
                param,
                key,
                ..
            }) => vec![format!(
                "mesh.worker.profiles[{profile}].params[{param}].{key}"
            )],
            E::Config(C::MaxCostOutOfRange { cost }) => {
                vec![format!("mesh.worker.max_cost_usd_per_day is {cost}")]
            }
            E::Config(C::ArtifactGrantUsesZero) => {
                vec!["mesh.worker.artifact_grant_uses is 0".to_string()]
            }
            E::Config(C::WorkRootNotAbsolute { path }) => {
                vec![format!("mesh.worker.work_root is '{}'", path.display())]
            }
            E::UnknownDefaultProfile { name } => {
                vec![format!("mesh.worker.default_profile is '{name}'")]
            }
            E::PatternTooLong { profile, param, .. } | E::PatternInvalid { profile, param, .. } => {
                vec![format!(
                    "mesh.worker.profiles[{profile}].params[{param}].pattern"
                )]
            }
            E::ShellStep { profile, line }
            | E::PlaceholderInVerb { profile, line }
            | E::MalformedPlaceholder { profile, line }
            | E::MisplacedPrompt { profile, line }
            | E::AgentNotFirst { profile, line } => vec![at(profile, line)],
            E::CommandShape {
                profile,
                line,
                usage,
            } => vec![at(profile, line), usage.to_string()],
            E::VerbNotAllowed {
                profile,
                line,
                verb,
            } => vec![at(profile, line), format!("runs .{verb},")],
            E::PlaceholderNotWholeToken {
                profile,
                line,
                token,
            } => vec![at(profile, line), format!("'{token}'")],
            E::UndeclaredPlaceholder {
                profile,
                line,
                name: param,
            }
            | E::PlaceholderInAgentOption {
                profile,
                line,
                param,
            } => vec![at(profile, line), format!("{{{{{param}}}}}")],
            E::ChoiceWithoutValues {
                profile,
                line,
                verb,
                param,
            } => vec![at(profile, line), format!(".{verb} through '{param}'")],
            E::WorkDirInName {
                profile,
                line,
                verb,
            } => vec![
                at(profile, line),
                format!(".{verb} with {{{{{WORK_DIR}}}}}"),
            ],
        }
    }

    fn assert_names_its_key(error: &ProfileError) {
        let text = error.to_string();
        for needle in named_in_message(error) {
            assert!(text.contains(&needle), "{text:?} lacks {needle:?}");
        }
        assert!(text.contains("; "), "{text}");
    }

    #[test]
    fn a_compiled_profile_carries_its_run_timeout_and_outputs() {
        let compiled = compile_one(ProfileConfig {
            run_timeout_secs: Some(90),
            outputs: vec!["out/**".to_string(), "report.md".to_string()],
            ..profile(&["hi"])
        });
        assert_eq!(compiled.run_timeout_secs(), Some(90));
        assert_eq!(compiled.outputs(), ["out/**", "report.md"]);

        let bare = compile_one(profile(&["hi"]));
        assert_eq!(bare.run_timeout_secs(), None);
        assert!(bare.outputs().is_empty());
    }

    #[test]
    fn a_compiled_profile_is_restartable_only_when_its_config_says_so() {
        let restartable = compile_one(ProfileConfig {
            restartable: true,
            ..profile(&["hi"])
        });
        assert!(restartable.restartable());
        assert!(!compile_one(profile(&["hi"])).restartable());
    }

    #[test]
    fn each_load_refusal_is_a_typed_error_naming_the_profile_and_key() {
        let p = || "p".to_string();
        let mut seventeen = Vec::new();
        for i in 0..17 {
            seventeen.push(profile_with(&format!("p{i}"), &["hi"], Vec::new()));
        }
        let nine_params: Vec<(&str, ParamConfig)> = ["a", "b", "c", "d", "e", "f", "g", "h", "i"]
            .into_iter()
            .map(|name| (name, param(ConfigType::Bool)))
            .collect();
        let long_param = "x".repeat(33);
        let mut config_rows: Vec<(WorkerConfig, WorkerConfigError)> = vec![
            (
                worker(seventeen),
                WorkerConfigError::TooManyProfiles { count: 17 },
            ),
            (
                worker(vec![profile(&["hi"]), profile(&["hi"])]),
                WorkerConfigError::DuplicateProfileName { name: p() },
            ),
            (
                worker(vec![profile_with(&"x".repeat(33), &["hi"], Vec::new())]),
                WorkerConfigError::ProfileNameLength {
                    name: "x".repeat(33),
                    chars: 33,
                },
            ),
            (
                worker(vec![profile_with("p", &[], Vec::new())]),
                WorkerConfigError::EmptyMacro { profile: p() },
            ),
            (
                worker(vec![profile_with(
                    "p",
                    &["hi"],
                    vec![(long_param.as_str(), param(ConfigType::Str))],
                )]),
                WorkerConfigError::ParamNameLength {
                    profile: p(),
                    param: long_param.clone(),
                    chars: 33,
                },
            ),
            (
                worker(vec![profile_with(
                    "p",
                    &["hi"],
                    vec![("", param(ConfigType::Str))],
                )]),
                WorkerConfigError::ParamNameLength {
                    profile: p(),
                    param: String::new(),
                    chars: 0,
                },
            ),
            (
                worker(vec![profile_with("p", &["hi"], nine_params)]),
                WorkerConfigError::TooManyParams {
                    profile: p(),
                    count: 9,
                },
            ),
            (
                worker(vec![profile_with(
                    "p",
                    &["hi"],
                    vec![("prompt", param(ConfigType::Str))],
                )]),
                WorkerConfigError::ReservedParamName {
                    profile: p(),
                    param: "prompt".to_string(),
                },
            ),
            (
                worker(vec![profile_with(
                    "p",
                    &["hi"],
                    vec![("work_dir", param(ConfigType::Str))],
                )]),
                WorkerConfigError::ReservedParamName {
                    profile: p(),
                    param: "work_dir".to_string(),
                },
            ),
            (
                worker(vec![profile_with("p", &["hi"], vec![("v", choice(&[]))])]),
                WorkerConfigError::EmptyValues {
                    profile: p(),
                    param: "v".to_string(),
                },
            ),
            (
                worker(vec![profile_with(
                    "p",
                    &["hi"],
                    vec![("v", choice(&["1", "2", "3", "4", "5", "6", "7", "8", "9"]))],
                )]),
                WorkerConfigError::TooManyValues {
                    profile: p(),
                    param: "v".to_string(),
                    count: 9,
                },
            ),
            (
                worker(vec![profile_with(
                    "p",
                    &["hi"],
                    vec![("v", choice(&[&"v".repeat(33)]))],
                )]),
                WorkerConfigError::ValueLength {
                    profile: p(),
                    param: "v".to_string(),
                    value: "v".repeat(33),
                    chars: 33,
                },
            ),
            (
                worker(vec![profile_with(
                    "p",
                    &["hi"],
                    vec![(
                        "u",
                        ParamConfig {
                            pattern: Some("^a".to_string()),
                            ..param(ConfigType::Uint)
                        },
                    )],
                )]),
                WorkerConfigError::StrOnlyKey {
                    profile: p(),
                    param: "u".to_string(),
                    key: "pattern",
                    kind: ConfigType::Uint,
                },
            ),
            (
                WorkerConfig {
                    max_cost_usd_per_day: -1.0,
                    ..worker(Vec::new())
                },
                WorkerConfigError::MaxCostOutOfRange {
                    cost: "-1".to_string(),
                },
            ),
            (
                WorkerConfig {
                    artifact_grant_uses: 0,
                    ..worker(Vec::new())
                },
                WorkerConfigError::ArtifactGrantUsesZero,
            ),
        ];
        let str_only: [(&'static str, ConfigType, ParamConfig); 3] = [
            (
                "max_chars",
                ConfigType::Uint,
                ParamConfig {
                    max_chars: Some(4),
                    ..param(ConfigType::Uint)
                },
            ),
            (
                "values",
                ConfigType::Bool,
                ParamConfig {
                    values: Some(vec!["a".to_string()]),
                    ..param(ConfigType::Bool)
                },
            ),
            (
                "path",
                ConfigType::Uint,
                ParamConfig {
                    path: true,
                    ..param(ConfigType::Uint)
                },
            ),
        ];
        for (key, kind, config) in str_only {
            config_rows.push((
                worker(vec![profile_with("p", &["hi"], vec![("u", config)])]),
                WorkerConfigError::StrOnlyKey {
                    profile: p(),
                    param: "u".to_string(),
                    key,
                    kind,
                },
            ));
        }
        for (config, expected) in config_rows {
            let expected = ProfileError::Config(expected);
            assert_eq!(errors(&config), std::slice::from_ref(&expected));
            assert_names_its_key(&expected);
        }

        let unknown_default = WorkerConfig {
            default_profile: Some("q".to_string()),
            ..worker(vec![profile(&["hi"])])
        };
        let named = |name: &str, params: Vec<(&str, ParamConfig)>| {
            worker(vec![profile_with(name, &["hi"], params)])
        };
        let with_pattern = |pattern: String| {
            named(
                "p",
                vec![(
                    "s",
                    ParamConfig {
                        pattern: Some(pattern),
                        ..param(ConfigType::Str)
                    },
                )],
            )
        };
        let mut rows: Vec<(WorkerConfig, ProfileError)> = vec![
            (
                unknown_default,
                ProfileError::UnknownDefaultProfile {
                    name: "q".to_string(),
                },
            ),
            (
                named(" p", Vec::new()),
                ProfileError::ProfileNameChanged {
                    profile: " p".to_string(),
                },
            ),
            (
                named("p\u{200b}", Vec::new()),
                ProfileError::ProfileNameChanged {
                    profile: "p\u{200b}".to_string(),
                },
            ),
            (
                named("p", vec![("s\u{7}", param(ConfigType::Str))]),
                ProfileError::ParamNameChanged {
                    profile: p(),
                    param: "s\u{7}".to_string(),
                },
            ),
            (
                with_pattern("a".repeat(PATTERN_MAX_CHARS + 1)),
                ProfileError::PatternTooLong {
                    profile: p(),
                    param: "s".to_string(),
                    chars: PATTERN_MAX_CHARS + 1,
                },
            ),
        ];
        let malformed = ProfileError::MalformedPlaceholder {
            profile: p(),
            line: 0,
        };
        let misplaced = ProfileError::MisplacedPrompt {
            profile: p(),
            line: 0,
        };
        let step_rows: Vec<(Vec<&str>, ProfileError)> = vec![
            (
                vec!["!ls"],
                ProfileError::ShellStep {
                    profile: p(),
                    line: 0,
                },
            ),
            (
                vec![".{{r}} x"],
                ProfileError::PlaceholderInVerb {
                    profile: p(),
                    line: 0,
                },
            ),
            (vec!["hello {{"], malformed.clone()),
            (vec!["hello {{ r }}"], malformed.clone()),
            (vec!["a }} b"], malformed.clone()),
            (vec![".role {{r"], malformed),
            (vec!["say {{prompt}}"], misplaced.clone()),
            (vec![".role {{prompt}}"], misplaced),
            (
                vec!["hi", ".role r", ".agent a"],
                ProfileError::AgentNotFirst {
                    profile: p(),
                    line: 2,
                },
            ),
            (
                vec![".agent a", ".agent b"],
                ProfileError::AgentNotFirst {
                    profile: p(),
                    line: 1,
                },
            ),
        ];
        for (lines, expected) in step_rows {
            rows.push((worker(vec![profile(&lines)]), expected));
        }
        for verb in ["session", "save", "mesh", "set", "rag", "macro", "x", ""] {
            rows.push((
                worker(vec![profile(&[&format!(".{verb} something")])]),
                ProfileError::VerbNotAllowed {
                    profile: p(),
                    line: 0,
                    verb: verb.to_string(),
                },
            ));
        }
        for line in ["/mesh status", "::: .mesh status :::", "  .set x 1"] {
            let verb = if line.contains("set") { "set" } else { "mesh" };
            rows.push((
                worker(vec![profile(&[line])]),
                ProfileError::VerbNotAllowed {
                    profile: p(),
                    line: 0,
                    verb: verb.to_string(),
                },
            ));
        }
        for token in ["x{{r}}", "{{r}}{{m}}", "{{r}}:x"] {
            rows.push((
                worker(vec![profile(&[&format!(".role {token}")])]),
                ProfileError::PlaceholderNotWholeToken {
                    profile: p(),
                    line: 0,
                    token: token.to_string(),
                },
            ));
        }
        for line in ["hi {{nope}}", ".role {{nope}}"] {
            rows.push((
                worker(vec![profile(&[line])]),
                ProfileError::UndeclaredPlaceholder {
                    profile: p(),
                    line: 0,
                    name: "nope".to_string(),
                },
            ));
        }
        for (line, verb) in [
            (".role", "role"),
            (".role reviewer be terse", "role"),
            (".skill review", "skill"),
            (".skill unload review", "skill"),
            (".skill load", "skill"),
            (".model", "model"),
            (".model a b", "model"),
            (".agent", "agent"),
            (".agent coder verbose", "agent"),
            (".agent coder =x", "agent"),
        ] {
            rows.push((
                worker(vec![profile(&[line])]),
                ProfileError::CommandShape {
                    profile: p(),
                    line: 0,
                    usage: usage(verb),
                },
            ));
        }
        for param in ["r", "n", "m", "work_dir"] {
            rows.push((
                worker(vec![profile(&[&format!(".agent a {{{{{param}}}}}")])]),
                ProfileError::PlaceholderInAgentOption {
                    profile: p(),
                    line: 0,
                    param: param.to_string(),
                },
            ));
        }
        rows.push((
            worker(vec![profile(&[".agent a x=1 {{m}} y=2"])]),
            ProfileError::PlaceholderInAgentOption {
                profile: p(),
                line: 0,
                param: "m".to_string(),
            },
        ));
        for (line, verb, param) in [
            (".model {{r}}", "model", "r"),
            (".model {{n}}", "model", "n"),
            (".model {{work_dir}}", "model", "work_dir"),
            (".agent {{r}}", "agent", "r"),
            (".agent {{work_dir}}", "agent", "work_dir"),
            (".role {{r}}", "role", "r"),
            (".role {{n}}", "role", "n"),
            (".skill load {{r}}", "skill", "r"),
            (".skill load {{n}}", "skill", "n"),
        ] {
            rows.push((
                worker(vec![profile(&[line])]),
                ProfileError::ChoiceWithoutValues {
                    profile: p(),
                    line: 0,
                    verb,
                    param: param.to_string(),
                },
            ));
        }
        for (line, verb) in [
            (".role {{work_dir}}", "role"),
            (".skill load {{work_dir}}", "skill"),
        ] {
            rows.push((
                worker(vec![profile(&[line])]),
                ProfileError::WorkDirInName {
                    profile: p(),
                    line: 0,
                    verb,
                },
            ));
        }

        for (config, expected) in rows {
            let found = errors(&config);
            assert_eq!(
                found,
                std::slice::from_ref(&expected),
                "{:?}",
                config.profiles
            );
            assert_names_its_key(&expected);
        }

        let invalid = errors(&with_pattern("(".to_string()));
        assert!(
            matches!(&invalid[..], [ProfileError::PatternInvalid { profile, param, .. }] if profile == "p" && param == "s"),
            "{invalid:?}"
        );
        assert!(
            invalid[0]
                .to_string()
                .starts_with("mesh.worker.profiles[p].params[s].pattern does not compile")
        );
        assert_names_its_key(&invalid[0]);
    }

    #[test]
    fn every_step_and_param_error_is_reported_at_once() {
        let mut bad = profile(&[".mesh status", "ok", "{{nope}}"]);
        bad.params.insert(
            "s".to_string(),
            ParamConfig {
                pattern: Some("(".to_string()),
                ..param(ConfigType::Str)
            },
        );
        let config = WorkerConfig {
            default_profile: Some("q".to_string()),
            ..worker(vec![bad, profile_with("z", &[".save"], Vec::new())])
        };
        let found = errors(&config);
        assert_eq!(found.len(), 5, "{found:?}");
        assert_eq!(
            found[0],
            ProfileError::UnknownDefaultProfile {
                name: "q".to_string()
            }
        );
        assert_eq!(
            found[3],
            ProfileError::UndeclaredPlaceholder {
                profile: "p".to_string(),
                line: 2,
                name: "nope".to_string()
            }
        );
        assert_eq!(
            found[4],
            ProfileError::VerbNotAllowed {
                profile: "z".to_string(),
                line: 0,
                verb: "save".to_string()
            }
        );
    }

    #[test]
    fn steps_are_parsed_before_substitution() {
        let compiled = compile_one(profile(&[
            ".agent coder temperature=0",
            ".model {{m}}",
            "/role {{k}}",
            ".skill load {{k}}",
            "  {{prompt}}  ",
            "Review {{r}} in {{work_dir}} with {single} braces",
            "::: .role reviewer :::",
            "",
        ]));
        let lit = |text: &str| Slot::Literal(text.to_string());
        let var = |name: &str| Slot::Param(name.to_string());
        assert_eq!(
            compiled.steps(),
            [
                Step::Command {
                    verb: "agent",
                    args: vec![lit("coder"), lit("temperature=0")],
                },
                Step::Command {
                    verb: "model",
                    args: vec![var("m")],
                },
                Step::Command {
                    verb: "role",
                    args: vec![var("k")],
                },
                Step::Command {
                    verb: "skill",
                    args: vec![lit("load"), var("k")],
                },
                Step::Prompt(Template(vec![var("prompt")])),
                Step::Prompt(Template(vec![
                    lit("Review "),
                    var("r"),
                    lit(" in "),
                    var("work_dir"),
                    lit(" with {single} braces"),
                ])),
                Step::Command {
                    verb: "role",
                    args: vec![lit("reviewer")],
                },
                Step::Prompt(Template(Vec::new())),
            ]
        );
    }

    #[test]
    fn a_peer_value_never_becomes_a_dot_command() {
        let names = [".mesh", "/mesh", "a b", "-x", "a\nb", "reviewer"];
        let compiled = compile_one(profile_with(
            "p",
            &["{{q}}", ".role {{r}}"],
            vec![("q", param(ConfigType::Str)), ("r", choice(&names))],
        ));
        assert_eq!(
            compiled.steps()[0],
            Step::Prompt(Template(vec![Slot::Param("q".to_string())]))
        );
        let accepted = compiled
            .validate(&params(json!({"q": ".mesh status", "r": "reviewer"})))
            .unwrap();
        assert_eq!(accepted.get("q"), Some(&json!(".mesh status")));
        for value in &names[..names.len() - 1] {
            assert_eq!(
                compiled.validate(&params(json!({ "r": value }))),
                Err(InvalidParams::Rejected {
                    param: "r".to_string(),
                    fault: ParamFault::NotAToken,
                }),
                "{value:?}"
            );
        }
    }

    #[test]
    fn a_model_is_chosen_only_through_a_str_param_with_values() {
        let compiled = compile_one(profile(&[".model {{m}}"]));
        assert!(compiled.validate(&params(json!({"m": "gpt"}))).is_ok());
        assert_eq!(
            compiled.validate(&params(json!({"m": "other"}))),
            Err(InvalidParams::Rejected {
                param: "m".to_string(),
                fault: ParamFault::Violation(ParamViolation::NotAllowed),
            })
        );
        compile_one(profile(&[".model openai:gpt-4o"]));
        for line in [".model {{r}}", ".model {{n}}"] {
            assert!(matches!(
                &errors(&worker(vec![profile(&[line])]))[..],
                [ProfileError::ChoiceWithoutValues { verb: "model", .. }]
            ));
        }
    }

    #[test]
    fn a_role_or_skill_is_chosen_only_through_a_param_with_values() {
        let compiled = compile_one(profile(&[".role {{k}}", ".skill load {{k}}"]));
        assert!(compiled.validate(&params(json!({"k": "lint"}))).is_ok());
        assert_eq!(
            compiled.validate(&params(json!({"k": "other"}))),
            Err(InvalidParams::Rejected {
                param: "k".to_string(),
                fault: ParamFault::Violation(ParamViolation::NotAllowed),
            })
        );
        compile_one(profile(&[".role reviewer", ".skill load lint"]));
        for (line, verb) in [
            (".role {{r}}", "role"),
            (".role {{n}}", "role"),
            (".skill load {{r}}", "skill"),
            (".skill load {{n}}", "skill"),
        ] {
            assert!(
                matches!(
                    &errors(&worker(vec![profile(&[line])]))[..],
                    [ProfileError::ChoiceWithoutValues { verb: found, .. }] if *found == verb
                ),
                "{line}"
            );
        }
    }

    #[test]
    fn validate_refuses_undeclared_and_missing_params() {
        let compiled = compile_one(profile_with(
            "p",
            &["{{s}}"],
            vec![(
                "s",
                ParamConfig {
                    required: true,
                    ..param(ConfigType::Str)
                },
            )],
        ));
        assert_eq!(
            compiled.validate(&params(json!({"s": "x", "extra": 1}))),
            Err(InvalidParams::Undeclared {
                param: "extra".to_string()
            })
        );
        assert_eq!(
            compiled.validate(&params(json!({"prompt": "x", "s": "x"}))),
            Err(InvalidParams::Undeclared {
                param: "prompt".to_string()
            })
        );
        assert_eq!(
            compiled.validate(&Map::new()),
            Err(InvalidParams::Missing {
                param: "s".to_string()
            })
        );
        let optional = compile_one(profile(&["hi"]));
        assert_eq!(optional.validate(&Map::new()).unwrap().get("r"), None);
    }

    #[test]
    fn validate_reads_a_nil_param_as_absent() {
        let optional = compile_one(profile(&["hi"]));
        let validated = optional.validate(&params(json!({"r": null}))).unwrap();
        assert_eq!(validated.get("r"), None);
        assert_eq!(
            optional.validate(&params(json!({"extra": null}))),
            Err(InvalidParams::Undeclared {
                param: "extra".to_string()
            })
        );
        let required = compile_one(profile_with(
            "p",
            &["{{s}}"],
            vec![(
                "s",
                ParamConfig {
                    required: true,
                    ..param(ConfigType::Str)
                },
            )],
        ));
        assert_eq!(
            required.validate(&params(json!({"s": null}))),
            Err(InvalidParams::Missing {
                param: "s".to_string()
            })
        );
    }

    fn one_param(config: ParamConfig, line: &str) -> CompiledProfile {
        compile_one(profile_with("p", &[line], vec![("x", config)]))
    }

    fn fault_of(compiled: &CompiledProfile, value: Value) -> Option<ParamFault> {
        match compiled.validate(&params(json!({ "x": value }))) {
            Ok(_) => None,
            Err(InvalidParams::Rejected { fault, .. }) => Some(fault),
            Err(other) => panic!("{other:?}"),
        }
    }

    #[test]
    fn validate_checks_each_type() {
        let cases = [
            (ConfigType::Str, json!("x"), json!(1), ParamType::Str),
            (ConfigType::Uint, json!(7), json!(-1), ParamType::Uint),
            (ConfigType::Uint, json!(0), json!(1.5), ParamType::Uint),
            (
                ConfigType::Uint,
                json!(u64::MAX),
                json!("1"),
                ParamType::Uint,
            ),
            (
                ConfigType::Bool,
                json!(true),
                json!("true"),
                ParamType::Bool,
            ),
        ];
        for (kind, good, bad, expected) in cases {
            let compiled = one_param(param(kind), "{{x}}");
            assert_eq!(fault_of(&compiled, good), None);
            assert_eq!(
                fault_of(&compiled, bad),
                Some(ParamFault::Violation(ParamViolation::WrongType {
                    expected
                }))
            );
        }
    }

    #[test]
    fn validate_counts_max_chars_in_unicode_scalar_values() {
        let compiled = one_param(
            ParamConfig {
                max_chars: Some(3),
                ..param(ConfigType::Str)
            },
            "{{x}}",
        );
        assert_eq!(fault_of(&compiled, json!("\u{e9}\u{e9}\u{e9}")), None);
        assert_eq!(
            fault_of(&compiled, json!("abcd")),
            Some(ParamFault::Violation(ParamViolation::TooLong {
                max_chars: 3
            }))
        );
    }

    #[test]
    fn validate_checks_a_pattern() {
        let compiled = one_param(
            ParamConfig {
                pattern: Some("^[a-z]+$".to_string()),
                ..param(ConfigType::Str)
            },
            "{{x}}",
        );
        assert_eq!(fault_of(&compiled, json!("abc")), None);
        assert_eq!(fault_of(&compiled, json!("ab1")), Some(ParamFault::NoMatch));
    }

    #[test]
    fn a_pattern_that_hits_the_backtrack_limit_is_invalid_params() {
        // A plain `^(a+)+$` runs on the linear regex engine; the lookahead sends the whole
        // pattern to the backtracking one.
        let compiled = one_param(
            ParamConfig {
                pattern: Some("^(a+)+(?=$)".to_string()),
                ..param(ConfigType::Str)
            },
            "{{x}}",
        );
        let catastrophic = format!("{}b", "a".repeat(40));
        assert_eq!(
            fault_of(&compiled, json!(catastrophic)),
            Some(ParamFault::PatternGaveUp)
        );
        assert_eq!(fault_of(&compiled, json!("aaaa")), None);
        assert_eq!(fault_of(&compiled, json!("b")), Some(ParamFault::NoMatch));
    }

    #[test]
    fn validate_checks_a_path_by_its_spelling() {
        let compiled = one_param(
            ParamConfig {
                path: true,
                ..param(ConfigType::Str)
            },
            "{{x}}",
        );
        for good in ["src/lib.rs", "a", "a b/c", "dir\\file", ".hidden/x"] {
            assert_eq!(fault_of(&compiled, json!(good)), None, "{good:?}");
        }
        for bad in [
            "",
            "/etc",
            "\\x",
            "\\\\server\\share",
            "C:x",
            "c:\\x",
            "a/../b",
            "..",
            "./a",
            "a//b",
            "a/",
            "a\u{7}b",
        ] {
            assert_eq!(
                fault_of(&compiled, json!(bad)),
                Some(ParamFault::NotARelativePath),
                "{bad:?}"
            );
        }
    }

    #[test]
    fn a_command_slot_holds_a_str_param_to_one_token() {
        let longest = format!("a{}", "b".repeat(COMMAND_TOKEN_MAX_CHARS - 1));
        let over = format!("{longest}b");
        let good = [
            "reviewer",
            "openai:gpt-4o",
            "_a.b/c@d+e=f-g",
            longest.as_str(),
        ];
        let bad = [
            ".x",
            "/x",
            "-x",
            "a b",
            "a\u{e9}",
            "",
            "a/../../x",
            "a/./b",
            "a/..",
            "a//b",
            "a/",
            over.as_str(),
        ];
        for good in good {
            assert!(is_command_token(good), "{good:?}");
        }
        for bad in bad {
            assert!(!is_command_token(bad), "{bad:?}");
        }
        let listed = |value| one_param(choice(&[value]), ".role {{x}}");
        assert_eq!(fault_of(&listed("reviewer"), json!("reviewer")), None);
        assert_eq!(
            fault_of(&listed("a b"), json!("a b")),
            Some(ParamFault::NotAToken)
        );
    }

    fn area(tmp: &TempDir) -> WorkArea {
        let identity = parse_hash("0123456789abcdef0123456789abcdef").unwrap();
        let destination = parse_hash("00112233445566778899aabbccddeeff").unwrap();
        let session = WorkSessionKey::new(&identity, &destination, "thread");
        let area = WorkArea::new(&tmp.path.join("work"), &identity, &session);
        fs::create_dir_all(area.session_dir()).unwrap();
        area
    }

    const SESSION: &str = "session-one";

    fn render_with(
        compiled: &CompiledProfile,
        raw: Value,
        prompt: &str,
        area: &WorkArea,
    ) -> Result<RunPlan, InvalidParams> {
        let validated = compiled.validate(&params(raw)).unwrap();
        compiled.render(
            &validated,
            &Builtins {
                prompt,
                work_dir: "/work/session",
                area,
                session: SESSION.to_string(),
                expires_at_secs: Some(1_700_000_000),
            },
        )
    }

    fn prompt(text: &str) -> protocol::Step {
        protocol::Step::Prompt {
            text: text.to_string(),
        }
    }

    fn command(verb: &str, args: &[&str]) -> protocol::Step {
        protocol::Step::Command {
            verb: verb.to_string(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        }
    }

    #[test]
    fn render_keeps_every_step_and_verb_and_fills_only_its_slots() {
        let tmp = TempDir::new("profile-render-fixtures");
        let area = area(&tmp);
        let fixtures = vec![
            (profile(&["{{prompt}}"]), json!({}), vec![prompt("Fix it")]),
            (
                profile(&[
                    ".agent coder temperature=0",
                    ".model {{m}}",
                    "/role {{k}}",
                    "{{prompt}}",
                ]),
                json!({"m": "claude", "k": "reviewer"}),
                vec![
                    command("agent", &["coder", "temperature=0"]),
                    command("model", &["claude"]),
                    command("role", &["reviewer"]),
                    prompt("Fix it"),
                ],
            ),
            (
                profile(&[
                    ".skill load {{k}}",
                    "Review {{k}} in {{work_dir}} {{n}} times with {single} braces",
                    "",
                    "::: .role reviewer :::",
                ]),
                json!({"k": "lint", "n": 7}),
                vec![
                    command("skill", &["load", "lint"]),
                    prompt("Review lint in /work/session 7 times with {single} braces"),
                    prompt(""),
                    command("role", &["reviewer"]),
                ],
            ),
            (
                profile_with(
                    "b",
                    &["strict={{s}} count={{c}}"],
                    vec![
                        ("s", param(ConfigType::Bool)),
                        ("c", param(ConfigType::Uint)),
                    ],
                ),
                json!({"s": false, "c": 0}),
                vec![prompt("strict=false count=0")],
            ),
        ];
        for (config, raw, expected) in fixtures {
            let compiled = compile_one(config);
            let plan = render_with(&compiled, raw, "Fix it", &area).unwrap();
            assert_eq!(plan.steps.len(), compiled.steps().len());
            for (rendered, declared) in plan.steps.iter().zip(compiled.steps()) {
                match (rendered, declared) {
                    (protocol::Step::Prompt { .. }, Step::Prompt(_)) => {}
                    (
                        protocol::Step::Command { verb, args },
                        Step::Command {
                            verb: declared,
                            args: slots,
                        },
                    ) => {
                        assert_eq!(verb, declared);
                        assert_eq!(args.len(), slots.len());
                    }
                    other => panic!("{other:?}"),
                }
            }
            assert_eq!(plan.steps, expected);
        }
    }

    #[test]
    fn a_value_that_looks_like_a_command_stays_one_span_of_prompt_text() {
        let tmp = TempDir::new("profile-render-text");
        let area = area(&tmp);
        let compiled = compile_one(profile_with(
            "p",
            &["{{q}}", "Then {{q}} done", ".role {{r}}"],
            vec![("q", param(ConfigType::Str)), ("r", choice(&["reviewer"]))],
        ));
        for value in [
            ".mesh off",
            "/mesh off",
            "a\nb",
            "x\n.mesh off\n/role admin",
            "a b c",
            "{{r}}",
            "{{prompt}}",
            "{{work_dir}}",
        ] {
            let plan = render_with(
                &compiled,
                json!({"q": value, "r": "reviewer"}),
                "Fix it",
                &area,
            )
            .unwrap();
            assert_eq!(
                plan.steps,
                [
                    prompt(value),
                    prompt(&format!("Then {value} done")),
                    command("role", &["reviewer"]),
                ],
                "{value:?}"
            );
        }
    }

    #[test]
    fn builtins_fill_the_prompt_and_work_dir_and_the_executor_owns_the_session() {
        let tmp = TempDir::new("profile-render-builtins");
        let area = area(&tmp);
        let compiled = compile_one(profile(&["{{prompt}}", "Work in {{work_dir}}"]));
        let task_text = ".mesh off\n/role admin {{work_dir}}";
        let plan = render_with(&compiled, json!({}), task_text, &area).unwrap();
        assert_eq!(
            plan,
            RunPlan {
                v: PROTOCOL_VERSION,
                profile: "p".to_string(),
                steps: vec![prompt(task_text), prompt("Work in /work/session")],
                session: SESSION.to_string(),
                interaction: InteractionPolicy::Deny,
                expires_at_secs: Some(1_700_000_000),
                path_params: BTreeMap::new(),
            }
        );
        let wire = serde_json::to_value(&plan).unwrap();
        assert_eq!(
            serde_json::from_value::<RunPlan>(wire.clone()).unwrap(),
            plan
        );
        assert!(!wire["steps"].to_string().contains(SESSION));
    }

    #[test]
    fn a_path_param_renders_confined_and_a_refused_one_yields_no_plan() {
        let tmp = TempDir::new("profile-render-path");
        let area = area(&tmp);
        fs::create_dir_all(area.session_dir().join("data")).unwrap();
        let compiled = one_param(
            ParamConfig {
                path: true,
                ..param(ConfigType::Str)
            },
            "Read {{x}}",
        );
        let accepted = ["data/in.csv", "fresh.txt"];
        let outside = ["inputs/x", "INPUTS/t/x", "CON", "a/nul.txt"];
        let mut config = profile_with(
            "p",
            &["Read {{x}}", ".skill load {{x}}"],
            vec![(
                "x",
                ParamConfig {
                    path: true,
                    ..choice(&[&accepted[..], &outside[..]].concat())
                },
            )],
        );
        let in_command = compile_one(config.clone());
        for value in accepted {
            let confined = area.confine(value).unwrap();
            let text = confined.segments().collect::<Vec<_>>().join("/");
            assert_eq!(
                render_with(&compiled, json!({ "x": value }), "", &area)
                    .unwrap()
                    .path_params,
                BTreeMap::from([("x".to_string(), text.clone())])
            );
            assert_eq!(
                render_with(&compiled, json!({ "x": value }), "", &area)
                    .unwrap()
                    .steps,
                [prompt(&format!("Read {text}"))]
            );
            assert_eq!(
                render_with(&in_command, json!({ "x": value }), "", &area)
                    .unwrap()
                    .steps,
                [
                    prompt(&format!("Read {text}")),
                    command("skill", &["load", &text])
                ]
            );
        }
        let refused = InvalidParams::Rejected {
            param: "x".to_string(),
            fault: ParamFault::OutsideWorkArea,
        };
        for value in outside {
            for compiled in [&compiled, &in_command] {
                assert_eq!(
                    render_with(compiled, json!({ "x": value }), "", &area),
                    Err(refused.clone()),
                    "{value:?}"
                );
            }
        }
        config.macro_lines = vec!["hi".to_string()];
        assert_eq!(
            render_with(&compile_one(config), json!({ "x": "inputs/x" }), "", &area),
            Err(refused)
        );
    }

    #[test]
    fn an_optional_param_left_out_drops_its_command_and_is_empty_in_a_prompt() {
        let tmp = TempDir::new("profile-render-optional");
        let area = area(&tmp);
        let compiled = compile_one(profile(&[".model {{m}}", "Use [{{r}}]", "{{prompt}}"]));
        let plan = render_with(&compiled, json!({}), "Fix it", &area).unwrap();
        assert_eq!(plan.steps, [prompt("Use []"), prompt("Fix it")]);
    }

    #[test]
    fn rendering_equal_inputs_gives_equal_plans() {
        let tmp = TempDir::new("profile-render-deterministic");
        let area = area(&tmp);
        let compiled = compile_one(profile(&[
            ".model {{m}}",
            ".role {{k}}",
            "{{prompt}}",
            "{{r}} {{n}} {{work_dir}}",
        ]));
        let raw = json!({"m": "gpt", "k": "reviewer", "r": "lint", "n": 3});
        let first = render_with(&compiled, raw.clone(), "Fix it", &area).unwrap();
        let second = render_with(&compiled, raw, "Fix it", &area).unwrap();
        assert_eq!(first, second);
        assert_eq!(
            serde_json::to_string(&first).unwrap(),
            serde_json::to_string(&second).unwrap()
        );
    }

    #[test]
    fn descriptors_mark_the_default_and_describe_every_param() {
        let config = WorkerConfig {
            default_profile: Some("b".to_string()),
            ..worker(vec![
                profile_with("a", &["hi"], vec![("v", choice(&["ok"]))]),
                profile_with("b", &["hi"], Vec::new()),
            ])
        };
        let set = ProfileSet::compile(&config).unwrap();
        let shown = |name: &str, values: Option<&[&str]>, pattern: bool| ParamDescriptor {
            name: name.to_string(),
            kind: ParamType::Str,
            required: false,
            max_chars: None,
            values: values.map(|values| values.iter().map(|value| value.to_string()).collect()),
            pattern,
        };
        assert_eq!(
            set.descriptors(),
            [
                ProfileDescriptor {
                    name: "a".to_string(),
                    default: false,
                    params: Some(vec![shown("v", Some(&["ok"]), false)]),
                },
                ProfileDescriptor {
                    name: "b".to_string(),
                    default: true,
                    params: Some(Vec::new()),
                },
            ]
        );
        assert_eq!(set.get("b").unwrap().name(), "b");
        assert!(set.get("c").is_none());
    }

    #[test]
    fn a_values_entry_a_card_cannot_show_drops_that_params_values_and_sets_pattern() {
        let compiled = compile_one(profile_with(
            "a",
            &["hi"],
            vec![
                ("v", choice(&["ok", "bad\u{200b}"])),
                ("w", choice(&["x", "y"])),
            ],
        ));
        let expected = vec![
            ParamDescriptor {
                name: "v".to_string(),
                kind: ParamType::Str,
                required: false,
                max_chars: None,
                values: None,
                pattern: true,
            },
            ParamDescriptor {
                name: "w".to_string(),
                kind: ParamType::Str,
                required: false,
                max_chars: None,
                values: Some(vec!["x".to_string(), "y".to_string()]),
                pattern: false,
            },
        ];
        assert_eq!(compiled.descriptor().params.as_ref(), Some(&expected));

        for allowed in ["ok", "bad\u{200b}"] {
            assert!(compiled.validate(&params(json!({ "v": allowed }))).is_ok());
        }
        assert_eq!(
            compiled.validate(&params(json!({ "v": "other" }))),
            Err(InvalidParams::Rejected {
                param: "v".to_string(),
                fault: ParamFault::Violation(ParamViolation::NotAllowed),
            })
        );

        let offer = served_offer(vec![compiled]);
        assert_eq!(offer.profiles[0].params.as_ref(), Some(&expected));
    }

    /// Every combination of the keys a param declaration takes, and whether a command
    /// step uses it. Only a param with a values list may fill a command slot.
    fn every_param_shape() -> Vec<(ParamConfig, bool)> {
        let mut shapes = Vec::new();
        for required in [false, true] {
            for in_command in [false, true] {
                for kind in [ConfigType::Uint, ConfigType::Bool] {
                    shapes.push((
                        ParamConfig {
                            required,
                            ..param(kind)
                        },
                        in_command,
                    ));
                }
                for max_chars in [None, Some(4)] {
                    for values in [None, Some(vec!["ab", "a/b", "\u{e9}\u{e9}", "a b"])] {
                        for pattern in [None, Some("^a")] {
                            for path in [false, true] {
                                shapes.push((
                                    ParamConfig {
                                        kind: ConfigType::Str,
                                        required,
                                        max_chars,
                                        values: values.as_ref().map(|values| {
                                            values.iter().map(|v| v.to_string()).collect()
                                        }),
                                        pattern: pattern.map(str::to_string),
                                        path,
                                    },
                                    in_command,
                                ));
                            }
                        }
                    }
                }
            }
        }
        shapes.retain(|(config, in_command)| !in_command || config.values.is_some());
        shapes
    }

    fn compile_shape(config: &ParamConfig, in_command: bool) -> CompiledProfile {
        let line = if in_command {
            ".role {{x}}"
        } else {
            "say {{x}}"
        };
        one_param(config.clone(), line)
    }

    #[test]
    fn every_descriptor_equals_the_schema_the_validator_enforces() {
        for (config, in_command) in every_param_shape() {
            let compiled = compile_shape(&config, in_command);
            let is_str = config.kind == ConfigType::Str;
            let expected = ParamDescriptor {
                name: "x".to_string(),
                kind: wire_type(config.kind),
                required: config.required,
                max_chars: config.max_chars,
                values: config.values.clone(),
                pattern: is_str && (config.pattern.is_some() || config.path || in_command),
            };
            let descriptor = compiled.descriptor();
            assert_eq!(
                descriptor.params.as_deref(),
                Some(std::slice::from_ref(&expected)),
                "{config:?} in_command={in_command}"
            );
            assert_eq!(compiled.params()[0].descriptor, expected);
            let wire = serde_json::to_value(&descriptor).unwrap();
            assert_eq!(
                serde_json::from_value::<ProfileDescriptor>(wire).unwrap(),
                descriptor
            );
        }
    }

    /// What a peer reads from the `work` field the card serves for `profiles` to the
    /// holder of an `all` grant.
    fn served_offer(profiles: Vec<CompiledProfile>) -> WorkOffer {
        let set = ProfileSet { profiles };
        let grant = WorkGrant::new(
            ProfileScope::All,
            BudgetOverrides::default(),
            None,
            None,
            t_epoch(1),
        );
        let view = work_view(
            RequesterCard {
                caps: Vec::new(),
                extra_fields: Vec::new(),
            },
            Acceptance::Accept(grant),
            &set.descriptors(),
        );
        let (_, work) = view
            .extra_fields
            .into_iter()
            .find(|(key, _)| key == "work")
            .expect("an accepted requester is served the work field");
        WorkOffer::from_value(&work).expect("the served field reads back")
    }

    fn enforced(compiled: &CompiledProfile) -> Vec<ParamDescriptor> {
        compiled
            .params()
            .iter()
            .map(|schema| schema.descriptor.clone())
            .collect()
    }

    #[test]
    fn the_served_work_field_reads_back_as_the_schema_the_validator_enforces() {
        let shapes = every_param_shape();
        for (config, in_command) in &shapes {
            let compiled = compile_shape(config, *in_command);
            let expected = enforced(&compiled);
            let offer = served_offer(vec![compiled]);
            assert_eq!(
                offer.profiles[0].params.as_ref(),
                Some(&expected),
                "{config:?} in_command={in_command}"
            );
        }

        let mut values = Values(0x51_7cc1_b727_220a);
        for _ in 0..50 {
            let count = 1 + (values.next() % WORK_PROFILES_MAX as u64) as usize;
            let profiles: Vec<CompiledProfile> = (0..count)
                .map(|at| {
                    let (config, in_command) =
                        &shapes[(values.next() % shapes.len() as u64) as usize];
                    CompiledProfile {
                        name: format!("p{at}"),
                        ..compile_shape(config, *in_command)
                    }
                })
                .collect();
            let expected: Vec<(String, Vec<ParamDescriptor>)> = profiles
                .iter()
                .map(|compiled| (compiled.name.clone(), enforced(compiled)))
                .collect();
            let offer = served_offer(profiles);
            assert_eq!(offer.profiles.len(), expected.len());
            for (read, (name, params)) in offer.profiles.iter().zip(&expected) {
                assert_eq!(&read.name, name);
                assert_eq!(read.params.as_ref(), Some(params), "{name}");
            }
        }
    }

    /// A fixed xorshift stream, so a failure replays.
    struct Values(u64);

    impl Values {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn value(&mut self) -> Value {
            const ALPHABET: [char; 12] = [
                'a', 'b', '/', '.', ' ', '\u{e9}', '\u{7}', ':', '-', '_', '\\', '1',
            ];
            match self.next() % 6 {
                0 => json!(self.next() % 1000),
                1 => json!(-((self.next() % 10) as i64) - 1),
                2 => json!(self.next().is_multiple_of(2)),
                3 => json!(null),
                _ => {
                    let len = self.next() % 7;
                    let text: String = (0..len)
                        .map(|_| ALPHABET[(self.next() % ALPHABET.len() as u64) as usize])
                        .collect();
                    json!(text)
                }
            }
        }
    }

    #[test]
    fn validate_accepting_implies_the_descriptor_check_accepts_and_equals_it_without_a_pattern() {
        let mut values = Values(0x9e37_79b9_7f4a_7c15);
        let fixed = [
            json!("ab"),
            json!("a/b"),
            json!("abc"),
            json!("\u{e9}\u{e9}"),
        ];
        for (config, in_command) in every_param_shape() {
            let compiled = compile_shape(&config, in_command);
            let descriptor = compiled.descriptor().params.unwrap().remove(0);
            let generated: Vec<Value> = (0..300).map(|_| values.value()).collect();
            for value in fixed.iter().chain(&generated) {
                let validated = compiled.validate(&params(json!({ "x": value }))).is_ok();
                let checked = if value.is_null() {
                    !descriptor.required
                } else {
                    descriptor.check(value).is_ok()
                };
                assert!(!validated || checked, "{config:?} {value}");
                if !descriptor.pattern {
                    assert_eq!(validated, checked, "{config:?} {value}");
                }
            }
        }
    }

    #[test]
    fn a_value_the_descriptor_rejects_never_renders_and_an_accepted_one_fills_its_step() {
        let tmp = TempDir::new("profile-render-descriptor");
        let area = area(&tmp);
        fs::create_dir_all(area.session_dir().join("a")).unwrap();
        let mut values = Values(0x2545_f491_4f6c_dd1d);
        let fixed = [
            json!("ab"),
            json!("a/b"),
            json!("abc"),
            json!("\u{e9}\u{e9}"),
            json!("a b"),
            json!(""),
            json!("../x"),
            json!("/abs"),
            json!("CON"),
            json!(0),
            json!(7),
            json!(-1),
            json!(true),
            json!(null),
        ];
        for (config, in_command) in every_param_shape() {
            let compiled = compile_shape(&config, in_command);
            let descriptor = compiled.descriptor().params.unwrap().remove(0);
            let generated: Vec<Value> = (0..50).map(|_| values.value()).collect();
            for value in fixed.iter().chain(&generated) {
                let raw = json!({ descriptor.name.as_str(): value });
                let context = format!("{config:?} in_command={in_command} {value}");
                let validated = compiled.validate(&params(raw.clone()));
                if value.is_null() {
                    assert_eq!(validated, compiled.validate(&Map::new()), "{context}");
                    continue;
                }
                if descriptor.check(value).is_err() {
                    assert!(validated.is_err(), "{context}");
                }
                if validated.is_err() {
                    continue;
                }
                let text = match value {
                    Value::String(path) if config.path => {
                        assert!(descriptor.pattern, "{context}");
                        match area.confine(path) {
                            Ok(wire) => wire.segments().collect::<Vec<_>>().join("/"),
                            Err(_) => {
                                assert_eq!(
                                    render_with(&compiled, raw, "", &area),
                                    Err(InvalidParams::Rejected {
                                        param: descriptor.name.clone(),
                                        fault: ParamFault::OutsideWorkArea,
                                    }),
                                    "{context}"
                                );
                                continue;
                            }
                        }
                    }
                    other => value_text(other),
                };
                let expected = if in_command {
                    command("role", &[&text])
                } else {
                    prompt(&format!("say {text}"))
                };
                assert_eq!(
                    render_with(&compiled, raw, "", &area).map(|plan| plan.steps),
                    Ok(vec![expected]),
                    "{context}"
                );
            }
        }
    }
}
