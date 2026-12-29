//! Edits to the `mesh.worker:` block: each op plans a new `WorkerConfig` in memory and
//! refuses it unless it compiles, and [`write`] writes a plan to `config.yaml` and
//! returns the worker settings the caller hands to the running session. Nothing here
//! prints; callers render plans and errors.

use super::card::{WorkCardPreview, card_preview};
use super::fields::ProfileDescriptor;
use super::profile::{CompiledProfile, ProfileError, ProfileSet};
use crate::config::Config;
use crate::config::mesh_block;
use crate::config::mesh_config::{ProfileConfig, WorkerConfig};

use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

const PROFILES_FIELD: &str = "profiles";
const PARAMS_FIELD: &str = "params";

/// A planned `mesh.worker` edit whose `after` compiles.
#[derive(Debug, Clone)]
pub(crate) struct EditPlan {
    pub before: WorkerConfig,
    pub after: WorkerConfig,
    /// `before` and `after` as YAML, line by line.
    pub diff: Vec<DiffLine>,
    /// The profile the op added or changed, as compiled; `None` when it changed none.
    pub written_profile: Option<CompiledProfile>,
    /// The card `work` map the compiled `after` would offer.
    pub card_preview: WorkCardPreview,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DiffLine {
    Kept(String),
    Removed(String),
    Added(String),
}

/// The `mesh.worker` scalars [`set_worker_key`] sets. `default_profile` is set through
/// [`set_default_profile`], which checks the name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkerKey {
    Enabled,
    WorkRoot,
    MaxQueuedPerIdentity,
    QueueMax,
    MaxTokensPerDay,
    MaxCostUsdPerDay,
    RunTimeoutSecs,
    ArtifactRetentionDays,
    ArtifactGrantUses,
    SessionTtlDays,
}

impl WorkerKey {
    pub(crate) const ALL: [Self; 10] = [
        Self::Enabled,
        Self::WorkRoot,
        Self::MaxQueuedPerIdentity,
        Self::QueueMax,
        Self::MaxTokensPerDay,
        Self::MaxCostUsdPerDay,
        Self::RunTimeoutSecs,
        Self::ArtifactRetentionDays,
        Self::ArtifactGrantUses,
        Self::SessionTtlDays,
    ];

    /// The key as written under `mesh.worker:`.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::WorkRoot => "work_root",
            Self::MaxQueuedPerIdentity => "max_queued_per_identity",
            Self::QueueMax => "queue_max",
            Self::MaxTokensPerDay => "max_tokens_per_day",
            Self::MaxCostUsdPerDay => "max_cost_usd_per_day",
            Self::RunTimeoutSecs => "run_timeout_secs",
            Self::ArtifactRetentionDays => "artifact_retention_days",
            Self::ArtifactGrantUses => "artifact_grant_uses",
            Self::SessionTtlDays => "session_ttl_days",
        }
    }

    fn takes(self) -> &'static str {
        match self {
            Self::Enabled => "true or false",
            Self::WorkRoot => "a directory path",
            Self::MaxQueuedPerIdentity | Self::QueueMax | Self::ArtifactGrantUses => {
                "a whole number up to 4294967295"
            }
            Self::MaxTokensPerDay
            | Self::RunTimeoutSecs
            | Self::ArtifactRetentionDays
            | Self::SessionTtlDays => "a whole number",
            Self::MaxCostUsdPerDay => "an amount of US dollars",
        }
    }
}

impl fmt::Display for WorkerKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Why an op was refused; nothing is planned or written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum EditError {
    /// The edited `mesh.worker` does not compile.
    Invalid(Vec<ProfileError>),
    UnknownProfile {
        name: String,
    },
    DuplicateProfile {
        name: String,
    },
    /// Work grants still name the profile a remove or rename would take away.
    ProfileInUse {
        profile: String,
        grants: Vec<String>,
    },
    InvalidValue {
        key: WorkerKey,
        value: String,
    },
    Unwritable {
        reason: String,
    },
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(errors) => {
                f.write_str("the edit would leave mesh.worker invalid:")?;
                for error in errors {
                    write!(f, "\n  {error}")?;
                }
                Ok(())
            }
            Self::UnknownProfile { name } => write!(
                f,
                "mesh.worker.profiles has no profile named '{name}'; list the profiles for the names in use"
            ),
            Self::DuplicateProfile { name } => write!(
                f,
                "mesh.worker.profiles already has a profile named '{name}'; pick another name or replace that profile"
            ),
            Self::ProfileInUse { profile, grants } => write!(
                f,
                "profile '{profile}' is named by the work grants of {}; take it out of those grants first",
                grants.join(", ")
            ),
            Self::InvalidValue { key, value } => write!(
                f,
                "'{value}' is not a valid mesh.worker.{key}; it takes {}",
                key.takes()
            ),
            Self::Unwritable { reason } => {
                write!(f, "mesh.worker cannot be written as YAML: {reason}")
            }
        }
    }
}

impl Error for EditError {}

/// The profiles `current` declares, as a card would describe them.
pub(crate) fn list(current: &WorkerConfig) -> Result<Vec<ProfileDescriptor>, EditError> {
    let set = ProfileSet::compile(current).map_err(EditError::Invalid)?;
    Ok(set.descriptors())
}

/// Appends `profile`, whose name must be new.
pub(crate) fn add(current: &WorkerConfig, profile: ProfileConfig) -> Result<EditPlan, EditError> {
    if position(current, &profile.name).is_some() {
        return Err(EditError::DuplicateProfile { name: profile.name });
    }
    let name = profile.name.clone();
    let mut after = current.clone();
    after.profiles.push(profile);
    plan(current, after, Some(&name))
}

/// Puts `profile` in place of the profile of the same name.
pub(crate) fn replace(
    current: &WorkerConfig,
    profile: ProfileConfig,
) -> Result<EditPlan, EditError> {
    let at = existing(current, &profile.name)?;
    let name = profile.name.clone();
    let mut after = current.clone();
    after.profiles[at] = profile;
    plan(current, after, Some(&name))
}

/// Renames profile `from` to `to`, carrying `default_profile` along. `grants` pairs each
/// work grant with the profiles it names.
pub(crate) fn rename(
    current: &WorkerConfig,
    from: &str,
    to: &str,
    grants: &[(String, Vec<String>)],
) -> Result<EditPlan, EditError> {
    let at = existing(current, from)?;
    if from != to {
        if position(current, to).is_some() {
            return Err(EditError::DuplicateProfile {
                name: to.to_string(),
            });
        }
        refuse_in_use(from, grants)?;
    }
    let mut after = current.clone();
    after.profiles[at].name = to.to_string();
    if after.default_profile.as_deref() == Some(from) {
        after.default_profile = Some(to.to_string());
    }
    plan(current, after, Some(to))
}

/// Removes profile `name`. A `default_profile` naming it is left for the compile to
/// refuse, so the owner picks the new default.
pub(crate) fn remove(
    current: &WorkerConfig,
    name: &str,
    grants: &[(String, Vec<String>)],
) -> Result<EditPlan, EditError> {
    let at = existing(current, name)?;
    refuse_in_use(name, grants)?;
    let mut after = current.clone();
    after.profiles.remove(at);
    plan(current, after, None)
}

/// Copies profile `from` as `to`, right after it.
pub(crate) fn duplicate(
    current: &WorkerConfig,
    from: &str,
    to: &str,
) -> Result<EditPlan, EditError> {
    let at = existing(current, from)?;
    if position(current, to).is_some() {
        return Err(EditError::DuplicateProfile {
            name: to.to_string(),
        });
    }
    let mut after = current.clone();
    let mut copy = after.profiles[at].clone();
    copy.name = to.to_string();
    after.profiles.insert(at + 1, copy);
    plan(current, after, Some(to))
}

pub(crate) fn set_default_profile(
    current: &WorkerConfig,
    name: Option<&str>,
) -> Result<EditPlan, EditError> {
    if let Some(name) = name {
        existing(current, name)?;
    }
    let mut after = current.clone();
    after.default_profile = name.map(str::to_string);
    plan(current, after, None)
}

/// Sets `key` to `value` as written on a command line; `None` puts back its default.
pub(crate) fn set_worker_key(
    current: &WorkerConfig,
    key: WorkerKey,
    value: Option<&str>,
) -> Result<EditPlan, EditError> {
    let mut after = current.clone();
    assign(&mut after, key, value)?;
    plan(current, after, None)
}

/// Writes `plan` to the config file at `path`, whose text was read as `original` and
/// must still hold `plan.before`. Returns the `mesh.worker` the new file loads with.
pub(crate) fn write(path: &Path, original: &str, plan: &EditPlan) -> Result<WorkerConfig> {
    if Config::load_from_str(original)?.mesh.worker != plan.before {
        bail!(
            "mesh.worker in config.yaml is not the one this edit was planned from; plan the edit again"
        );
    }
    let block = written_block(&plan.after, original)?;
    if serde_json::from_value::<WorkerConfig>(block.clone())? != plan.after {
        bail!("the mesh.worker block to write does not read back as the planned edit");
    }
    mesh_block::write_worker(path, original, &block)
}

/// Adding a `WorkerConfig` field fails to compile here until it is given a `WorkerKey`
/// or named as set elsewhere.
fn assign(worker: &mut WorkerConfig, key: WorkerKey, value: Option<&str>) -> Result<(), EditError> {
    let defaults = WorkerConfig::default();
    let WorkerConfig {
        enabled,
        work_root,
        max_queued_per_identity,
        queue_max,
        max_tokens_per_day,
        max_cost_usd_per_day,
        run_timeout_secs,
        artifact_retention_days,
        artifact_grant_uses,
        session_ttl_days,
        default_profile: _,
        profiles: _,
    } = worker;
    match key {
        WorkerKey::Enabled => *enabled = parsed(key, value, defaults.enabled)?,
        WorkerKey::WorkRoot => {
            *work_root = match value {
                None => None,
                Some(text) if text.trim().is_empty() => return Err(invalid(key, text)),
                Some(text) => Some(PathBuf::from(text)),
            }
        }
        WorkerKey::MaxQueuedPerIdentity => {
            *max_queued_per_identity = parsed(key, value, defaults.max_queued_per_identity)?;
        }
        WorkerKey::QueueMax => *queue_max = parsed(key, value, defaults.queue_max)?,
        WorkerKey::MaxTokensPerDay => {
            *max_tokens_per_day = parsed(key, value, defaults.max_tokens_per_day)?;
        }
        WorkerKey::MaxCostUsdPerDay => {
            *max_cost_usd_per_day = parsed(key, value, defaults.max_cost_usd_per_day)?;
        }
        WorkerKey::RunTimeoutSecs => {
            *run_timeout_secs = parsed(key, value, defaults.run_timeout_secs)?;
        }
        WorkerKey::ArtifactRetentionDays => {
            *artifact_retention_days = parsed(key, value, defaults.artifact_retention_days)?;
        }
        WorkerKey::ArtifactGrantUses => {
            *artifact_grant_uses = parsed(key, value, defaults.artifact_grant_uses)?;
        }
        WorkerKey::SessionTtlDays => {
            *session_ttl_days = parsed(key, value, defaults.session_ttl_days)?;
        }
    }
    Ok(())
}

fn parsed<T: FromStr>(key: WorkerKey, value: Option<&str>, default: T) -> Result<T, EditError> {
    match value {
        None => Ok(default),
        Some(text) => text.trim().parse().map_err(|_| invalid(key, text)),
    }
}

fn invalid(key: WorkerKey, text: &str) -> EditError {
    EditError::InvalidValue {
        key,
        value: text.to_string(),
    }
}

fn position(worker: &WorkerConfig, name: &str) -> Option<usize> {
    worker
        .profiles
        .iter()
        .position(|profile| profile.name == name)
}

fn existing(worker: &WorkerConfig, name: &str) -> Result<usize, EditError> {
    position(worker, name).ok_or_else(|| EditError::UnknownProfile {
        name: name.to_string(),
    })
}

fn refuse_in_use(profile: &str, grants: &[(String, Vec<String>)]) -> Result<(), EditError> {
    let naming: Vec<String> = grants
        .iter()
        .filter(|(_, profiles)| profiles.iter().any(|name| name == profile))
        .map(|(grant, _)| grant.clone())
        .collect();
    if naming.is_empty() {
        Ok(())
    } else {
        Err(EditError::ProfileInUse {
            profile: profile.to_string(),
            grants: naming,
        })
    }
}

fn plan(
    before: &WorkerConfig,
    after: WorkerConfig,
    written: Option<&str>,
) -> Result<EditPlan, EditError> {
    let set = ProfileSet::compile(&after).map_err(EditError::Invalid)?;
    let diff = line_diff(&as_yaml(before)?, &as_yaml(&after)?);
    Ok(EditPlan {
        before: before.clone(),
        written_profile: written.and_then(|name| set.get(name).cloned()),
        card_preview: card_preview(&set.descriptors()),
        diff,
        after,
    })
}

fn as_yaml(worker: &WorkerConfig) -> Result<String, EditError> {
    serde_yaml::to_string(worker).map_err(|error| EditError::Unwritable {
        reason: error.to_string(),
    })
}

/// The lines of `before` and `after` along a longest common subsequence.
fn line_diff(before: &str, after: &str) -> Vec<DiffLine> {
    let old: Vec<&str> = before.lines().collect();
    let new: Vec<&str> = after.lines().collect();
    let mut common = vec![vec![0usize; new.len() + 1]; old.len() + 1];
    for i in (0..old.len()).rev() {
        for j in (0..new.len()).rev() {
            common[i][j] = if old[i] == new[j] {
                common[i + 1][j + 1] + 1
            } else {
                common[i + 1][j].max(common[i][j + 1])
            };
        }
    }
    let (mut i, mut j) = (0, 0);
    let mut diff = Vec::new();
    while i < old.len() || j < new.len() {
        if i < old.len() && j < new.len() && old[i] == new[j] {
            diff.push(DiffLine::Kept(old[i].to_string()));
            i += 1;
            j += 1;
        } else if j < new.len() && (i == old.len() || common[i][j + 1] >= common[i + 1][j]) {
            diff.push(DiffLine::Added(new[j].to_string()));
            j += 1;
        } else {
            diff.push(DiffLine::Removed(old[i].to_string()));
            i += 1;
        }
    }
    diff
}

/// `worker` as the `mesh.worker:` mapping to write. A worker key at its default is
/// written only when `original` already sets it, and profile and param keys at their
/// serde default are left out, so the block holds what the owner chose.
fn written_block(worker: &WorkerConfig, original: &str) -> Result<Value> {
    let raw: Option<serde_yaml::Value> =
        serde_yaml::from_str(original).context("config.yaml is not valid YAML")?;
    let already_set: Vec<String> = raw
        .as_ref()
        .and_then(|root| root.get(mesh_block::MESH_FIELD))
        .and_then(|mesh| mesh.get(mesh_block::WORKER_FIELD))
        .and_then(serde_yaml::Value::as_mapping)
        .into_iter()
        .flat_map(serde_yaml::Mapping::keys)
        .filter_map(serde_yaml::Value::as_str)
        .map(str::to_string)
        .collect();
    let defaults = serde_json::to_value(WorkerConfig::default())?;
    let mut block = serde_json::to_value(worker)?;
    let Some(entries) = block.as_object_mut() else {
        bail!("mesh.worker did not serialize as a mapping");
    };
    entries.retain(|key, value| {
        !value.is_null() && (already_set.contains(key) || defaults.get(key) != Some(value))
    });
    let profiles = entries
        .get_mut(PROFILES_FIELD)
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object_mut);
    for profile in profiles {
        let params = profile
            .get_mut(PARAMS_FIELD)
            .and_then(Value::as_object_mut)
            .into_iter()
            .flat_map(|params| params.values_mut())
            .filter_map(Value::as_object_mut);
        for param in params {
            param.retain(|key, value| !at_param_default(key, value));
        }
        profile.retain(|key, value| !at_profile_default(key, value));
    }
    Ok(block)
}

/// Mirrors the serde defaults of `ProfileConfig`; [`write`] refuses a block that does
/// not read back as planned, so a drift here fails closed.
fn at_profile_default(key: &str, value: &Value) -> bool {
    match key {
        "params" => value.as_object().is_some_and(serde_json::Map::is_empty),
        "outputs" => value.as_array().is_some_and(Vec::is_empty),
        "restartable" => *value == Value::Bool(false),
        _ => value.is_null(),
    }
}

/// Mirrors the serde defaults of `ParamConfig`, checked the same way.
fn at_param_default(key: &str, value: &Value) -> bool {
    match key {
        "required" | "path" => *value == Value::Bool(false),
        _ => value.is_null(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::mesh_config::{ParamConfig, ParamType, WorkerConfigError};
    use crate::mesh::work::constants::WORK_CARD_MAX_BYTES;
    use crate::utils::temp_file;

    use indexmap::IndexMap;
    use std::fs;

    const BEFORE_WORKER: &str = "\
# coyote settings
model: openai:gpt-4o # the default
save: true
mesh:
  # mesh comment
  enabled: false
  display_name: old # kept as written
  worker:
";

    const WORKER_BODY: &str = "    # worker comment\n    enabled: true\n    queue_max: 16\n    profiles:\n    - name: review\n      macro: [\"Review {{r}}\"]\n      params:\n        r: {type: str}\n";

    const AFTER_WORKER: &str = "\
  # after the worker
  rnsd:
    port: 4242 # the port
# between
clients:
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
# trailing
";

    fn source() -> String {
        format!("{BEFORE_WORKER}{WORKER_BODY}{AFTER_WORKER}")
    }

    fn temp_config(src: &str) -> (PathBuf, PathBuf) {
        let dir = temp_file("-profile-edit-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        fs::write(&path, src).unwrap();
        (dir, path)
    }

    fn loaded(src: &str) -> WorkerConfig {
        Config::load_from_str(src).unwrap().mesh.worker
    }

    fn str_param() -> ParamConfig {
        ParamConfig {
            kind: ParamType::Str,
            required: false,
            max_chars: None,
            values: None,
            pattern: None,
            path: false,
        }
    }

    fn profile(name: &str, lines: &[&str]) -> ProfileConfig {
        ProfileConfig {
            name: name.to_string(),
            macro_lines: lines.iter().map(|line| line.to_string()).collect(),
            params: IndexMap::from([("r".to_string(), str_param())]),
            run_timeout_secs: None,
            outputs: Vec::new(),
            restartable: false,
            has_sandbox_key: false,
        }
    }

    fn worker(names: &[&str]) -> WorkerConfig {
        WorkerConfig {
            profiles: names
                .iter()
                .map(|name| profile(name, &["Review {{r}}"]))
                .collect(),
            ..WorkerConfig::default()
        }
    }

    fn names(worker: &WorkerConfig) -> Vec<&str> {
        worker.profiles.iter().map(|p| p.name.as_str()).collect()
    }

    fn grants() -> Vec<(String, Vec<String>)> {
        vec![
            ("alice".to_string(), vec!["a".to_string(), "b".to_string()]),
            ("bob".to_string(), vec!["c".to_string()]),
            ("carol".to_string(), vec!["b".to_string()]),
        ]
    }

    fn assert_untouched(dir: &Path, path: &Path, src: &str) {
        assert_eq!(fs::read_to_string(path).unwrap(), src);
        assert_eq!(fs::read_dir(dir).unwrap().count(), 1);
    }

    #[test]
    fn list_describes_every_profile() {
        let current = WorkerConfig {
            default_profile: Some("b".to_string()),
            ..worker(&["a", "b"])
        };
        let listed = list(&current).unwrap();
        let described: Vec<(&str, bool)> = listed
            .iter()
            .map(|descriptor| (descriptor.name.as_str(), descriptor.default))
            .collect();
        assert_eq!(described, [("a", false), ("b", true)]);
    }

    #[test]
    fn add_appends_the_profile_and_previews_the_card() {
        let current = worker(&["a"]);
        let plan = add(&current, profile("b", &["Fix {{r}}"])).unwrap();

        assert_eq!(plan.before, current);
        assert_eq!(names(&plan.after), ["a", "b"]);
        assert_eq!(plan.written_profile.unwrap().name(), "b");
        assert!(plan.card_preview.work.is_some());
        assert!(
            plan.diff
                .contains(&DiffLine::Added("- name: b".to_string()))
        );
        assert!(
            !plan
                .diff
                .iter()
                .any(|line| matches!(line, DiffLine::Removed(_)))
        );
    }

    #[test]
    fn add_refuses_a_name_in_use() {
        let err = add(&worker(&["a"]), profile("a", &["hi"])).unwrap_err();
        assert_eq!(
            err,
            EditError::DuplicateProfile {
                name: "a".to_string()
            }
        );
    }

    #[test]
    fn replace_puts_the_profile_in_place() {
        let plan = replace(&worker(&["a", "b"]), profile("a", &["Fix {{r}}"])).unwrap();
        assert_eq!(names(&plan.after), ["a", "b"]);
        assert_eq!(plan.after.profiles[0].macro_lines, ["Fix {{r}}"]);
        assert_eq!(plan.written_profile.unwrap().name(), "a");
        assert!(
            plan.diff
                .contains(&DiffLine::Removed("  - Review {{r}}".to_string()))
        );

        let err = replace(&worker(&["a"]), profile("z", &["hi"])).unwrap_err();
        assert_eq!(
            err,
            EditError::UnknownProfile {
                name: "z".to_string()
            }
        );
    }

    #[test]
    fn rename_carries_the_default_along() {
        let current = WorkerConfig {
            default_profile: Some("a".to_string()),
            ..worker(&["a", "b"])
        };
        let plan = rename(&current, "a", "z", &grants()[1..2]).unwrap();
        assert_eq!(names(&plan.after), ["z", "b"]);
        assert_eq!(plan.after.default_profile.as_deref(), Some("z"));
        assert_eq!(plan.written_profile.unwrap().name(), "z");

        let err = rename(&current, "a", "b", &[]).unwrap_err();
        assert_eq!(
            err,
            EditError::DuplicateProfile {
                name: "b".to_string()
            }
        );
    }

    #[test]
    fn remove_drops_the_profile() {
        let plan = remove(&worker(&["a", "b", "c"]), "b", &grants()[1..2]).unwrap();
        assert_eq!(names(&plan.after), ["a", "c"]);
        assert!(plan.written_profile.is_none());
    }

    #[test]
    fn duplicate_copies_the_profile_after_it() {
        let plan = duplicate(&worker(&["a", "b"]), "a", "a2").unwrap();
        assert_eq!(names(&plan.after), ["a", "a2", "b"]);
        assert_eq!(plan.after.profiles[1].macro_lines, ["Review {{r}}"]);
        assert_eq!(plan.written_profile.unwrap().name(), "a2");
    }

    #[test]
    fn set_default_profile_sets_and_clears_it() {
        let plan = set_default_profile(&worker(&["a"]), Some("a")).unwrap();
        assert_eq!(plan.after.default_profile.as_deref(), Some("a"));
        assert!(plan.card_preview.work.is_some());

        let cleared = set_default_profile(&plan.after, None).unwrap();
        assert_eq!(cleared.after.default_profile, None);

        let err = set_default_profile(&worker(&["a"]), Some("z")).unwrap_err();
        assert_eq!(
            err,
            EditError::UnknownProfile {
                name: "z".to_string()
            }
        );
    }

    #[test]
    fn worker_key_names_every_worker_config_scalar() {
        let Value::Object(fields) = serde_json::to_value(WorkerConfig::default()).unwrap() else {
            panic!("WorkerConfig serializes as a map");
        };
        let scalars: Vec<&str> = fields
            .keys()
            .map(String::as_str)
            .filter(|key| !["default_profile", "profiles"].contains(key))
            .collect();
        let keys: Vec<&str> = WorkerKey::ALL.iter().map(|key| key.name()).collect();
        assert_eq!(keys, scalars);
        assert_eq!(
            keys,
            [
                "enabled",
                "work_root",
                "max_queued_per_identity",
                "queue_max",
                "max_tokens_per_day",
                "max_cost_usd_per_day",
                "run_timeout_secs",
                "artifact_retention_days",
                "artifact_grant_uses",
                "session_ttl_days",
            ]
        );
        assert!(!keys.contains(&"max_concurrent"));
    }

    #[test]
    fn set_worker_key_sets_and_resets_every_scalar() {
        let current = WorkerConfig::default();
        for (key, text) in [
            (WorkerKey::Enabled, "true"),
            (WorkerKey::WorkRoot, "/srv/work"),
            (WorkerKey::MaxQueuedPerIdentity, "7"),
            (WorkerKey::QueueMax, "9"),
            (WorkerKey::MaxTokensPerDay, "1000"),
            (WorkerKey::MaxCostUsdPerDay, "2.5"),
            (WorkerKey::RunTimeoutSecs, "60"),
            (WorkerKey::ArtifactRetentionDays, "3"),
            (WorkerKey::ArtifactGrantUses, "5"),
            (WorkerKey::SessionTtlDays, "4"),
        ] {
            let plan = set_worker_key(&current, key, Some(text)).unwrap();
            let Value::Object(after) = serde_json::to_value(&plan.after).unwrap() else {
                panic!("WorkerConfig serializes as a map");
            };
            let written = match &after[key.name()] {
                Value::String(text) => text.clone(),
                other => other.to_string(),
            };
            assert_eq!(written, text, "{key}");

            let reset = set_worker_key(&plan.after, key, None).unwrap();
            assert_eq!(reset.after, current, "{key}");
        }
    }

    #[test]
    fn set_worker_key_refuses_a_value_of_the_wrong_kind() {
        let current = WorkerConfig::default();
        for (key, text) in [
            (WorkerKey::Enabled, "yes"),
            (WorkerKey::WorkRoot, " "),
            (WorkerKey::QueueMax, "-1"),
            (WorkerKey::RunTimeoutSecs, "1.5"),
            (WorkerKey::MaxCostUsdPerDay, "free"),
        ] {
            let err = set_worker_key(&current, key, Some(text)).unwrap_err();
            assert_eq!(
                err,
                EditError::InvalidValue {
                    key,
                    value: text.to_string()
                }
            );
        }
        let err = set_worker_key(&current, WorkerKey::QueueMax, Some("x")).unwrap_err();
        assert_eq!(
            err.to_string(),
            "'x' is not a valid mesh.worker.queue_max; it takes a whole number up to 4294967295"
        );
    }

    #[test]
    fn an_op_leaving_an_invalid_config_returns_the_compile_errors_and_writes_nothing() {
        let src = source();
        let (dir, path) = temp_config(&src);
        let current = loaded(&src);

        let shell = add(&current, profile("sh", &["!ls"])).unwrap_err();
        let EditError::Invalid(errors) = &shell else {
            panic!("expected compile errors, got {shell:?}");
        };
        assert_eq!(
            errors,
            &ProfileSet::compile(&add_unchecked(&current, profile("sh", &["!ls"]))).unwrap_err()
        );

        let with_default = set_default_profile(&current, Some("review")).unwrap();
        let err = remove(&with_default.after, "review", &[]).unwrap_err();
        assert_eq!(
            err,
            EditError::Invalid(vec![ProfileError::UnknownDefaultProfile {
                name: "review".to_string()
            }])
        );

        let err = set_worker_key(&current, WorkerKey::MaxCostUsdPerDay, Some("-1")).unwrap_err();
        assert!(matches!(err, EditError::Invalid(_)), "{err:?}");

        assert_untouched(&dir, &path, &src);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn add_unchecked(current: &WorkerConfig, profile: ProfileConfig) -> WorkerConfig {
        let mut after = current.clone();
        after.profiles.push(profile);
        after
    }

    #[test]
    fn a_profile_named_by_grants_is_neither_removed_nor_renamed() {
        let src = source().replace("name: review", "name: b");
        let (dir, path) = temp_config(&src);
        let current = loaded(&src);
        let expected = EditError::ProfileInUse {
            profile: "b".to_string(),
            grants: vec!["alice".to_string(), "carol".to_string()],
        };

        assert_eq!(remove(&current, "b", &grants()).unwrap_err(), expected);
        assert_eq!(rename(&current, "b", "z", &grants()).unwrap_err(), expected);
        assert_eq!(
            expected.to_string(),
            "profile 'b' is named by the work grants of alice, carol; take it out of those grants first"
        );

        assert_untouched(&dir, &path, &src);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_changes_only_the_worker_block() {
        let src = source();
        let (dir, path) = temp_config(&src);
        let plan = add(&loaded(&src), profile("fix", &["Fix {{r}}"])).unwrap();

        write(&path, &src, &plan).unwrap();

        let edited = fs::read_to_string(&path).unwrap();
        let body = edited
            .strip_prefix(BEFORE_WORKER)
            .and_then(|rest| rest.strip_suffix(AFTER_WORKER))
            .unwrap_or_else(|| panic!("text outside mesh.worker changed:\n{edited}"));
        assert_eq!(
            body,
            "    # worker comment\n    enabled: true\n    queue_max: 16\n    profiles:\n    - name: review\n      macro:\n      - Review {{r}}\n      params:\n        r:\n          type: str\n    - name: fix\n      macro:\n      - Fix {{r}}\n      params:\n        r:\n          type: str\n"
        );
        assert_eq!(loaded(&edited), plan.after);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_keeps_every_profile_key_the_owner_set() {
        let src = "mesh:\n  worker:\n    enabled: false\n";
        let (dir, path) = temp_config(src);
        let full = ProfileConfig {
            params: IndexMap::from([(
                "r".to_string(),
                ParamConfig {
                    required: true,
                    max_chars: Some(9),
                    values: Some(vec!["x".to_string()]),
                    pattern: Some("^x$".to_string()),
                    path: true,
                    ..str_param()
                },
            )]),
            run_timeout_secs: Some(5),
            outputs: vec!["*.md".to_string()],
            restartable: true,
            ..profile("full", &["Review {{r}}"])
        };
        let plan = add(&loaded(src), full).unwrap();

        write(&path, src, &plan).unwrap();

        let edited = fs::read_to_string(&path).unwrap();
        assert_eq!(loaded(&edited), plan.after);
        assert!(
            edited.starts_with("mesh:\n  worker:\n    enabled: false\n"),
            "{edited}"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_config_with_a_sandbox_key_refuses_every_edit_naming_the_profile() {
        let current = loaded(
            "mesh:\n  worker:\n    profiles:\n    - name: review\n      sandbox: false\n      macro: [\"Review {{r}}\"]\n      params:\n        r: {type: str}\n",
        );
        let refused =
            EditError::Invalid(vec![ProfileError::Config(WorkerConfigError::SandboxKey {
                profile: "review".to_string(),
            })]);

        assert_eq!(list(&current).unwrap_err(), refused);
        assert_eq!(
            add(&current, profile("fix", &["Fix {{r}}"])).unwrap_err(),
            refused
        );
        assert_eq!(
            set_worker_key(&current, WorkerKey::QueueMax, Some("3")).unwrap_err(),
            refused
        );
    }

    #[test]
    fn write_adds_a_worker_block_to_a_file_without_one() {
        let src = "save: true\nmesh:\n  enabled: false # off\n# trailing\n";
        let (dir, path) = temp_config(src);
        let plan = set_worker_key(&loaded(src), WorkerKey::QueueMax, Some("3")).unwrap();

        write(&path, src, &plan).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "save: true\nmesh:\n  enabled: false # off\n  worker:\n    queue_max: 3\n# trailing\n"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_keeps_the_original_in_a_0600_backup() {
        let src = source();
        let (dir, path) = temp_config(&src);
        let plan = remove(&loaded(&src), "review", &[]).unwrap();

        write(&path, &src, &plan).unwrap();

        let backup = dir.join("config.yaml.bak");
        assert_eq!(fs::read_to_string(&backup).unwrap(), src);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&path, &backup] {
                assert_eq!(
                    fs::metadata(file).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_refuses_a_file_changed_since_it_was_read() {
        let src = source();
        let changed = src.replace("save: true", "save: false");
        let (dir, path) = temp_config(&changed);
        let plan = remove(&loaded(&src), "review", &[]).unwrap();

        let err = write(&path, &src, &plan).unwrap_err();

        assert!(
            err.to_string().contains("changed since it was read"),
            "{err}"
        );
        assert_untouched(&dir, &path, &changed);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_refuses_a_plan_made_from_another_worker_block() {
        let src = source();
        let (dir, path) = temp_config(&src);
        let plan = add(&WorkerConfig::default(), profile("fix", &["Fix {{r}}"])).unwrap();

        assert!(write(&path, &src, &plan).is_err());

        assert_untouched(&dir, &path, &src);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_returns_the_worker_the_new_file_loads_with() {
        let src = source();
        let (dir, path) = temp_config(&src);
        let plan = duplicate(&loaded(&src), "review", "review2").unwrap();

        let worker = write(&path, &src, &plan).unwrap();

        assert_eq!(worker, plan.after);
        assert_eq!(names(&worker), ["review", "review2"]);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_card_preview_reports_dropped_params_and_describes_a_values_list_it_cannot_show() {
        let values = |at: usize| -> Vec<String> {
            (0..8)
                .map(|n| format!("{at:02}-{n}-{}", "v".repeat(26)))
                .collect()
        };
        let big = |name: &str, at: usize| ProfileConfig {
            params: (0..8)
                .map(|n| {
                    let param = ParamConfig {
                        values: Some(values(at * 8 + n)),
                        ..str_param()
                    };
                    (format!("p{n}"), param)
                })
                .collect(),
            ..profile(name, &["hi"])
        };
        let mut current = WorkerConfig {
            profiles: (0..3).map(|at| big(&format!("big{at}"), at)).collect(),
            ..WorkerConfig::default()
        };
        current.profiles[0].params["p0"].values = Some(vec!["a\u{1b}b".to_string()]);

        let plan = add(&current, big("last", 3)).unwrap();

        let preview = &plan.card_preview;
        assert!(preview.work.is_some());
        assert!(
            preview.params_dropped.contains(&"last".to_string()),
            "{preview:?}"
        );
        assert!(
            !preview.params_dropped.contains(&"big0".to_string()),
            "{preview:?}"
        );
        let mut packed = Vec::new();
        rmpv::encode::write_value(&mut packed, preview.work.as_ref().unwrap()).unwrap();
        assert!(packed.len() <= WORK_CARD_MAX_BYTES);
    }

    #[test]
    fn line_diff_marks_kept_removed_and_added_lines() {
        assert_eq!(
            line_diff("a\nb\nc\n", "a\nx\nc\nd\n"),
            [
                DiffLine::Kept("a".to_string()),
                DiffLine::Added("x".to_string()),
                DiffLine::Removed("b".to_string()),
                DiffLine::Kept("c".to_string()),
                DiffLine::Added("d".to_string()),
            ]
        );
    }
}
