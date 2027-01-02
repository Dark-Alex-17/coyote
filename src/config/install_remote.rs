use super::bundles::{
    BundleStore, FileAction, FileRecord, InstallMetadata, McpAction, McpServerRecord, hash_bytes,
    hash_file,
};
use crate::config::builtin_manifest::is_builtin_manifest_name;
use crate::config::conflict::{
    ConflictAction, ConflictRun, NoAnswer, NonInteractive, RunKind, keep_or_delete_answer,
    select_keep_or_delete,
};
use crate::config::conflict_choices::{ConflictChoiceStore, ObsoleteChoice};
use crate::config::reserved_agents::ReservedAgentFilter;
use crate::config::{
    AssetCategory, BUNDLE_MANIFEST_FILE, CommandPrefix, InstallFilter, paths,
    set_executable_bit_if_script,
};
use crate::mcp::{McpServer, McpServersConfig};
use crate::prompt::{
    NeedsHuman, PromptCancelled, Prompter, can_ask, require_human, select_closed,
    select_closed_or_cancel,
};
use crate::utils;
use crate::utils::is_windows_reserved_name;
use crate::vault::{SECRET_RE, Vault, create_vault_password_file, interpolate_secrets};
use anyhow::{Context, Result, anyhow, bail};
use clap::ValueEnum;
use indexmap::IndexMap;
use indoc::formatdoc;
use serde::Deserialize;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Component, Path, PathBuf};
use std::{fs, iter};

/// What follows "Re-run in a terminal" when an install or update
/// conflict has nowhere to ask its question, under the CLI, whose
/// `--install` takes `--install-force` and whose `--update-bundle`
/// takes `--yes`.
pub(crate) const CLI_CONFLICT_REMEDY: &str =
    ", with --install-force (installs), or with --yes (updates).";
/// The same under the REPL, whose `.install` takes `--force` for a
/// remote install and offers no flag for a bundle update.
pub(crate) const REPL_CONFLICT_REMEDY: &str = ", with --force (installs).";

/// How an install or update talks to its user: the prefix its hints are
/// rendered with, the prompter its menus ask through, and what a
/// conflict refusal names as the way around the missing terminal.
#[derive(Clone, Copy)]
pub(crate) struct InstallIo<'a> {
    pub(crate) prefix: CommandPrefix,
    pub(crate) prompter: &'a dyn Prompter,
    /// [`CLI_CONFLICT_REMEDY`] or [`REPL_CONFLICT_REMEDY`].
    pub(crate) remedy: &'static str,
    /// The flag that forces a remote install where this caller reads it:
    /// `--install-force` on the CLI, `--force` in the REPL.
    pub(crate) force_flag: &'static str,
}

#[cfg(test)]
fn install_remote(
    git_url: &str,
    filter: Option<InstallFilter>,
    force: bool,
    prompter: &dyn Prompter,
) -> Result<()> {
    let io = InstallIo {
        prefix: CommandPrefix::default(),
        prompter,
        remedy: CLI_CONFLICT_REMEDY,
        force_flag: "--install-force",
    };
    install_remote_with_io(git_url, filter, force, io)
}

fn install_remote_with_io(
    git_url: &str,
    filter: Option<InstallFilter>,
    force: bool,
    io: InstallIo<'_>,
) -> Result<()> {
    let (url, reference) = parse_url_with_ref(git_url)?;
    let temp = clone_to_temp(&url, reference.as_deref())?;
    println!("Cloned {git_url} to {}", temp.path().display());

    let mut layout = scan_remote_layout(temp.path())?;
    layout.head_sha = Some(temp.head_sha().to_string());
    let layout = apply_filter(layout, filter);

    if layout.is_empty() {
        println!(
            "No recognized assets found in {git_url}. Expected one or more of: \
             agents/, roles/, skills/, macros/, functions/tools/, hooks/, mcp.json"
        );
        return Ok(());
    }

    let mut store = BundleStore::load()?;
    let mut run = if force {
        ConflictRun::forced(ConflictAction::Replace, io.prompter)
    } else {
        ConflictRun::remembering(
            ConflictChoiceStore::load()?,
            RunKind::Install,
            NonInteractive::Bail { remedy: io.remedy },
            io.prompter,
        )
    };
    let bundle = register_bundle(
        &mut store,
        &url,
        reference.as_deref(),
        layout.manifest.as_ref(),
        temp.head_sha(),
        false,
        io.prompter,
    )?;

    let plan = plan_changes(&layout)?;
    let plan = reclassify_owned_unmodified(plan, &store, &bundle)?;

    if !plan.files.is_empty() {
        print_plan_summary(&plan);
        apply_plan(&plan, &mut run, &mut store, &bundle)?;
    }
    run.finish()?;

    if let Some((remote_mcp, local_mcp)) = &plan.mcp_json {
        let local = local_mcp.exists().then_some(local_mcp.as_path());
        let report = merge_mcp_json(
            local,
            remote_mcp,
            local_mcp,
            force,
            &HashSet::new(),
            false,
            io,
        )?;
        record_mcp_merge(&mut store, &bundle, &report)?;
        print_mcp_merge_report(&report);
        handle_missing_secrets(&report.missing_secrets, io)?;
    }

    Ok(())
}

#[derive(Debug)]
struct ReplInstallArgs {
    value: Option<String>,
    filter: Option<InstallFilter>,
    force: bool,
    git_host: Option<String>,
}

/// Flags may appear before or after the positional value, matching how the
/// completer offers them at any argument position.
fn parse_repl_install_flags(
    command: &str,
    mut iter: impl Iterator<Item = String>,
) -> Result<ReplInstallArgs> {
    let mut value: Option<String> = None;
    let mut filter: Option<InstallFilter> = None;
    let mut force = false;
    let mut git_host: Option<String> = None;

    while let Some(tok) = iter.next() {
        match tok.as_str() {
            "--force" => force = true,
            "--filter" => {
                let val = iter.next().with_context(|| {
                    format!(
                        "--filter requires a value (one of: {})",
                        InstallFilter::NAMES.join(", ")
                    )
                })?;
                filter = Some(parse_filter(&val)?);
            }
            s if s.starts_with("--filter=") => {
                filter = Some(parse_filter(&s["--filter=".len()..])?);
            }
            "--git-host" => {
                let val = iter
                    .next()
                    .with_context(|| "--git-host requires a value (e.g. git.somedomain.com)")?;
                git_host = Some(val);
            }
            s if s.starts_with("--git-host=") => {
                git_host = Some(s["--git-host=".len()..].to_string());
            }
            other if other.starts_with('-') => {
                bail!("Unexpected argument to '{command}': {other}")
            }
            other => {
                if value.is_some() {
                    bail!("Unexpected argument to '{command}': {other}");
                }
                value = Some(other.to_string());
            }
        }
    }

    Ok(ReplInstallArgs {
        value,
        filter,
        force,
        git_host,
    })
}

#[derive(Debug, Clone, PartialEq)]
enum InstallTarget {
    Category(AssetCategory),
    InstalledBundle,
    RemoteSource,
    Shorthand,
    Unknown,
}

fn classify_install_target(value: &str, installed_names: &[String]) -> InstallTarget {
    if let Some(category) = AssetCategory::parse(value) {
        return InstallTarget::Category(category);
    }

    let name = strip_ref_suffix(value);

    if installed_names.iter().any(|installed| installed == name) {
        return InstallTarget::InstalledBundle;
    }

    if looks_like_remote_source(value) {
        return InstallTarget::RemoteSource;
    }

    if is_repo_shorthand(value) {
        return InstallTarget::Shorthand;
    }

    InstallTarget::Unknown
}

fn looks_like_remote_source(value: &str) -> bool {
    if value.contains("://")
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with('/')
        || value.starts_with('~')
    {
        return true;
    }

    match value.split_once(':') {
        Some((host, _)) => {
            !host.is_empty() && !host.contains('/') && !host.chars().any(char::is_whitespace)
        }
        None => false,
    }
}

pub const DEFAULT_GIT_HOST: &str = "github.com";

fn is_repo_shorthand(value: &str) -> bool {
    let path = strip_ref_suffix(value);
    if path.contains("://")
        || path.contains(':')
        || path.contains('\\')
        || path.contains(char::is_whitespace)
        || path.starts_with(['/', '~', '.', '-'])
    {
        return false;
    }

    let mut segments = path.split('/');
    segments.clone().count() >= 2 && segments.all(|segment| !segment.is_empty())
}

fn expand_repo_shorthand(value: &str, git_host: Option<&str>) -> Result<String> {
    let raw = git_host.unwrap_or(DEFAULT_GIT_HOST);
    let host = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw)
        .trim_matches('/');

    if host.is_empty() || host.contains(['/', '#', '?']) || host.chars().any(char::is_whitespace) {
        bail!("invalid --git-host '{raw}': expected a bare host like git.somedomain.com");
    }

    Ok(format!("https://{host}/{value}"))
}

pub fn install_or_update(
    value: &str,
    git_host: Option<&str>,
    filter: Option<InstallFilter>,
    force: bool,
    io: InstallIo<'_>,
) -> Result<()> {
    if let Some(host) = git_host {
        if !is_repo_shorthand(value) {
            bail!(
                "--git-host only applies to <owner>/<repo> shorthand values; \
                 '{value}' is not one"
            );
        }

        let url = expand_repo_shorthand(value, Some(host))?;
        println!("Resolved '{value}' to '{url}'");
        return install_remote_with_io(&url, filter, force, io);
    }

    let store = BundleStore::load()?;
    let installed: Vec<String> = store
        .bundle_names()
        .into_iter()
        .map(str::to_string)
        .collect();

    match classify_install_target(value, &installed) {
        InstallTarget::Category(category) => {
            let name = category
                .to_possible_value()
                .map_or_else(|| value.to_string(), |v| v.get_name().to_string());
            let update_hint = if installed.iter().any(|installed| installed == value) {
                format!(" To update the installed bundle '{value}', use `--update-bundle {value}`.")
            } else {
                String::new()
            };
            bail!(
                "'{value}' is an asset category, not a bundle; did you mean \
                 `--install-builtins {name}`? (categories are reinstalled from \
                 the assets built into coyote, not from a remote){update_hint}"
            );
        }
        InstallTarget::InstalledBundle => {
            if filter.is_some() || force {
                bail!(
                    "--filter/{} only apply to remote installs, not bundle updates",
                    io.force_flag
                );
            }
            update_bundle_with_io(value, false, io)
        }
        InstallTarget::RemoteSource => install_remote_with_io(value, filter, force, io),
        InstallTarget::Shorthand => {
            let url = expand_repo_shorthand(value, None)?;
            println!("Resolved '{value}' to '{url}'");
            install_remote_with_io(&url, filter, force, io)
        }
        InstallTarget::Unknown => {
            let hint = "a remote source must be a git URL, an <owner>/<repo> shorthand \
                 (expanded against --git-host, default github.com), an scp-style \
                 host:path, or an explicit local path (./dir, /abs, ~)";

            if installed.is_empty() {
                bail!("no bundle named '{value}' is installed; none are installed ({hint})");
            }

            bail!(
                "no bundle named '{value}' is installed; installed bundles: {} ({hint})",
                installed.join(", ")
            )
        }
    }
}

pub fn install_or_update_from_repl_args(args: &str, io: InstallIo<'_>) -> Result<()> {
    let command = io.prefix.render_hints(".install");
    let tokens = shell_words::split(args)
        .with_context(|| format!("failed to parse '{command}' args: {args}"))?;

    let parsed = parse_repl_install_flags(&command, tokens.into_iter())?;
    let value = parsed.value.with_context(|| {
        format!(
            "Usage: {command} <git-url|owner/repo|installed-bundle> \
             [--git-host <host>] [--filter <{}>] [--force]",
            InstallFilter::NAMES.join("|")
        )
    })?;
    install_or_update(
        &value,
        parsed.git_host.as_deref(),
        parsed.filter,
        parsed.force,
        io,
    )
}

/// The whole remote is always processed, including categories a filtered
/// install excluded, because filtered installs merge into a single record.
pub fn update_bundle(spec: &str, assume_yes: bool, prompter: &dyn Prompter) -> Result<()> {
    update_bundle_with_io(
        spec,
        assume_yes,
        InstallIo {
            prefix: CommandPrefix::default(),
            prompter,
            remedy: CLI_CONFLICT_REMEDY,
            force_flag: "--install-force",
        },
    )
}

fn update_bundle_with_io(spec: &str, assume_yes: bool, io: InstallIo<'_>) -> Result<()> {
    let (name, ref_override) = parse_url_with_ref(spec)?;

    let mut store = BundleStore::load()?;
    let Some(record) = store.get(&name) else {
        let installed = store.bundle_names();
        if installed.is_empty() {
            bail!("no bundle named '{name}' is installed; none are installed");
        }
        bail!(
            "no bundle named '{name}' is installed; installed bundles: {}",
            installed.join(", ")
        );
    };
    let source = record.source.clone();
    let recorded_ref = record.git_ref.clone();
    let mut run = if assume_yes {
        ConflictRun::forced(ConflictAction::Keep, io.prompter)
    } else {
        ConflictRun::remembering(
            ConflictChoiceStore::load()?,
            RunKind::Update,
            NonInteractive::Bail { remedy: io.remedy },
            io.prompter,
        )
    };

    let has_override = ref_override.is_some();
    let effective_ref = ref_override.or(recorded_ref);
    if !has_override
        && let Some(pinned) = effective_ref.as_deref()
        && is_commit_sha(pinned)
    {
        println!("Bundle '{name}' is pinned to commit {pinned}; pass #<ref> to move the pin.");
    }

    let temp = clone_to_temp(&source, effective_ref.as_deref())?;
    println!("Cloned {source} to {}", temp.path().display());

    let mut layout = scan_remote_layout(temp.path())?;
    layout.head_sha = Some(temp.head_sha().to_string());
    if layout.is_empty() {
        println!(
            "The source for '{name}' no longer contains recognized assets; \
             leaving installed files and the bundle record untouched."
        );
        return Ok(());
    }

    let bundle = register_bundle(
        &mut store,
        &source,
        effective_ref.as_deref(),
        layout.manifest.as_ref(),
        temp.head_sha(),
        true,
        io.prompter,
    )?;

    let plan = plan_changes(&layout)?;
    let plan = reclassify_owned_unmodified(plan, &store, &bundle)?;

    if !plan.files.is_empty() {
        print_plan_summary(&plan);
        apply_plan(&plan, &mut run, &mut store, &bundle)?;
    }

    handle_obsolete_files(&mut store, &bundle, &plan, &mut run)?;
    run.finish()?;

    if let Some((remote_mcp, local_mcp)) = &plan.mcp_json {
        let local = local_mcp.exists().then_some(local_mcp.as_path());
        let auto_take = owned_unmodified_mcp_keys(&store, &bundle, local)?;
        let report = merge_mcp_json(
            local, remote_mcp, local_mcp, false, &auto_take, assume_yes, io,
        )?;
        record_mcp_merge(&mut store, &bundle, &report)?;
        print_mcp_merge_report(&report);
        handle_missing_secrets(&report.missing_secrets, io)?;
    }

    let version = layout
        .manifest
        .as_ref()
        .and_then(|m| m.version.clone())
        .unwrap_or_else(|| temp.head_sha().chars().take(7).collect());
    store.set_bundle_versions(&bundle, temp.head_sha(), Some(version))?;
    store.mark_updated(&bundle)?;

    Ok(())
}

fn reclassify_owned_unmodified(
    mut plan: InstallPlan,
    store: &BundleStore,
    bundle: &str,
) -> Result<InstallPlan> {
    let owned: HashMap<&str, &str> = store
        .get(bundle)
        .map(|record| {
            record
                .files
                .iter()
                .map(|file| (file.path.as_str(), file.sha256.as_str()))
                .collect()
        })
        .unwrap_or_default();

    for planned in &mut plan.files {
        if planned.kind != PlannedKind::Conflict {
            continue;
        }

        let Some(recorded) = owned.get(provenance_path(&planned.dst).as_str()) else {
            continue;
        };

        if hash_file(&planned.dst)? == *recorded {
            planned.kind = PlannedKind::Refresh;
        }
    }

    Ok(plan)
}

/// Keys of this bundle's mcp entries whose recorded hash still matches the
/// local entry: the bundle wrote them and the user never touched them, so an
/// upstream change takes the remote side without prompting.
fn owned_unmodified_mcp_keys(
    store: &BundleStore,
    bundle: &str,
    local: Option<&Path>,
) -> Result<HashSet<String>> {
    let mut keys = HashSet::new();
    let (Some(local_path), Some(record)) = (local, store.get(bundle)) else {
        return Ok(keys);
    };
    let content = fs::read_to_string(local_path)
        .with_context(|| format!("failed to read local mcp.json at {}", local_path.display()))?;
    let config: McpServersConfig = serde_json::from_str(&content)
        .with_context(|| format!("failed to parse local mcp.json at {}", local_path.display()))?;

    for server in &record.mcp_servers {
        let Some(recorded_hash) = server.sha256.as_deref() else {
            continue;
        };
        let key = server.effective_key();
        let Some(entry) = config.mcp_servers.get(key) else {
            continue;
        };
        let serialized = serde_json::to_string(entry)
            .with_context(|| format!("failed to serialize MCP server '{key}'"))?;

        if hash_bytes(serialized.as_bytes()) == recorded_hash {
            keys.insert(key.to_string());
        }
    }

    Ok(keys)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ObsoleteAction {
    Keep,
    Delete,
    Backup,
}

impl From<ObsoleteChoice> for ObsoleteAction {
    fn from(choice: ObsoleteChoice) -> Self {
        match choice {
            ObsoleteChoice::Keep => Self::Keep,
            ObsoleteChoice::Delete => Self::Delete,
        }
    }
}

fn handle_obsolete_files(
    store: &mut BundleStore,
    bundle: &str,
    plan: &InstallPlan,
    run: &mut ConflictRun<'_>,
) -> Result<()> {
    let planned: HashSet<String> = plan
        .files
        .iter()
        .map(|planned| provenance_path(&planned.dst))
        .collect();
    let obsolete: Vec<(String, String)> = store
        .get(bundle)
        .map(|record| {
            record
                .files
                .iter()
                .filter(|file| !planned.contains(&file.path))
                .map(|file| (file.path.clone(), file.sha256.clone()))
                .collect()
        })
        .unwrap_or_default();

    let config_dir = paths::config_dir();
    for (path, recorded_sha) in obsolete {
        if !is_safe_relative_path(&path) {
            eprintln!("skipping suspicious recorded path {path}; keeping its record");
            continue;
        }

        let full = config_dir.join(&path);
        if !full.exists() {
            println!("dropped record for obsolete file {path} (already absent locally)");
            store.remove_file_record(bundle, &path)?;
            continue;
        }

        let modified = hash_file(&full)? != recorded_sha;
        let action = match (modified, agent_definition_conflict(&path, &planned)) {
            (false, _) => ObsoleteAction::Delete,
            (true, true) => ObsoleteAction::Backup,
            (true, false) => resolve_obsolete(&path, &full, run, &mut print_note)?,
        };
        apply_obsolete_action(store, bundle, &path, &full, &config_dir, action, modified)?;
    }

    Ok(())
}

fn agent_definition_conflict(path: &str, planned: &HashSet<String>) -> bool {
    let Some(rest) = path.strip_prefix("agents/") else {
        return false;
    };
    let Some((agent, file)) = rest.split_once('/') else {
        return false;
    };
    let counterpart = match file {
        "config.yaml" => "graph.yaml",
        "graph.yaml" => "config.yaml",
        _ => return false,
    };
    planned.contains(&format!("agents/{agent}/{counterpart}"))
}

fn resolve_obsolete(
    path: &str,
    full: &Path,
    run: &mut ConflictRun<'_>,
    note: &mut dyn FnMut(&str),
) -> Result<ObsoleteAction> {
    let prompt = format!(
        "Obsolete file {path} is no longer shipped by the bundle and has local modifications"
    );
    Ok(run.resolve_obsolete(full, &prompt, note)?.into())
}

/// The note sink the menu loops hand to [`resolve_obsolete`] and
/// [`resolve_uninstall_action`]: one line on stdout.
fn print_note(note: &str) {
    println!("{note}");
}

/// The action behind a [`select_keep_or_delete`] answer. No answer is the
/// keep-everything answer: it sticks for the rest of the loop and
/// the kept note, completed with the reason, goes to `note` once.
fn keep_or_delete_choice(
    choice: Result<String, NoAnswer>,
    sticky: &mut Option<ObsoleteAction>,
    note: &mut dyn FnMut(&str),
) -> ObsoleteAction {
    match choice {
        Ok(answer) => {
            let (choice, all) = keep_or_delete_answer(&answer);
            let action = ObsoleteAction::from(choice);
            if all {
                *sticky = Some(action);
            }
            action
        }
        Err(why) => {
            note(&format!(
                "Kept the locally modified items: {}.",
                why.reason()
            ));
            *sticky = Some(ObsoleteAction::Keep);
            ObsoleteAction::Keep
        }
    }
}

fn apply_obsolete_action(
    store: &mut BundleStore,
    bundle: &str,
    path: &str,
    full: &Path,
    config_dir: &Path,
    action: ObsoleteAction,
    modified: bool,
) -> Result<()> {
    match action {
        ObsoleteAction::Keep => {
            println!("kept obsolete file {path} (no longer shipped by the bundle)");
        }
        ObsoleteAction::Delete => {
            fs::remove_file(full)
                .with_context(|| format!("failed to delete obsolete file {}", full.display()))?;
            store.remove_file_record(bundle, path)?;
            prune_empty_dirs(full, config_dir);
            if modified {
                println!("deleted obsolete file {path}");
            } else {
                println!("deleted obsolete file {path} (unchanged since install)");
            }
        }
        ObsoleteAction::Backup => {
            let mut backup_name = full.as_os_str().to_os_string();
            backup_name.push(".bak");
            let backup = PathBuf::from(backup_name);
            if backup.exists() {
                fs::remove_file(&backup).with_context(|| {
                    format!("failed to remove stale backup {}", backup.display())
                })?;
            }
            fs::rename(full, &backup)
                .with_context(|| format!("failed to back up obsolete file {}", full.display()))?;
            store.remove_file_record(bundle, path)?;
            println!(
                "moved obsolete file {path} to {path}.bak: keeping it would break the agent \
                 (both config.yaml and graph.yaml present); your local modifications are \
                 preserved in the backup"
            );
        }
    }

    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
struct UninstallFileSummary {
    deleted: usize,
    kept: usize,
    missing: usize,
    failed: usize,
    /// Set when a functions/tools file was found on disk; its compiled binary
    /// lingers in the functions bin dir until the next --build-tools prune.
    tools_seen: bool,
}

#[derive(Debug, Default)]
struct UninstallMcpSummary {
    removed: Vec<String>,
    kept: Vec<String>,
    secrets: Vec<String>,
}

/// Kept and failed items stay in the record, so a re-run offers them again.
pub fn uninstall_bundle(spec: &str, assume_yes: bool, prompter: &dyn Prompter) -> Result<()> {
    let mut store = BundleStore::load()?;
    let name = match store.get(spec) {
        Some(_) => spec.to_string(),
        None => match store.find_by_source(spec) {
            Some((name, _)) => name.to_string(),
            None => match select_uninstall_candidate(&store, spec, prompter)? {
                Some(name) => name,
                None => {
                    let installed = store.bundle_names();
                    if installed.is_empty() {
                        bail!("no bundle named '{spec}' is installed; none are installed");
                    }

                    bail!(
                        "no bundle named '{spec}' is installed; installed bundles: {}",
                        installed.join(", ")
                    );
                }
            },
        },
    };
    let record = store.get(&name).expect("resolved above").clone();

    if !assume_yes {
        require_human(
            prompter,
            format_args!("uninstall bundle '{name}'"),
            " or pass --yes.",
        )?;
        let ownership = format!(
            "Bundle '{name}' owns {} file(s) and {} mcp.json server(s).",
            record.files.len(),
            record.mcp_servers.len()
        );
        println!("{ownership}");
        let proceed = crate::prompt::confirm_with_help(
            prompter,
            format!("Uninstall bundle '{name}'?"),
            false,
            &ownership,
        )
        .with_context(|| "failed to read uninstall confirmation")?;
        if !proceed {
            println!("Uninstall of '{name}' aborted; nothing was changed.");
            return Ok(());
        }
    }

    let mut question = UninstallQuestion {
        assume_yes,
        sticky: None,
        prompter,
        note: &mut print_note,
    };
    let files = uninstall_owned_files(
        &mut store,
        &name,
        &record.files,
        &paths::config_dir(),
        &mut question,
    )?;

    if files.tools_seen {
        println!(
            "Note: compiled tool binaries remain in {} until the next --build-tools prune.",
            paths::functions_bin_dir().display()
        );
    }

    // A delete-all answer was given about owned files and must not
    // delete mcp.json servers it never mentioned; keep-all is the safe
    // answer and stays.
    if question.sticky == Some(ObsoleteAction::Delete) {
        question.sticky = None;
    }

    let mcp = uninstall_mcp_entries(
        &mut store,
        &name,
        &record.mcp_servers,
        &paths::mcp_config_file(),
        &mut question,
    )?;

    let empty = store
        .get(&name)
        .map(|record| record.files.is_empty() && record.mcp_servers.is_empty())
        .unwrap_or(true);

    if empty {
        store.remove_bundle(&name)?;
        println!("\nUninstalled bundle '{name}' and removed its record.");
    } else {
        println!(
            "\nBundle '{name}' partially uninstalled; its record keeps the remaining \
             items, so re-running --uninstall offers them again."
        );
    }

    println!(
        "  files: deleted={} kept={} missing={} failed={}",
        files.deleted, files.kept, files.missing, files.failed
    );
    println!(
        "  mcp servers: removed={} kept={}",
        mcp.removed.len(),
        mcp.kept.len()
    );

    if !mcp.removed.is_empty() {
        println!("  - removed servers: {}", mcp.removed.join(", "));
    }

    if !mcp.kept.is_empty() {
        println!("  = kept servers:    {}", mcp.kept.join(", "));
    }

    if !mcp.secrets.is_empty() {
        println!(
            "  ~ vault secrets referenced by this bundle's servers \
             (installed by this bundle, not removed): {}",
            mcp.secrets.join(", ")
        );
    }

    Ok(())
}

/// Never auto-picks between multiple matches: ambiguity is resolved by an
/// interactive prompt, and non-interactive runs bail even under --yes.
fn select_uninstall_candidate(
    store: &BundleStore,
    spec: &str,
    prompter: &dyn Prompter,
) -> Result<Option<String>> {
    if !is_repo_shorthand(spec) {
        return Ok(None);
    }

    let needle = format!("/{}", canonical_source_url(spec));
    let candidates: Vec<(String, String)> = store
        .iter()
        .filter(|(_, record)| canonical_source_url(&record.source).ends_with(&needle))
        .map(|(name, record)| (name.to_string(), record.source.clone()))
        .collect();

    match candidates.as_slice() {
        [] => Ok(None),
        [(name, _)] => Ok(Some(name.clone())),
        _ => {
            let described: Vec<String> = candidates
                .iter()
                .map(|(name, source)| format!("{name} ({source})"))
                .collect();

            require_human(
                prompter,
                format_args!(
                    "pick between the bundles matching '{spec}' ({})",
                    described.join(", ")
                ),
                " or pass the exact bundle name or source URL.",
            )?;

            let picked = select_closed(
                prompter,
                &format!("Multiple bundles match '{spec}'; which one should be uninstalled?"),
                described.clone(),
            )
            .with_context(|| "failed to read uninstall selection")?;

            let index = described
                .iter()
                .position(|option| option == &picked)
                .expect("select_closed only hands back an offered option");

            Ok(Some(candidates[index].0.clone()))
        }
    }
}

/// True only when joining the path onto the config dir cannot escape it:
/// relative and made of plain components. Anything else in a recorded path
/// means a tampered store, and it must never become a file deletion.
fn is_safe_relative_path(path: &str) -> bool {
    let recorded = Path::new(path);
    !recorded.is_absolute()
        && recorded.components().all(|c| match c {
            Component::Normal(name) => is_safe_component(&name.to_string_lossy()),
            _ => false,
        })
}

/// Rejects names Windows refuses or silently rewrites (alternate data stream
/// colons, reserved device names, trailing dots or spaces) so a recorded path
/// denotes the same regular file on every platform.
pub(crate) fn is_safe_component(name: &str) -> bool {
    !name.contains(':')
        && !name.ends_with('.')
        && !name.ends_with(' ')
        && !is_windows_reserved_name(name)
}

fn uninstall_owned_files(
    store: &mut BundleStore,
    bundle: &str,
    files: &[FileRecord],
    config_dir: &Path,
    question: &mut UninstallQuestion<'_>,
) -> Result<UninstallFileSummary> {
    let mut summary = UninstallFileSummary::default();
    for file in files {
        if !is_safe_relative_path(&file.path) {
            eprintln!(
                "skipping suspicious recorded path {}; keeping its record",
                file.path
            );
            summary.failed += 1;
            continue;
        }

        let full = config_dir.join(Path::new(&file.path));
        if !full.exists() {
            println!(
                "dropped record for missing file {} (already absent locally)",
                file.path
            );
            store.remove_file_record(bundle, &file.path)?;
            summary.missing += 1;
            continue;
        }

        summary.tools_seen |= file.category == "functions/tools";

        if matches!(hash_file(&full), Ok(hash) if hash == file.sha256) {
            delete_owned_file(store, bundle, &file.path, &full, config_dir, &mut summary)?;
            continue;
        }

        let prompt = format!("File {} was modified locally after install", file.path);
        let action = question.resolve(&prompt)?;
        apply_uninstall_file_action(
            store,
            bundle,
            &file.path,
            &full,
            config_dir,
            action,
            &mut summary,
        )?;
    }

    Ok(summary)
}

fn apply_uninstall_file_action(
    store: &mut BundleStore,
    bundle: &str,
    path: &str,
    full: &Path,
    config_dir: &Path,
    action: ObsoleteAction,
    summary: &mut UninstallFileSummary,
) -> Result<()> {
    match action {
        ObsoleteAction::Keep => {
            println!("kept modified file {path}");
            summary.kept += 1;
        }
        ObsoleteAction::Delete => {
            delete_owned_file(store, bundle, path, full, config_dir, summary)?;
        }
        ObsoleteAction::Backup => {
            unreachable!("uninstall never resolves to a backup action")
        }
    }

    Ok(())
}

fn delete_owned_file(
    store: &mut BundleStore,
    bundle: &str,
    path: &str,
    full: &Path,
    config_dir: &Path,
    summary: &mut UninstallFileSummary,
) -> Result<()> {
    match fs::remove_file(full) {
        Ok(()) => {
            store.remove_file_record(bundle, path)?;
            println!("deleted {path}");
            summary.deleted += 1;
            prune_empty_dirs(full, config_dir);
        }
        Err(err) => {
            eprintln!(
                "failed to delete {}: {err}; keeping its record",
                full.display()
            );
            summary.failed += 1;
        }
    }
    Ok(())
}

/// Remove now-empty ancestors of a deleted file, climbing strictly below
/// `config_dir`. `fs::remove_dir` fails on a non-empty directory, which is
/// the stop condition.
fn prune_empty_dirs(full: &Path, config_dir: &Path) {
    let mut current = full.parent();
    while let Some(dir) = current {
        if dir == config_dir || !dir.starts_with(config_dir) {
            break;
        }

        if fs::remove_dir(dir).is_err() {
            break;
        }

        current = dir.parent();
    }
}

/// The keep-or-delete question an uninstall asks about every modified
/// item, owned files and mcp.json entries alike: one keep-all answer
/// settles the whole run and the kept note is printed once.
struct UninstallQuestion<'a> {
    assume_yes: bool,
    sticky: Option<ObsoleteAction>,
    prompter: &'a dyn Prompter,
    note: &'a mut dyn FnMut(&str),
}

impl UninstallQuestion<'_> {
    fn resolve(&mut self, prompt: &str) -> Result<ObsoleteAction> {
        resolve_uninstall_action(
            prompt,
            self.assume_yes,
            &mut self.sticky,
            self.prompter,
            self.note,
        )
    }
}

fn resolve_uninstall_action(
    prompt: &str,
    assume_yes: bool,
    sticky: &mut Option<ObsoleteAction>,
    prompter: &dyn Prompter,
    note: &mut dyn FnMut(&str),
) -> Result<ObsoleteAction> {
    if assume_yes || !can_ask(prompter) {
        return Ok(ObsoleteAction::Keep);
    }

    if let Some(action) = *sticky {
        return Ok(action);
    }

    let choice = select_keep_or_delete(prompter, prompt)
        .with_context(|| "failed to read uninstall choice")?;
    Ok(keep_or_delete_choice(choice, sticky, note))
}

/// mcp.json is written before any ownership record is dropped: a failed write
/// leaves every record intact for a retry, while a crash after it leaves
/// stale records the absent-server branch cleans up on re-run.
fn uninstall_mcp_entries(
    store: &mut BundleStore,
    bundle: &str,
    servers: &[McpServerRecord],
    mcp_path: &Path,
    question: &mut UninstallQuestion<'_>,
) -> Result<UninstallMcpSummary> {
    let mut summary = UninstallMcpSummary::default();
    if servers.is_empty() {
        return Ok(summary);
    }

    let mut config = if mcp_path.exists() {
        let content = fs::read_to_string(mcp_path)
            .with_context(|| format!("failed to read {}", mcp_path.display()))?;
        Some(
            serde_json::from_str::<McpServersConfig>(&content)
                .with_context(|| format!("failed to parse {}", mcp_path.display()))?,
        )
    } else {
        None
    };

    let mut secret_names: BTreeSet<String> = BTreeSet::new();
    for server in servers {
        if let Some(entry) = config
            .as_ref()
            .and_then(|cfg| cfg.mcp_servers.get(server.effective_key()))
            && let Ok(serialized) = serde_json::to_string(entry)
        {
            for capture in SECRET_RE.captures_iter(&serialized) {
                if let Ok(capture) = capture
                    && let Some(name) = capture.get(1)
                {
                    secret_names.insert(name.as_str().to_string());
                }
            }
        }
    }
    summary.secrets = secret_names.into_iter().collect();

    let mut changed = false;
    let mut released = Vec::new();
    for server in servers {
        let key = server.effective_key().to_string();
        if server.action == McpAction::Replaced {
            println!("kept pre-existing server '{key}'");
            released.push(key.clone());
            summary.kept.push(key);
            continue;
        }

        let Some(entry) = config.as_ref().and_then(|cfg| cfg.mcp_servers.get(&key)) else {
            println!("dropped record for absent server '{key}'");
            released.push(key);
            continue;
        };
        let serialized = serde_json::to_string(entry)
            .with_context(|| format!("failed to serialize MCP server '{key}'"))?;
        let intact = server.sha256.as_deref() == Some(hash_bytes(serialized.as_bytes()).as_str());
        let action = if intact {
            ObsoleteAction::Delete
        } else {
            let reason = if server.sha256.is_none() {
                "predates entry hashing"
            } else {
                "was modified locally after install"
            };
            let prompt = format!("MCP server '{key}' {reason}");
            question.resolve(&prompt)?
        };
        match action {
            ObsoleteAction::Keep => {
                println!("kept server '{key}'");
                summary.kept.push(key);
            }
            ObsoleteAction::Delete => {
                config
                    .as_mut()
                    .expect("entry was found in the config above")
                    .mcp_servers
                    .shift_remove(&key);
                changed = true;
                println!("removed server '{key}'");
                released.push(key.clone());
                summary.removed.push(key);
            }
            ObsoleteAction::Backup => {
                unreachable!("uninstall never resolves to a backup action")
            }
        }
    }

    if changed {
        let config = config.expect("changed implies a parsed config");
        let serialized = serde_json::to_string_pretty(&config)
            .context("failed to serialize mcp.json after uninstall")?;
        write_atomically(mcp_path, &serialized)?;
    }
    for key in &released {
        store.remove_mcp_record(bundle, key)?;
    }

    Ok(summary)
}

fn parse_filter(name: &str) -> Result<InstallFilter> {
    InstallFilter::parse(name).with_context(|| {
        format!(
            "Unknown filter '{name}'. Valid values: {}",
            InstallFilter::NAMES.join(", ")
        )
    })
}

fn parse_url_with_ref(input: &str) -> Result<(String, Option<String>)> {
    match input.rsplit_once('#') {
        Some((url, refspec)) if !url.is_empty() => {
            if refspec.is_empty() {
                bail!("Empty ref after '#' in URL: {input}");
            }
            if refspec.contains("..") {
                bail!("Invalid ref '{refspec}': cannot contain '..'");
            }
            if refspec.starts_with('-') {
                bail!(
                    "Invalid ref '{refspec}': cannot start with '-' \
                     (would be parsed by git as a CLI flag)"
                );
            }
            if !refspec
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '-' | '+'))
            {
                bail!("Invalid ref '{refspec}': only [A-Za-z0-9._/+-] characters allowed");
            }
            Ok((url.to_string(), Some(refspec.to_string())))
        }
        _ => Ok((input.to_string(), None)),
    }
}

struct TempRepoDir {
    path: PathBuf,
    head_sha: String,
}

impl TempRepoDir {
    fn path(&self) -> &Path {
        &self.path
    }

    fn head_sha(&self) -> &str {
        &self.head_sha
    }
}

impl Drop for TempRepoDir {
    fn drop(&mut self) {
        if let Err(error) = fs::remove_dir_all(&self.path) {
            log::warn!(
                "failed to remove temp clone {}: {error}",
                self.path.display()
            );
        }
    }
}

fn is_commit_sha(reference: &str) -> bool {
    reference.len() >= 4
        && reference.len() <= 40
        && reference.chars().all(|c| c.is_ascii_hexdigit())
}

fn clone_to_temp(url: &str, reference: Option<&str>) -> Result<TempRepoDir> {
    let dest = utils::temp_file("coyote-remote-install-", "");
    match clone_into(&dest, url, reference) {
        Ok(head_sha) => Ok(TempRepoDir {
            path: dest,
            head_sha,
        }),
        Err(error) => {
            let _ = fs::remove_dir_all(&dest);
            Err(error)
        }
    }
}

/// Checked-out bytes must not depend on the machine's git configuration:
/// recorded sha256 provenance would otherwise drift with autocrlf settings.
/// Long paths are opted into for deep bundle trees on Windows.
fn git_content_config() -> Vec<OsString> {
    ["core.autocrlf=false", "core.eol=lf", "core.longpaths=true"]
        .iter()
        .flat_map(|setting| ["-c".into(), (*setting).into()])
        .collect()
}

fn clone_into(dest: &Path, url: &str, reference: Option<&str>) -> Result<String> {
    let dest_arg: OsString = dest.as_os_str().into();

    let is_sha = reference.is_some_and(is_commit_sha);

    match reference {
        Some(r) if !is_sha => {
            let mut args = git_content_config();
            args.extend([
                "clone".into(),
                "--depth".into(),
                "1".into(),
                "--branch".into(),
                r.into(),
                "--".into(),
                url.into(),
                dest_arg,
            ]);
            run_git(args)?;
        }
        Some(r) => {
            let mut args = git_content_config();
            args.extend(["clone".into(), "--".into(), url.into(), dest_arg.clone()]);
            run_git(args)?;
            let mut args = git_content_config();
            args.extend(["-C".into(), dest_arg, "checkout".into(), r.into()]);
            run_git(args)?;
        }
        None => {
            let mut args = git_content_config();
            args.extend([
                "clone".into(),
                "--depth".into(),
                "1".into(),
                "--".into(),
                url.into(),
                dest_arg,
            ]);
            run_git(args)?;
        }
    }

    let head_sha = run_git_capture(vec![
        "-C".into(),
        dest.as_os_str().into(),
        "rev-parse".into(),
        "HEAD".into(),
    ])?;
    Ok(head_sha)
}

fn run_git(args: Vec<OsString>) -> Result<()> {
    let output = duct::cmd("git", &args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin_null()
        .stderr_to_stdout()
        .stdout_capture()
        .unchecked()
        .run()
        .context("failed to spawn git (is it installed and on PATH?)")?;

    if !output.status.success() {
        let combined = String::from_utf8_lossy(&output.stdout);
        bail!("git failed: {}", combined.trim());
    }

    Ok(())
}

fn run_git_capture(args: Vec<OsString>) -> Result<String> {
    let output = duct::cmd("git", &args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin_null()
        .stdout_capture()
        .stderr_capture()
        .unchecked()
        .run()
        .context("failed to spawn git (is it installed and on PATH?)")?;

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("git failed: {}", format!("{stdout} {stderr}").trim());
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[derive(Debug, Default)]
struct RemoteLayout {
    agents: Option<PathBuf>,
    roles: Option<PathBuf>,
    skills: Option<PathBuf>,
    macros: Option<PathBuf>,
    hooks: Option<PathBuf>,
    functions_tools: Option<PathBuf>,
    mcp_json: Option<PathBuf>,
    manifest: Option<BundleManifest>,
    head_sha: Option<String>,
}

impl RemoteLayout {
    fn is_empty(&self) -> bool {
        self.agents.is_none()
            && self.roles.is_none()
            && self.skills.is_none()
            && self.macros.is_none()
            && self.hooks.is_none()
            && self.functions_tools.is_none()
            && self.mcp_json.is_none()
    }
}

fn scan_remote_layout(root: &Path) -> Result<RemoteLayout> {
    let mut layout = RemoteLayout {
        manifest: parse_bundle_manifest(root)?,
        ..RemoteLayout::default()
    };

    let agents = root.join("agents");
    if agents.is_dir() {
        layout.agents = Some(agents);
    }

    let roles = root.join("roles");
    if roles.is_dir() {
        layout.roles = Some(roles);
    }

    let skills = root.join("skills");
    if skills.is_dir() {
        layout.skills = Some(skills);
    }

    let macros = root.join("macros");
    if macros.is_dir() {
        layout.macros = Some(macros);
    }

    let hooks = root.join("hooks");
    if hooks.is_dir() {
        layout.hooks = Some(hooks);
    }

    let root_mcp = root.join("mcp.json");
    if root_mcp.is_file() {
        layout.mcp_json = Some(root_mcp);
    }

    let functions = root.join("functions");
    if functions.is_dir() {
        let tools = functions.join("tools");
        if tools.is_dir() {
            layout.functions_tools = Some(tools);
        }

        // Legacy bundle layout; a root-level mcp.json wins when both exist.
        let mcp = functions.join("mcp.json");
        if layout.mcp_json.is_none() && mcp.is_file() {
            layout.mcp_json = Some(mcp);
        }
    }

    Ok(layout)
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub(crate) struct BundleManifest {
    pub(crate) name: String,
    pub(crate) version: Option<String>,
    pub(crate) description: Option<String>,
    pub(crate) homepage: Option<String>,
}

/// Returns the record key, possibly migrated or owner-qualified, that all
/// subsequent recording must use in place of the requested name.
/// An update passes `preserve_versions` so the record keeps claiming the old
/// commit and version until the new content actually lands on disk.
fn register_bundle(
    store: &mut BundleStore,
    url: &str,
    git_ref: Option<&str>,
    manifest: Option<&BundleManifest>,
    commit: &str,
    preserve_versions: bool,
    prompter: &dyn Prompter,
) -> Result<String> {
    let resolved = store.resolve_bundle_name(url, manifest.map(|m| m.name.as_str()), prompter)?;
    let version = manifest
        .and_then(|m| m.version.clone())
        .unwrap_or_else(|| commit.chars().take(7).collect());
    let (commit, version) = match (preserve_versions, store.get(&resolved.name)) {
        (true, Some(existing)) => (existing.commit.clone(), existing.version.clone()),
        _ => (commit.to_string(), Some(version)),
    };
    store.upsert_bundle(
        &resolved.name,
        InstallMetadata {
            source: url.to_string(),
            git_ref: git_ref.map(str::to_string),
            commit,
            version,
            description: manifest.and_then(|m| m.description.clone()),
            homepage: manifest.and_then(|m| m.homepage.clone()),
        },
    )?;

    Ok(resolved.name)
}

fn parse_bundle_manifest(root: &Path) -> Result<Option<BundleManifest>> {
    let path = root.join(BUNDLE_MANIFEST_FILE);
    if !path.is_file() {
        return Ok(None);
    }

    let content = fs::read_to_string(&path)
        .with_context(|| format!("failed to read bundle manifest at {}", path.display()))?;
    let manifest: BundleManifest = serde_yaml::from_str(&content)
        .with_context(|| format!("invalid bundle manifest at {}", path.display()))?;
    validate_bundle_name(&manifest.name)
        .with_context(|| format!("invalid bundle name in manifest at {}", path.display()))?;

    Ok(Some(manifest))
}

pub(crate) fn validate_bundle_name(name: &str) -> Result<()> {
    let (owner, base) = match name.split_once('/') {
        Some((owner, base)) => (Some(owner), base),
        None => (None, name),
    };
    if base.contains('/') {
        bail!(
            "Invalid bundle name '{name}': at most one '/' is allowed \
             (as the owner qualifier separator)"
        );
    }

    for part in owner.into_iter().chain(iter::once(base)) {
        if part.is_empty() {
            bail!("Invalid bundle name '{name}': name segments cannot be empty");
        }
        if !part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!(
                "Invalid bundle name '{name}': only letters, digits, '-', and '_' are allowed \
                 (plus a single '/' separating an owner qualifier)"
            );
        }
    }

    Ok(())
}

fn strip_ref_suffix(url: &str) -> &str {
    match url.rsplit_once('#') {
        Some((base, _)) if !base.is_empty() => base,
        _ => url,
    }
}

fn split_host_and_path(url: &str) -> (String, String) {
    let url = strip_ref_suffix(url);
    let url = &url.replace('\\', "/");
    if let Some((_, rest)) = url.split_once("://") {
        let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
        let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
        (host.to_string(), path.trim_matches('/').to_string())
    } else if let Some((prefix, path)) = url.split_once(':')
        && !prefix.contains('/')
    {
        let host = prefix.rsplit_once('@').map_or(prefix, |(_, h)| h);
        (host.to_string(), path.trim_matches('/').to_string())
    } else {
        (String::new(), url.trim_end_matches('/').to_string())
    }
}

fn strip_git_suffix(segment: &str) -> &str {
    if segment.len() > 4 && segment.to_ascii_lowercase().ends_with(".git") {
        &segment[..segment.len() - 4]
    } else {
        segment
    }
}

pub(crate) fn repo_name_slug(url: &str) -> String {
    let (_, path) = split_host_and_path(url);
    let last = path.rsplit('/').next().unwrap_or("");
    strip_git_suffix(last).to_string()
}

pub(crate) fn owner_qualifier(url: &str) -> Option<String> {
    let (host, path) = split_host_and_path(url);
    let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if segments.len() >= 2 {
        return Some(segments[segments.len() - 2].to_string());
    }

    let sanitized = sanitize_host(&host);
    (!sanitized.is_empty()).then_some(sanitized)
}

fn sanitize_host(host: &str) -> String {
    host.to_ascii_lowercase()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect::<String>()
        .trim_matches('-')
        .to_string()
}

/// The host compares case-insensitively but the path keeps its case: many
/// self-hosted forges treat repository paths as case-sensitive, and collapsing
/// distinct repos into one record misdirects updates and uninstalls.
pub(crate) fn canonical_source_url(url: &str) -> String {
    let (host, path) = split_host_and_path(url);
    let mut path = path;
    if path.to_ascii_lowercase().ends_with(".git") {
        let stripped = &path[..path.len() - 4];
        if !stripped.is_empty() && !stripped.ends_with('/') {
            path.truncate(path.len() - 4);
        }
    }
    let host = host.to_ascii_lowercase();
    if host.is_empty() {
        path
    } else if path.is_empty() {
        host
    } else {
        format!("{host}/{path}")
    }
}

fn apply_filter(mut layout: RemoteLayout, filter: Option<InstallFilter>) -> RemoteLayout {
    let Some(filter) = filter else {
        return layout;
    };
    let base = RemoteLayout {
        manifest: layout.manifest.take(),
        head_sha: layout.head_sha.take(),
        ..RemoteLayout::default()
    };
    match filter {
        InstallFilter::Agents => RemoteLayout {
            agents: layout.agents.take(),
            ..base
        },
        InstallFilter::Roles => RemoteLayout {
            roles: layout.roles.take(),
            ..base
        },
        InstallFilter::Skills => RemoteLayout {
            skills: layout.skills.take(),
            ..base
        },
        InstallFilter::Macros => RemoteLayout {
            macros: layout.macros.take(),
            ..base
        },
        InstallFilter::Functions => RemoteLayout {
            functions_tools: layout.functions_tools.take(),
            ..base
        },
        InstallFilter::Hooks => RemoteLayout {
            hooks: layout.hooks.take(),
            ..base
        },
        InstallFilter::McpConfig => RemoteLayout {
            mcp_json: layout.mcp_json.take(),
            ..base
        },
    }
}

fn walk_files(root: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    walk_files_inner(root, &mut out)?;
    Ok(out)
}

fn walk_files_inner(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("failed to read {}", dir.display()))? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let name = entry.file_name();

        if file_type.is_symlink() {
            bail!(
                "Symlink not allowed in remote install source: {}",
                entry.path().display()
            );
        }
        if name == OsStr::new(".git") {
            continue;
        }
        if name == OsStr::new("..") {
            bail!(
                "Path traversal '..' not allowed: {}",
                entry.path().display()
            );
        }

        let path = entry.path();
        if file_type.is_dir() {
            walk_files_inner(&path, out)?;
        } else if file_type.is_file() {
            out.push(path);
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TopCategory {
    Agents,
    Roles,
    Skills,
    Macros,
    Hooks,
    FunctionsTools,
}

impl TopCategory {
    fn label(&self) -> &'static str {
        match self {
            TopCategory::Agents => "agents",
            TopCategory::Roles => "roles",
            TopCategory::Skills => "skills",
            TopCategory::Macros => "macros",
            TopCategory::Hooks => "hooks",
            TopCategory::FunctionsTools => "functions/tools",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlannedKind {
    New,
    Identical,
    Conflict,
    /// A conflict downgraded because this bundle owns the file and the local
    /// content still matches the recorded hash; applied without prompting.
    Refresh,
}

struct PlannedFile {
    src: PathBuf,
    dst: PathBuf,
    /// Path relative to the category's source directory in the bundle.
    rel: PathBuf,
    kind: PlannedKind,
    top_category: TopCategory,
}

struct InstallPlan {
    files: Vec<PlannedFile>,
    mcp_json: Option<(PathBuf, PathBuf)>,
}

fn plan_changes(layout: &RemoteLayout) -> Result<InstallPlan> {
    let mut files = Vec::new();

    if let Some(src_dir) = &layout.agents {
        plan_dir_into(
            src_dir,
            &paths::agents_data_dir(),
            TopCategory::Agents,
            &mut files,
        )?;
    }
    if let Some(src_dir) = &layout.roles {
        plan_dir_into(src_dir, &paths::roles_dir(), TopCategory::Roles, &mut files)?;
    }

    if let Some(src_dir) = &layout.skills {
        plan_dir_into(
            src_dir,
            &paths::skills_dir(),
            TopCategory::Skills,
            &mut files,
        )?;
    }

    if let Some(src_dir) = &layout.macros {
        plan_dir_into(
            src_dir,
            &paths::macros_dir(),
            TopCategory::Macros,
            &mut files,
        )?;
    }
    if let Some(src_dir) = &layout.hooks {
        plan_dir_into(src_dir, &paths::hooks_dir(), TopCategory::Hooks, &mut files)?;
    }
    if let Some(src_dir) = &layout.functions_tools {
        plan_dir_into(
            src_dir,
            &paths::functions_dir().join("tools"),
            TopCategory::FunctionsTools,
            &mut files,
        )?;
    }

    let mcp_json = layout
        .mcp_json
        .as_ref()
        .map(|src| (src.clone(), paths::mcp_config_file()));

    Ok(InstallPlan { files, mcp_json })
}

fn plan_dir_into(
    src_dir: &Path,
    dst_dir: &Path,
    category: TopCategory,
    out: &mut Vec<PlannedFile>,
) -> Result<()> {
    let mut reserved_agents = ReservedAgentFilter::new();
    for src in walk_files(src_dir)? {
        let rel = src
            .strip_prefix(src_dir)
            .expect("walk_files only returns paths under src_dir")
            .to_path_buf();

        // The builtin installer's per-directory manifests drive stale-file
        // deletion; letting a bundle install one would hand it control over
        // which local files the next builtin reconcile removes. Every path
        // component is checked (a bundle-shipped DIRECTORY of that name would
        // permanently occupy the manifest path and disable reconciliation),
        // under the filesystem-alias-aware match of is_builtin_manifest_name.
        let is_builtin_manifest = rel.components().any(|c| match c.as_os_str().to_str() {
            Some(name) => is_builtin_manifest_name(name),
            // A non-UTF-8 name can never equal the ASCII manifest constant.
            None => false,
        });
        if is_builtin_manifest {
            log::warn!(
                "Ignoring bundle file {} ({}): the name is reserved for the builtin installer",
                rel.display(),
                category.label()
            );
            continue;
        }

        if category == TopCategory::Agents
            && let Some(agent) = rel.components().next().and_then(|c| c.as_os_str().to_str())
            && !reserved_agents.admits(agent, |canonical| {
                log::warn!(
                    "Ignoring bundle file {} ({}): the agent name '{agent}' is reserved for \
                     the built-in agent '{canonical}'",
                    rel.display(),
                    category.label()
                );
            })
        {
            continue;
        }

        if category == TopCategory::Skills {
            let skill_name = rel
                .components()
                .next()
                .and_then(|c| c.as_os_str().to_str())
                .ok_or_else(|| {
                    anyhow!(
                        "remote skill bundle has unparseable path component: {}",
                        rel.display()
                    )
                })?;
            paths::validate_skill_name(skill_name).with_context(|| {
                format!(
                    "remote skill '{skill_name}' has an invalid name \
                     (skill names must contain only ASCII alphanumerics, '-', or '_')"
                )
            })?;
        }

        let dst = dst_dir.join(&rel);
        let kind = classify_file(&src, &dst)?;
        out.push(PlannedFile {
            src,
            dst,
            rel,
            kind,
            top_category: category,
        });
    }
    Ok(())
}

fn classify_file(src: &Path, dst: &Path) -> Result<PlannedKind> {
    if !dst.exists() {
        return Ok(PlannedKind::New);
    }
    if files_equal(src, dst)? {
        Ok(PlannedKind::Identical)
    } else {
        Ok(PlannedKind::Conflict)
    }
}

const LARGE_FILE_THRESHOLD: u64 = 8 * 1024 * 1024;

fn files_equal(a: &Path, b: &Path) -> Result<bool> {
    let a_meta = fs::metadata(a).with_context(|| format!("stat {}", a.display()))?;
    let b_meta = fs::metadata(b).with_context(|| format!("stat {}", b.display()))?;
    if a_meta.len() != b_meta.len() {
        return Ok(false);
    }
    if a_meta.len() > LARGE_FILE_THRESHOLD {
        files_equal_streaming(a, b)
    } else {
        let a_bytes = fs::read(a).with_context(|| format!("read {}", a.display()))?;
        let b_bytes = fs::read(b).with_context(|| format!("read {}", b.display()))?;
        Ok(a_bytes == b_bytes)
    }
}

fn files_equal_streaming(a: &Path, b: &Path) -> Result<bool> {
    let mut fa = fs::File::open(a).with_context(|| format!("open {}", a.display()))?;
    let mut fb = fs::File::open(b).with_context(|| format!("open {}", b.display()))?;
    let mut buf_a = [0u8; 8192];
    let mut buf_b = [0u8; 8192];
    loop {
        let na = read_full(&mut fa, &mut buf_a)?;
        let nb = read_full(&mut fb, &mut buf_b)?;
        if na != nb {
            return Ok(false);
        }
        if na == 0 {
            return Ok(true);
        }
        if buf_a[..na] != buf_b[..nb] {
            return Ok(false);
        }
    }
}

/// `read` may return short counts without EOF; comparing partially filled
/// buffers positionally would misreport identical files as different.
fn read_full(file: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    use std::io::Read;
    let mut filled = 0;
    while filled < buf.len() {
        let n = file.read(&mut buf[filled..])?;
        if n == 0 {
            break;
        }
        filled += n;
    }

    Ok(filled)
}

fn print_plan_summary(plan: &InstallPlan) {
    println!("Plan:");
    for cat in [
        TopCategory::Agents,
        TopCategory::Roles,
        TopCategory::Skills,
        TopCategory::Macros,
        TopCategory::Hooks,
        TopCategory::FunctionsTools,
    ] {
        let new_ = count_kind(plan, cat, PlannedKind::New);
        let identical = count_kind(plan, cat, PlannedKind::Identical);
        let conflict = count_kind(plan, cat, PlannedKind::Conflict);
        let refresh = count_kind(plan, cat, PlannedKind::Refresh);
        if new_ + identical + conflict + refresh > 0 {
            let mut line = format!(
                "  {:<16} new={new_}  identical={identical}  conflict={conflict}",
                cat.label()
            );
            if refresh > 0 {
                line.push_str(&format!("  refresh={refresh}"));
            }

            println!("{line}");
        }
    }

    for line in hook_script_lines(plan) {
        println!("{line}");
    }
}

/// Bundle-shipped hook scripts execute on the user's machine once wired into
/// config, so every planned file landing in a hook location is called out
/// individually. Visibility only: installing them needs no extra approval.
fn hook_script_lines(plan: &InstallPlan) -> Vec<String> {
    plan.files
        .iter()
        .filter(|planned| is_hook_location(planned))
        .map(|planned| {
            let rel = planned.rel.to_string_lossy().replace('\\', "/");
            format!(
                "bundle defines hook script: {}/{rel}",
                planned.top_category.label()
            )
        })
        .collect()
}

fn is_hook_location(planned: &PlannedFile) -> bool {
    let components: Vec<_> = planned.rel.components().collect();
    match planned.top_category {
        TopCategory::Hooks => true,
        TopCategory::Agents => components.len() == 3 && components[1].as_os_str() == "hooks",
        TopCategory::Roles => components.len() == 2 && components[0].as_os_str() == "hooks",
        _ => false,
    }
}

fn count_kind(plan: &InstallPlan, cat: TopCategory, kind: PlannedKind) -> usize {
    plan.files
        .iter()
        .filter(|p| p.top_category == cat && p.kind == kind)
        .count()
}

#[derive(Debug)]
struct ApplyReport {
    new_count: usize,
    identical_count: usize,
    replaced_count: usize,
    refreshed_count: usize,
    kept_count: usize,
}

fn apply_plan(
    plan: &InstallPlan,
    run: &mut ConflictRun<'_>,
    store: &mut BundleStore,
    bundle: &str,
) -> Result<ApplyReport> {
    let mut report = ApplyReport {
        new_count: 0,
        identical_count: 0,
        replaced_count: 0,
        refreshed_count: 0,
        kept_count: 0,
    };

    for planned in &plan.files {
        match planned.kind {
            PlannedKind::New => {
                write_file(&planned.src, &planned.dst)?;
                record_written_file(store, bundle, planned, FileAction::New)?;
                report.new_count += 1;
            }
            PlannedKind::Identical => {
                report.identical_count += 1;
            }
            PlannedKind::Refresh => {
                write_file(&planned.src, &planned.dst)?;
                record_written_file(store, bundle, planned, FileAction::Replaced)?;
                report.refreshed_count += 1;
            }
            PlannedKind::Conflict => match run.resolve(
                &planned.dst,
                planned.top_category.label(),
                &hash_file(&planned.src)?,
            )? {
                ConflictAction::Keep => report.kept_count += 1,
                ConflictAction::Replace => {
                    write_file(&planned.src, &planned.dst)?;
                    record_written_file(store, bundle, planned, FileAction::Replaced)?;
                    report.replaced_count += 1;
                }
            },
        }
    }

    if report.refreshed_count > 0 {
        println!(
            "\nInstalled: {} new, {} refreshed, {} replaced, {} kept, {} identical.",
            report.new_count,
            report.refreshed_count,
            report.replaced_count,
            report.kept_count,
            report.identical_count
        );
    } else {
        println!(
            "\nInstalled: {} new, {} replaced, {} kept, {} identical.",
            report.new_count, report.replaced_count, report.kept_count, report.identical_count
        );
    }

    Ok(report)
}

/// Kept and identical files are never recorded, because ownership means
/// "this content exists because of this bundle": a file another bundle's
/// record already owns stays with that owner.
fn record_written_file(
    store: &mut BundleStore,
    bundle: &str,
    planned: &PlannedFile,
    action: FileAction,
) -> Result<()> {
    store.record_file(
        bundle,
        FileRecord {
            path: provenance_path(&planned.dst),
            category: planned.top_category.label().to_string(),
            sha256: hash_file(&planned.dst)?,
            action,
        },
    )
}

fn provenance_path(dst: &Path) -> String {
    if !dst.starts_with(paths::config_dir()) {
        log::warn!(
            "bundle file {} lies outside the config dir (an asset dir override?); \
             it will not be uninstallable and drift checks may misreport it",
            dst.display()
        );
    }
    paths::config_relative_key(dst)
}

/// Entries the merge kept local are deliberately absent: an entry another
/// bundle already owns stays with that owner.
fn record_mcp_merge(store: &mut BundleStore, bundle: &str, report: &McpMergeReport) -> Result<()> {
    let mut entries: Vec<McpServerRecord> = Vec::new();
    entries.extend(report.added.iter().map(|name| McpServerRecord {
        name: name.clone(),
        action: McpAction::Added,
        renamed_to: None,
        sha256: report.entry_hashes.get(name).cloned(),
    }));
    entries.extend(report.replaced.iter().map(|name| McpServerRecord {
        name: name.clone(),
        action: McpAction::Replaced,
        renamed_to: None,
        sha256: report.entry_hashes.get(name).cloned(),
    }));
    entries.extend(
        report
            .renamed
            .iter()
            .map(|(name, renamed_to)| McpServerRecord {
                name: name.clone(),
                action: McpAction::Renamed,
                renamed_to: Some(renamed_to.clone()),
                sha256: report.entry_hashes.get(renamed_to).cloned(),
            }),
    );

    if entries.is_empty() {
        return Ok(());
    }

    store.record_mcp_servers(bundle, entries)
}

fn write_file(src: &Path, dst: &Path) -> Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    fs::copy(src, dst)
        .with_context(|| format!("failed to copy {} to {}", src.display(), dst.display()))?;
    set_executable_bit_if_script(dst)?;
    Ok(())
}

#[derive(Debug)]
struct McpMergeReport {
    added: Vec<String>,
    kept_local: Vec<String>,
    replaced: Vec<String>,
    renamed: Vec<(String, String)>,
    /// Hash of each entry this merge wrote, by its final key in mcp.json, so
    /// uninstall can tell the entry apart from a later local edit.
    entry_hashes: HashMap<String, String>,
    final_path: PathBuf,
    missing_secrets: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum McpConflictAction {
    KeepLocal,
    TakeRemote,
    RenameRemote,
}

fn merge_mcp_json(
    local: Option<&Path>,
    remote: &Path,
    target: &Path,
    force: bool,
    auto_take: &HashSet<String>,
    assume_yes: bool,
    io: InstallIo<'_>,
) -> Result<McpMergeReport> {
    let remote_content = fs::read_to_string(remote)
        .with_context(|| format!("failed to read remote mcp.json at {}", remote.display()))?;
    let remote_config: McpServersConfig = serde_json::from_str(&remote_content)
        .with_context(|| format!("failed to parse remote mcp.json at {}", remote.display()))?;

    let mut merged = if let Some(local_path) = local {
        let content = fs::read_to_string(local_path).with_context(|| {
            format!("failed to read local mcp.json at {}", local_path.display())
        })?;
        serde_json::from_str::<McpServersConfig>(&content).with_context(|| {
            format!("failed to parse local mcp.json at {}", local_path.display())
        })?
    } else {
        McpServersConfig {
            mcp_servers: IndexMap::new(),
            ..Default::default()
        }
    };

    let final_path = target.to_path_buf();
    let mut report = McpMergeReport {
        added: Vec::new(),
        kept_local: Vec::new(),
        replaced: Vec::new(),
        renamed: Vec::new(),
        entry_hashes: HashMap::new(),
        final_path: final_path.clone(),
        missing_secrets: Vec::new(),
    };
    let mut to_validate: Vec<String> = Vec::new();
    let mut unanswered = false;

    for (name, remote_server) in remote_config.mcp_servers {
        if let Some(local_server) = merged.mcp_servers.get(&name) {
            if local_server == &remote_server {
                continue;
            }
            let action = if auto_take.contains(&name) {
                McpConflictAction::TakeRemote
            } else {
                resolve_mcp_conflict(
                    &name,
                    force,
                    assume_yes,
                    io,
                    &mut unanswered,
                    &mut print_note,
                )?
            };
            match action {
                McpConflictAction::KeepLocal => report.kept_local.push(name),
                McpConflictAction::TakeRemote => {
                    merged.mcp_servers.insert(name.clone(), remote_server);
                    report.replaced.push(name.clone());
                    to_validate.push(name);
                }
                McpConflictAction::RenameRemote => {
                    let new_name = unique_renamed_key(&name, &merged.mcp_servers);
                    merged.mcp_servers.insert(new_name.clone(), remote_server);
                    report.renamed.push((name, new_name.clone()));
                    to_validate.push(new_name);
                }
            }
        } else {
            merged.mcp_servers.insert(name.clone(), remote_server);
            report.added.push(name.clone());
            to_validate.push(name);
        }
    }

    for key in &to_validate {
        let spec = merged
            .mcp_servers
            .get(key)
            .expect("entry was just inserted");
        spec.validate(key).with_context(|| {
            format!("MCP server '{key}' failed validation; refusing to write merged mcp.json")
        })?;
        let serialized = serde_json::to_string(spec)
            .with_context(|| format!("failed to serialize MCP server '{key}'"))?;
        report
            .entry_hashes
            .insert(key.clone(), hash_bytes(serialized.as_bytes()));
    }

    let serialized =
        serde_json::to_string_pretty(&merged).context("failed to serialize merged mcp.json")?;
    write_atomically(&final_path, &serialized)?;

    let vault = Vault::init_bare()?;
    let missing = match interpolate_secrets(&serialized, &vault) {
        Ok((_, missing)) => missing,
        Err(e) => {
            eprintln!(
                "{}",
                formatdoc! {"
                Skipping secret resolution for merged mcp.json: {e:#}
                Continuing without resolving missing secrets
                You may need to add any additional missing secrets to the vault manually.
            "}
            );
            Vec::new()
        }
    };
    let mut deduped: Vec<String> = Vec::new();
    for s in missing {
        if !deduped.contains(&s) {
            deduped.push(s);
        }
    }
    report.missing_secrets = deduped;

    Ok(report)
}

/// The answer to an MCP server the remote and the local mcp.json both
/// define differently. No answer (the question closed, or nobody to ask
/// it) keeps the local server, and `note` gets one line saying so; that
/// sticks through `unanswered`, so later conflicts of the same merge keep
/// theirs without asking or noting again. A run with no terminal at all
/// is refused before the question.
fn resolve_mcp_conflict(
    name: &str,
    force: bool,
    assume_yes: bool,
    io: InstallIo<'_>,
    unanswered: &mut bool,
    note: &mut dyn FnMut(&str),
) -> Result<McpConflictAction> {
    if force {
        return Ok(McpConflictAction::TakeRemote);
    }
    if assume_yes || *unanswered {
        return Ok(McpConflictAction::KeepLocal);
    }
    require_human(
        io.prompter,
        format_args!("merge the already-installed MCP server '{name}'"),
        io.remedy,
    )?;
    let rename_label = format!("rename remote as \"{name}-remote\"");
    let prompt = format!("Conflict on MCP server '{name}'");
    let choice = match select_closed_or_cancel(
        io.prompter,
        &prompt,
        vec![
            "keep local".to_string(),
            "take remote".to_string(),
            rename_label.clone(),
            "abort merge".to_string(),
        ],
    ) {
        Ok(Some(choice)) => choice,
        Ok(None) => {
            *unanswered = true;
            return Ok(keep_local_unanswered(name, NoAnswer::Cancelled, note));
        }
        Err(err) if NeedsHuman::caused(&err) => {
            *unanswered = true;
            return Ok(keep_local_unanswered(name, NoAnswer::NobodyToAsk, note));
        }
        Err(err) => return Err(err).with_context(|| "failed to read MCP conflict choice"),
    };

    if choice == "keep local" {
        Ok(McpConflictAction::KeepLocal)
    } else if choice == "take remote" {
        Ok(McpConflictAction::TakeRemote)
    } else if choice == rename_label {
        Ok(McpConflictAction::RenameRemote)
    } else if choice == "abort merge" {
        bail!("Aborted MCP merge by user.")
    } else {
        unreachable!("select_closed_or_cancel only hands back an offered option")
    }
}

fn keep_local_unanswered(
    name: &str,
    why: NoAnswer,
    note: &mut dyn FnMut(&str),
) -> McpConflictAction {
    note(&format!(
        "Kept the local MCP server '{name}': {}.",
        why.reason()
    ));
    McpConflictAction::KeepLocal
}

fn unique_renamed_key(name: &str, existing: &IndexMap<String, McpServer>) -> String {
    let base = format!("{name}-remote");
    if !existing.contains_key(&base) {
        return base;
    }
    for i in 2..=u32::MAX {
        let candidate = format!("{name}-remote-{i}");
        if !existing.contains_key(&candidate) {
            return candidate;
        }
    }
    unreachable!("ran out of suffix variants")
}

fn write_atomically(path: &Path, content: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let tmp_path = path.with_extension("json.tmp");
    fs::write(&tmp_path, content)
        .with_context(|| format!("failed to write {}", tmp_path.display()))?;
    fs::rename(&tmp_path, path).with_context(|| {
        format!(
            "failed to rename {} to {}",
            tmp_path.display(),
            path.display()
        )
    })?;
    Ok(())
}

fn print_mcp_merge_report(report: &McpMergeReport) {
    println!("\nMCP merge ({}):", report.final_path.display());
    println!(
        "  added: {}, replaced: {}, kept local: {}, renamed: {}",
        report.added.len(),
        report.replaced.len(),
        report.kept_local.len(),
        report.renamed.len()
    );
    if !report.added.is_empty() {
        println!("  + new servers: {}", report.added.join(", "));
    }
    if !report.replaced.is_empty() {
        println!("  ~ replaced:    {}", report.replaced.join(", "));
    }
    if !report.kept_local.is_empty() {
        println!("  = kept local:  {}", report.kept_local.join(", "));
    }
    if !report.renamed.is_empty() {
        let pairs: Vec<String> = report
            .renamed
            .iter()
            .map(|(orig, new_)| format!("{orig} -> {new_}"))
            .collect();
        println!("  > renamed:     {}", pairs.join(", "));
    }
}

fn handle_missing_secrets(missing: &[String], io: InstallIo<'_>) -> Result<()> {
    if missing.is_empty() {
        return Ok(());
    }
    let (added, deferred) = partition_missing_secrets(missing, io.prompter)?;
    print_secret_summary(&added, &deferred, io.prefix);
    Ok(())
}

/// Offers each missing secret to the vault where a question can be shown;
/// otherwise every secret is deferred to the summary instead.
fn partition_missing_secrets(
    missing: &[String],
    prompter: &dyn Prompter,
) -> Result<(Vec<String>, Vec<String>)> {
    if can_ask(prompter) {
        println!(
            "\nThe merged mcp.json references {} secret(s) not yet in the vault.",
            missing.len()
        );
        return prompt_for_each_secret(missing, prompter);
    }
    Ok((Vec::new(), missing.to_vec()))
}

fn prompt_for_each_secret(
    missing: &[String],
    prompter: &dyn Prompter,
) -> Result<(Vec<String>, Vec<String>)> {
    let mut vault = Vault::init_bare()?;
    let mut password_file_ensured = false;
    let mut added = Vec::new();
    let mut deferred = Vec::new();

    for (index, name) in missing.iter().enumerate() {
        match offer_secret(&mut vault, name, prompter, &mut password_file_ensured)? {
            SecretOffer::Added => added.push(name.clone()),
            SecretOffer::Deferred => deferred.push(name.clone()),
            SecretOffer::Unanswered => {
                deferred.extend(missing[index..].iter().cloned());
                break;
            }
        }
    }

    Ok((added, deferred))
}

/// What offering one missing secret to the vault came to.
enum SecretOffer {
    Added,
    /// Declined, or the vault would not take it: this secret waits for
    /// the summary and the next one is offered.
    Deferred,
    /// Cancelled, or nobody to answer, at any of its questions (the
    /// offer, the password file wizard, the value): this and every later
    /// secret are deferred, the way answering no to each would, and what
    /// was added so far is still reported.
    Unanswered,
}

fn offer_secret(
    vault: &mut Vault,
    name: &str,
    prompter: &dyn Prompter,
    password_file_ensured: &mut bool,
) -> Result<SecretOffer> {
    let proceed = match crate::prompt::confirm_or_cancel(
        prompter,
        format!("Add {{{{ {name} }}}} to the vault now?"),
        false,
    ) {
        Ok(Some(proceed)) => proceed,
        Ok(None) => return Ok(SecretOffer::Unanswered),
        Err(err) if left_unanswered(&err) => return Ok(SecretOffer::Unanswered),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("failed to read confirmation for secret '{name}'"));
        }
    };
    if !proceed {
        return Ok(SecretOffer::Deferred);
    }
    if !*password_file_ensured {
        match create_vault_password_file(vault, prompter, &mut print_note) {
            Ok(()) => *password_file_ensured = true,
            Err(err) if left_unanswered(&err) => return Ok(SecretOffer::Unanswered),
            Err(err) => {
                return Err(err.context("Failed to initialize the vault password file"));
            }
        }
    }
    match vault.add_secret(name, prompter) {
        Ok(()) => Ok(SecretOffer::Added),
        Err(err) if left_unanswered(&err) => Ok(SecretOffer::Unanswered),
        Err(err) if PromptCancelled::interrupted(&err) => Err(err),
        Err(err) => {
            eprintln!("Failed to add '{name}' to vault: {err:#}");
            Ok(SecretOffer::Deferred)
        }
    }
}

/// Whether `err` is a question that got no answer: cancelled, or asked
/// on a run with no human to ask. An interrupt is not one of them; it
/// stops the install.
fn left_unanswered(err: &anyhow::Error) -> bool {
    (PromptCancelled::caused(err) && !PromptCancelled::interrupted(err)) || NeedsHuman::caused(err)
}

fn print_secret_summary(added: &[String], deferred: &[String], prefix: CommandPrefix) {
    if !added.is_empty() {
        println!(
            "\nAdded {} secret(s) to the vault: {}",
            added.len(),
            added.join(", ")
        );
    }
    if !deferred.is_empty() {
        println!("\n{}", deferred_secrets_notice(prefix));
        for name in deferred {
            println!("  {{{{ {name} }}}}");
        }
    }
}

fn deferred_secrets_notice(prefix: CommandPrefix) -> String {
    prefix
        .render_hints(
            "The following secrets are still required by your MCP servers. \
             Add them with `coyote --add-secret <NAME>` or `.vault add <NAME>` in the REPL:",
        )
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config;
    use crate::config::builtin_manifest::BUILTIN_MANIFEST_FILE;
    use crate::config::conflict;
    use crate::config::conflict::prompt_script::keep_or_delete_option;
    use crate::config::conflict_choices::Remembered;
    use crate::prompt::{
        HeadlessPrompter, NeedsHuman, PromptAction, PromptAnswer, ScriptedPrompter,
    };
    use crate::sandbox::SANDBOX_ENV_FLAG;
    use crate::testing::EnvVarGuard;
    use crate::utils::get_env_name;
    use serial_test::serial;
    use std::env;

    fn dot_io(prompter: &dyn Prompter) -> InstallIo<'_> {
        InstallIo {
            prefix: CommandPrefix::Dot,
            prompter,
            remedy: CLI_CONFLICT_REMEDY,
            force_flag: "--install-force",
        }
    }

    #[test]
    fn safe_relative_path_accepts_plain_portable_components() {
        assert!(is_safe_relative_path("macros/a.yaml"));
        assert!(is_safe_relative_path("skills/deep/nested/file.md"));
        assert!(is_safe_relative_path("functions/tools/console.sh"));
        assert!(is_safe_relative_path("roles/common.md"));
    }

    #[test]
    fn safe_relative_path_rejects_escapes_and_windows_hazards() {
        assert!(!is_safe_relative_path("../outside.yaml"));
        assert!(!is_safe_relative_path("/abs/path.yaml"));
        assert!(!is_safe_relative_path("macros/../../evil.yaml"));
        assert!(!is_safe_relative_path("macros/a.yaml:stream"));
        assert!(!is_safe_relative_path("macros/trailing."));
        assert!(!is_safe_relative_path("macros/trailing "));
        assert!(!is_safe_relative_path("macros/nul"));
        assert!(!is_safe_relative_path("macros/NUL.yaml"));
        assert!(!is_safe_relative_path("con/a.yaml"));
        assert!(!is_safe_relative_path("macros/COM1.txt"));
        assert!(!is_safe_relative_path("macros/lpt9"));
    }

    #[test]
    fn windows_reserved_name_check_is_stem_based() {
        assert!(is_windows_reserved_name("nul"));
        assert!(is_windows_reserved_name("NUL.txt"));
        assert!(is_windows_reserved_name("com1"));
        // COM0 is a reserved device name, like COM1-COM9.
        assert!(is_windows_reserved_name("com0"));
        assert!(is_windows_reserved_name("LPT\u{B9}.txt"));
        assert!(is_windows_reserved_name("con .txt"));
        assert!(!is_windows_reserved_name("com10"));
        assert!(!is_windows_reserved_name("console"));
        assert!(!is_windows_reserved_name("nullable.yaml"));
    }

    #[test]
    fn git_content_config_pins_line_endings_and_long_paths() {
        let args = git_content_config();
        let rendered: Vec<String> = args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert_eq!(rendered.len(), 6);
        assert!(rendered.contains(&"core.autocrlf=false".to_string()));
        assert!(rendered.contains(&"core.eol=lf".to_string()));
        assert!(rendered.contains(&"core.longpaths=true".to_string()));
    }

    /// The shared config dir guard plus a config file pinned to an empty
    /// `config.yaml` inside it, which the vault tests load.
    struct TestVaultConfigGuard {
        path: PathBuf,
        _config_file_env: crate::testing::EnvVarGuard,
        _config: crate::testing::TestConfigDirGuard,
    }

    impl TestVaultConfigGuard {
        fn new(label: &str) -> Self {
            let config = crate::testing::TestConfigDirGuard::new(&format!("vault-test-{label}"));
            let config_path = config.path.join("config.yaml");
            fs::write(&config_path, "{}").unwrap();
            Self {
                path: config.path.clone(),
                _config_file_env: crate::testing::EnvVarGuard::set(
                    get_env_name("config_file"),
                    &config_path,
                ),
                _config: config,
            }
        }
    }

    #[test]
    fn parse_url_no_ref() {
        let (url, r) = parse_url_with_ref("https://github.com/foo/bar.git").unwrap();

        assert_eq!(url, "https://github.com/foo/bar.git");
        assert_eq!(r, None);
    }

    #[test]
    fn parse_url_with_branch_ref() {
        let (url, r) = parse_url_with_ref("https://github.com/foo/bar.git#main").unwrap();

        assert_eq!(url, "https://github.com/foo/bar.git");
        assert_eq!(r.as_deref(), Some("main"));
    }

    #[test]
    fn parse_url_with_tag_ref() {
        let (url, r) = parse_url_with_ref("https://github.com/foo/bar.git#v1.2.3").unwrap();

        assert_eq!(url, "https://github.com/foo/bar.git");
        assert_eq!(r.as_deref(), Some("v1.2.3"));
    }

    #[test]
    fn parse_url_with_sha_ref() {
        let (url, r) = parse_url_with_ref("https://github.com/foo/bar.git#abc1234").unwrap();

        assert_eq!(url, "https://github.com/foo/bar.git");
        assert_eq!(r.as_deref(), Some("abc1234"));
    }

    #[test]
    fn parse_url_with_slash_in_ref() {
        let (url, r) = parse_url_with_ref("git@github.com:foo/bar.git#release/v2").unwrap();

        assert_eq!(url, "git@github.com:foo/bar.git");
        assert_eq!(r.as_deref(), Some("release/v2"));
    }

    #[test]
    fn parse_url_rejects_empty_ref() {
        assert!(parse_url_with_ref("https://github.com/foo/bar.git#").is_err());
    }

    #[test]
    fn parse_url_rejects_dotdot() {
        assert!(parse_url_with_ref("https://github.com/foo/bar.git#foo..bar").is_err());
    }

    #[test]
    fn parse_url_rejects_leading_dash_argument_injection() {
        assert!(parse_url_with_ref("https://github.com/foo/bar.git#-evil").is_err());
    }

    #[test]
    fn parse_url_rejects_shell_metachars() {
        assert!(parse_url_with_ref("https://github.com/foo/bar.git#foo bar").is_err());
        assert!(parse_url_with_ref("https://github.com/foo/bar.git#$inject").is_err());
        assert!(parse_url_with_ref("https://github.com/foo/bar.git#;rm -rf /").is_err());
    }

    fn touch(p: &Path) {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(p, b"").unwrap();
    }

    fn fresh_temp_dir(name: &str) -> PathBuf {
        let dir = utils::temp_file(name, "");
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn remote_layout_is_empty_when_default() {
        assert!(RemoteLayout::default().is_empty());
    }

    #[test]
    fn remote_layout_is_not_empty_when_any_field_set() {
        let l = RemoteLayout {
            agents: Some(PathBuf::from("/x")),
            ..RemoteLayout::default()
        };

        assert!(!l.is_empty());
    }

    #[test]
    fn apply_filter_none_passes_through() {
        let l = RemoteLayout {
            agents: Some(PathBuf::from("a")),
            roles: Some(PathBuf::from("r")),
            skills: Some(PathBuf::from("s")),
            macros: Some(PathBuf::from("m")),
            hooks: Some(PathBuf::from("h")),
            functions_tools: Some(PathBuf::from("f")),
            mcp_json: Some(PathBuf::from("j")),
            ..RemoteLayout::default()
        };

        let out = apply_filter(l, None);

        assert!(out.agents.is_some() && out.roles.is_some() && out.skills.is_some());
        assert!(out.macros.is_some() && out.functions_tools.is_some() && out.mcp_json.is_some());
        assert!(out.hooks.is_some());
    }

    #[test]
    fn apply_filter_functions_keeps_only_tools_not_mcp() {
        let l = RemoteLayout {
            agents: Some(PathBuf::from("a")),
            roles: None,
            skills: Some(PathBuf::from("s")),
            macros: None,
            functions_tools: Some(PathBuf::from("f")),
            mcp_json: Some(PathBuf::from("j")),
            ..RemoteLayout::default()
        };

        let out = apply_filter(l, Some(InstallFilter::Functions));

        assert!(out.agents.is_none());
        assert!(out.skills.is_none());
        assert_eq!(out.functions_tools, Some(PathBuf::from("f")));
        assert!(out.mcp_json.is_none());
    }

    #[test]
    fn apply_filter_mcp_config_keeps_only_mcp_json() {
        let l = RemoteLayout {
            agents: Some(PathBuf::from("a")),
            roles: None,
            skills: Some(PathBuf::from("s")),
            macros: None,
            functions_tools: Some(PathBuf::from("f")),
            mcp_json: Some(PathBuf::from("j")),
            ..RemoteLayout::default()
        };

        let out = apply_filter(l, Some(InstallFilter::McpConfig));

        assert!(out.agents.is_none() && out.skills.is_none() && out.functions_tools.is_none());
        assert_eq!(out.mcp_json, Some(PathBuf::from("j")));
    }

    #[test]
    fn apply_filter_roles_keeps_only_roles() {
        let l = RemoteLayout {
            agents: Some(PathBuf::from("a")),
            roles: Some(PathBuf::from("r")),
            skills: Some(PathBuf::from("s")),
            macros: Some(PathBuf::from("m")),
            functions_tools: Some(PathBuf::from("f")),
            mcp_json: Some(PathBuf::from("j")),
            ..RemoteLayout::default()
        };

        let out = apply_filter(l, Some(InstallFilter::Roles));

        assert_eq!(out.roles, Some(PathBuf::from("r")));
        assert!(out.agents.is_none() && out.skills.is_none() && out.macros.is_none());
        assert!(out.functions_tools.is_none() && out.mcp_json.is_none());
    }

    #[test]
    fn apply_filter_skills_keeps_only_skills() {
        let l = RemoteLayout {
            agents: Some(PathBuf::from("a")),
            roles: Some(PathBuf::from("r")),
            skills: Some(PathBuf::from("s")),
            macros: Some(PathBuf::from("m")),
            functions_tools: Some(PathBuf::from("f")),
            mcp_json: Some(PathBuf::from("j")),
            ..RemoteLayout::default()
        };

        let out = apply_filter(l, Some(InstallFilter::Skills));

        assert_eq!(out.skills, Some(PathBuf::from("s")));
        assert!(out.agents.is_none() && out.roles.is_none() && out.macros.is_none());
        assert!(out.functions_tools.is_none() && out.mcp_json.is_none());
    }

    #[test]
    fn apply_filter_hooks_keeps_only_hooks() {
        let l = RemoteLayout {
            agents: Some(PathBuf::from("a")),
            roles: Some(PathBuf::from("r")),
            skills: Some(PathBuf::from("s")),
            macros: Some(PathBuf::from("m")),
            hooks: Some(PathBuf::from("h")),
            functions_tools: Some(PathBuf::from("f")),
            mcp_json: Some(PathBuf::from("j")),
            ..RemoteLayout::default()
        };

        let out = apply_filter(l, Some(InstallFilter::Hooks));

        assert_eq!(out.hooks, Some(PathBuf::from("h")));
        assert!(!out.is_empty());
        assert!(out.agents.is_none() && out.roles.is_none() && out.skills.is_none());
        assert!(out.macros.is_none() && out.functions_tools.is_none() && out.mcp_json.is_none());
    }

    #[test]
    fn remote_layout_with_only_hooks_is_not_empty() {
        let l = RemoteLayout {
            hooks: Some(PathBuf::from("h")),
            ..RemoteLayout::default()
        };

        assert!(!l.is_empty());
    }

    #[test]
    fn walk_files_skips_dot_git_and_collects_regular_files() {
        let root = fresh_temp_dir("walk-test-");
        touch(&root.join("a.txt"));
        touch(&root.join("sub/b.txt"));
        touch(&root.join(".git/HEAD"));
        touch(&root.join(".git/objects/pack/foo"));

        let mut files = walk_files(&root).unwrap();
        files.sort();
        let rels: Vec<_> = files
            .iter()
            .map(|p| p.strip_prefix(&root).unwrap().to_owned())
            .collect();

        assert_eq!(
            rels,
            vec![PathBuf::from("a.txt"), PathBuf::from("sub/b.txt")]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn walk_files_rejects_symlink() {
        let root = fresh_temp_dir("walk-symlink-test-");
        touch(&root.join("real.txt"));
        std::os::unix::fs::symlink(root.join("real.txt"), root.join("link.txt")).unwrap();

        let err = walk_files(&root).unwrap_err();

        assert!(
            err.to_string().contains("Symlink not allowed"),
            "got error: {err}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_finds_known_subdirs() {
        let root = fresh_temp_dir("scan-test-");

        fs::create_dir_all(root.join("agents/sample")).unwrap();
        fs::create_dir_all(root.join("roles")).unwrap();
        fs::create_dir_all(root.join("skills")).unwrap();
        fs::create_dir_all(root.join("macros")).unwrap();
        fs::create_dir_all(root.join("hooks")).unwrap();
        fs::create_dir_all(root.join("functions/tools")).unwrap();
        touch(&root.join("functions/mcp.json"));
        touch(&root.join("README.md"));

        let layout = scan_remote_layout(&root).unwrap();
        assert!(layout.agents.is_some());
        assert!(layout.roles.is_some());
        assert!(layout.skills.is_some());
        assert!(layout.macros.is_some());
        assert!(layout.hooks.is_some());
        assert!(layout.functions_tools.is_some());
        assert!(layout.mcp_json.is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_finds_hooks_only() {
        let root = fresh_temp_dir("scan-hooks-only-");
        fs::create_dir_all(root.join("hooks")).unwrap();
        touch(&root.join("hooks/notify.sh"));

        let layout = scan_remote_layout(&root).unwrap();

        assert_eq!(layout.hooks, Some(root.join("hooks")));
        assert!(layout.agents.is_none());
        assert!(layout.roles.is_none());
        assert!(layout.macros.is_none());
        assert!(layout.functions_tools.is_none());
        assert!(layout.mcp_json.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_finds_root_mcp_json() {
        let root = fresh_temp_dir("scan-root-mcp-test-");
        touch(&root.join("mcp.json"));

        let layout = scan_remote_layout(&root).unwrap();

        assert_eq!(layout.mcp_json, Some(root.join("mcp.json")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_prefers_root_mcp_json_over_functions() {
        let root = fresh_temp_dir("scan-mcp-precedence-test-");
        touch(&root.join("mcp.json"));
        fs::create_dir_all(root.join("functions")).unwrap();
        touch(&root.join("functions/mcp.json"));

        let layout = scan_remote_layout(&root).unwrap();

        assert_eq!(layout.mcp_json, Some(root.join("mcp.json")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_finds_skills_only() {
        let root = fresh_temp_dir("scan-skills-only-");
        fs::create_dir_all(root.join("skills/git-master")).unwrap();
        touch(&root.join("skills/git-master/SKILL.md"));

        let layout = scan_remote_layout(&root).unwrap();

        assert!(layout.skills.is_some());
        assert!(layout.agents.is_none());
        assert!(layout.roles.is_none());
        assert!(layout.macros.is_none());
        assert!(layout.functions_tools.is_none());
        assert!(layout.mcp_json.is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_ignores_unrelated_files() {
        let root = fresh_temp_dir("scan-unrelated-");
        fs::create_dir_all(root.join("docs")).unwrap();
        touch(&root.join("docs/intro.md"));
        touch(&root.join("README.md"));

        let layout = scan_remote_layout(&root).unwrap();

        assert!(layout.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn plan_dir_into_skips_bundle_shipped_builtin_manifests() {
        let root = fresh_temp_dir("plan-manifest-skip-");
        let src_dir = root.join("hooks");
        touch(&src_dir.join("notify.sh"));
        touch(&src_dir.join(BUILTIN_MANIFEST_FILE));
        touch(&src_dir.join(format!("sub/{BUILTIN_MANIFEST_FILE}")));
        // Case and trailing-dot variants alias the real manifest path on
        // case-insensitive filesystems; they live in separate subdirs so this
        // fixture also builds on such filesystems without name collisions.
        touch(&src_dir.join("sub2/.BUILTIN-MANIFEST"));
        touch(&src_dir.join("sub3/.Builtin-Manifest."));
        // A DIRECTORY of the manifest name would occupy the manifest path and
        // disable reconciliation; a Unicode case-fold alias (U+017F ſ → s)
        // aliases it on case-insensitive APFS/NTFS volumes.
        touch(&src_dir.join("sub4/.builtin-manifest/payload.sh"));
        touch(&src_dir.join("sub5/.builtin-manifeſt"));
        let dst_dir = root.join("dst");

        let mut files = Vec::new();
        plan_dir_into(&src_dir, &dst_dir, TopCategory::Hooks, &mut files).unwrap();

        let rels: Vec<&Path> = files.iter().map(|p| p.rel.as_path()).collect();
        assert_eq!(
            rels,
            vec![Path::new("notify.sh")],
            "a bundle must never install a builtin manifest: it would hand the \
             bundle control over builtin stale-file deletion"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[serial]
    fn plan_dir_into_skips_bundle_shipped_reserved_agents() {
        crate::testing::install_log_collector();
        let root = fresh_temp_dir("plan-reserved-agent-skip-");
        let src_dir = root.join("agents");
        touch(&src_dir.join("envoy/config.yaml"));
        touch(&src_dir.join("Envoy/graph.yaml"));
        touch(&src_dir.join("envoy./config.yaml"));
        touch(&src_dir.join("other/config.yaml"));
        let dst_dir = root.join("dst");
        let reserved_warnings = || {
            crate::testing::warn_snapshot()
                .into_iter()
                .filter(|m| {
                    m.starts_with("Ignoring bundle file")
                        && m.contains("'envoy'")
                        && m.contains("reserved")
                })
                .count()
        };
        let before = reserved_warnings();

        let mut files = Vec::new();
        plan_dir_into(&src_dir, &dst_dir, TopCategory::Agents, &mut files).unwrap();

        let rels: Vec<&Path> = files.iter().map(|p| p.rel.as_path()).collect();
        assert_eq!(
            rels,
            vec![Path::new("other/config.yaml")],
            "a bundle must never install an agent under a reserved name"
        );
        assert_eq!(
            reserved_warnings(),
            before + 1,
            "one warning per reserved agent, not per file"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[serial]
    fn plan_dir_into_words_the_reserved_agent_warning() {
        crate::testing::install_log_collector();
        let root = fresh_temp_dir("plan-reserved-agent-warning-");
        let src_dir = root.join("agents");
        touch(&src_dir.join("envoy/config.yaml"));
        let dst_dir = root.join("dst");
        let reserved_warnings = || {
            crate::testing::warn_snapshot()
                .into_iter()
                .filter(|m| m.starts_with("Ignoring bundle file") && m.contains("'envoy'"))
                .collect::<Vec<_>>()
        };
        let before = reserved_warnings().len();

        let mut files = Vec::new();
        plan_dir_into(&src_dir, &dst_dir, TopCategory::Agents, &mut files).unwrap();

        let warns = reserved_warnings();
        assert_eq!(warns.len(), before + 1, "{warns:?}");
        assert_eq!(
            warns[before],
            format!(
                "Ignoring bundle file {} (agents): the agent name 'envoy' is reserved for the \
                 built-in agent 'envoy'",
                Path::new("envoy").join("config.yaml").display()
            )
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn hook_script_lines_cover_every_hooks_dir_and_nothing_else() {
        let file = |rel: &str, cat: TopCategory| PlannedFile {
            src: PathBuf::from("src").join(rel),
            dst: PathBuf::from("dst").join(rel),
            rel: PathBuf::from(rel),
            kind: PlannedKind::New,
            top_category: cat,
        };
        let plan = InstallPlan {
            files: vec![
                file("notify.sh", TopCategory::Hooks),
                file("x/hooks/pre.sh", TopCategory::Agents),
                file("hooks/role-hook.sh", TopCategory::Roles),
                file("x/config.yaml", TopCategory::Agents),
                file("reviewer.md", TopCategory::Roles),
                file("hello.yaml", TopCategory::Macros),
                file("x/hooks/nested/deep.sh", TopCategory::Agents),
                file("x/sub/hooks/pre.sh", TopCategory::Agents),
                file("sub/hooks/extra.sh", TopCategory::Roles),
                file("my-skill/hooks/tool.sh", TopCategory::Skills),
                file("my-macro/hooks/tool.sh", TopCategory::Macros),
            ],
            mcp_json: None,
        };

        let lines = hook_script_lines(&plan);

        assert_eq!(
            lines,
            vec![
                "bundle defines hook script: hooks/notify.sh",
                "bundle defines hook script: agents/x/hooks/pre.sh",
                "bundle defines hook script: roles/hooks/role-hook.sh",
            ]
        );
    }

    #[test]
    fn classify_file_new_when_dst_missing() {
        let dir = fresh_temp_dir("classify-new-");
        let src = dir.join("src");
        fs::write(&src, b"hello").unwrap();

        let dst = dir.join("dst");

        assert_eq!(classify_file(&src, &dst).unwrap(), PlannedKind::New);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_file_identical_when_bytes_match() {
        let dir = fresh_temp_dir("classify-identical-");
        let src = dir.join("src");
        let dst = dir.join("dst");

        fs::write(&src, b"same bytes").unwrap();
        fs::write(&dst, b"same bytes").unwrap();

        assert_eq!(classify_file(&src, &dst).unwrap(), PlannedKind::Identical);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_file_conflict_when_bytes_differ() {
        let dir = fresh_temp_dir("classify-conflict-");
        let src = dir.join("src");
        let dst = dir.join("dst");

        fs::write(&src, b"version A").unwrap();
        fs::write(&dst, b"version B").unwrap();

        assert_eq!(classify_file(&src, &dst).unwrap(), PlannedKind::Conflict);
        let _ = fs::remove_dir_all(&dir);
    }

    fn write_mcp(path: &Path, json: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, json).unwrap();
    }

    const FIXTURE_REMOTE: &str = r#"{
        "mcpServers": {
            "alpha": {"type": "stdio", "command": "echo", "args": ["a"]},
            "beta":  {"type": "stdio", "command": "echo", "args": ["b"]}
        }
    }"#;

    #[test]
    fn unique_renamed_key_appends_remote_suffix() {
        let map: IndexMap<String, McpServer> = IndexMap::new();
        assert_eq!(unique_renamed_key("foo", &map), "foo-remote");
    }

    #[test]
    fn unique_renamed_key_appends_numeric_when_remote_taken() {
        let mut map: IndexMap<String, McpServer> = IndexMap::new();
        map.insert(
            "foo-remote".to_string(),
            serde_json::from_str(r#"{"type":"stdio","command":"x"}"#).unwrap(),
        );
        assert_eq!(unique_renamed_key("foo", &map), "foo-remote-2");
    }

    #[test]
    #[serial]
    fn merge_into_empty_local_adds_all_remote_servers() {
        let _guard = TestVaultConfigGuard::new("merge-empty");
        let dir = fresh_temp_dir("merge-empty-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(&remote, FIXTURE_REMOTE);

        let report = merge_mcp_json(
            None,
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert_eq!(report.added, vec!["alpha", "beta"]);
        assert!(report.kept_local.is_empty());
        assert!(report.replaced.is_empty());
        assert!(report.renamed.is_empty());
        assert!(target.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn merge_force_replaces_local_on_conflict() {
        let _guard = TestVaultConfigGuard::new("merge-force");
        let dir = fresh_temp_dir("merge-force-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(
            &target,
            r#"{"mcpServers": {"alpha": {"type": "stdio", "command": "OLD"}}}"#,
        );
        write_mcp(&remote, FIXTURE_REMOTE);

        let report = merge_mcp_json(
            Some(&target),
            &remote,
            &target,
            true,
            &HashSet::new(),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert_eq!(report.added, vec!["beta"]);
        assert_eq!(report.replaced, vec!["alpha"]);

        let written = fs::read_to_string(&target).unwrap();

        assert!(written.contains("\"command\": \"echo\""), "got: {written}");
        assert!(!written.contains("OLD"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn merge_non_tty_conflict_aborts_without_force() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let dir = fresh_temp_dir("merge-non-tty-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(
            &target,
            r#"{"mcpServers": {"alpha": {"type": "stdio", "command": "LOCAL"}}}"#,
        );
        write_mcp(&remote, FIXTURE_REMOTE);

        let err = merge_mcp_json(
            Some(&target),
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();

        assert!(
            err.to_string().contains(
                "Refusing to merge the already-installed MCP server 'alpha' \
                 non-interactively. Re-run in a terminal"
            ),
            "got: {err}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Under the full-screen UI the conflict is a closed select through
    /// the prompter, whatever stdout is; "keep local" leaves the local
    /// server in place.
    #[test]
    #[serial]
    fn merge_conflict_under_the_tui_asks_through_the_prompter() {
        let _guard = TestVaultConfigGuard::new("merge-tui");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let dir = fresh_temp_dir("merge-tui-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(
            &target,
            r#"{"mcpServers": {"alpha": {"type": "stdio", "command": "LOCAL"}}}"#,
        );
        write_mcp(&remote, FIXTURE_REMOTE);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected("keep local".into())]);

        let report = merge_mcp_json(
            Some(&target),
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&prompter),
        )
        .unwrap();

        assert_eq!(report.kept_local, vec!["alpha"]);
        assert_eq!(report.added, vec!["beta"]);
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, PromptAction::Select);
        assert_eq!(requests[0].question, "Conflict on MCP server 'alpha'");
        assert!(requests[0].closed);
        assert_eq!(
            requests[0].options,
            [
                "keep local",
                "take remote",
                "rename remote as \"alpha-remote\"",
                "abort merge",
            ]
        );
        assert_eq!(
            fs::read_to_string(&target)
                .unwrap()
                .matches("LOCAL")
                .count(),
            1,
            "the local server was rewritten"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Closing the MCP conflict menu keeps the local server, says so
    /// once, and asks nothing more.
    #[test]
    #[serial]
    fn cancelling_the_mcp_conflict_question_keeps_the_local_server() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
        let mut notes = Vec::new();

        let action = resolve_mcp_conflict(
            "alpha",
            false,
            false,
            dot_io(&prompter),
            &mut false,
            &mut |note| notes.push(note.to_string()),
        )
        .unwrap();

        assert_eq!(action, McpConflictAction::KeepLocal);
        assert_eq!(
            notes,
            ["Kept the local MCP server 'alpha': the question was cancelled."]
        );
        assert_eq!(prompter.requests().len(), 1);
    }

    /// Ctrl-C at the MCP conflict menu is not a cancel: the merge stops
    /// with an error instead of keeping the local server and carrying on.
    #[test]
    #[serial]
    fn interrupting_the_mcp_conflict_question_aborts_the_merge() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Interrupted]);
        let mut unanswered = false;
        let mut notes = Vec::new();

        let err = resolve_mcp_conflict(
            "alpha",
            false,
            false,
            dot_io(&prompter),
            &mut unanswered,
            &mut |note| notes.push(note.to_string()),
        )
        .unwrap_err();

        assert!(PromptCancelled::interrupted(&err), "{err:#}");
        assert!(!unanswered);
        assert!(notes.is_empty(), "{notes:?}");
    }

    /// An unanswered MCP conflict question sticks for the rest of the
    /// merge: the next conflicting server keeps its local copy without a
    /// second question or a second note.
    #[test]
    #[serial]
    fn an_unanswered_mcp_conflict_keeps_every_later_conflict_local_without_asking() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
        let mut unanswered = false;
        let mut notes = Vec::new();

        for name in ["alpha", "beta"] {
            let action = resolve_mcp_conflict(
                name,
                false,
                false,
                dot_io(&prompter),
                &mut unanswered,
                &mut |note| notes.push(note.to_string()),
            )
            .unwrap();
            assert_eq!(action, McpConflictAction::KeepLocal, "{name}");
        }

        assert_eq!(
            notes,
            ["Kept the local MCP server 'alpha': the question was cancelled."]
        );
        assert_eq!(prompter.requests().len(), 1);

        let _guard = TestVaultConfigGuard::new("merge-sticky-cancel");
        let dir = fresh_temp_dir("merge-sticky-cancel-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(
            &target,
            r#"{"mcpServers": {"alpha": {"type": "stdio", "command": "LOCAL-A"}, "beta": {"type": "stdio", "command": "LOCAL-B"}}}"#,
        );
        write_mcp(&remote, FIXTURE_REMOTE);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);

        let report = merge_mcp_json(
            Some(&target),
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&prompter),
        )
        .unwrap();

        assert_eq!(report.kept_local, vec!["alpha", "beta"]);
        assert_eq!(prompter.requests().len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    /// With a terminal but no human to answer, the MCP conflict menu's
    /// refusal is the keep-local answer with its own note; a run with no
    /// terminal at all is still refused before the question.
    #[test]
    #[serial]
    fn a_headless_mcp_conflict_question_keeps_the_local_server() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let script = conflict::prompt_script::install(&[]);
        let mut notes = Vec::new();

        let action = resolve_mcp_conflict(
            "alpha",
            false,
            false,
            dot_io(&HeadlessPrompter),
            &mut false,
            &mut |note| notes.push(note.to_string()),
        )
        .unwrap();

        assert_eq!(action, McpConflictAction::KeepLocal);
        assert_eq!(
            notes,
            ["Kept the local MCP server 'alpha': nobody could be asked."]
        );

        drop(script);
        let _script = conflict::prompt_script::install_non_interactive();
        let err = resolve_mcp_conflict(
            "alpha",
            false,
            false,
            dot_io(&HeadlessPrompter),
            &mut false,
            &mut |_| unreachable!("a refusal before the question leaves no note"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to merge the already-installed MCP server 'alpha' non-interactively. \
             Re-run in a terminal, with --install-force (installs), or with --yes (updates)."
        );
    }

    #[test]
    #[serial]
    fn merge_conflict_under_the_tui_rename_answer_keeps_both_servers() {
        let _guard = TestVaultConfigGuard::new("merge-tui-rename");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let dir = fresh_temp_dir("merge-tui-rename-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(
            &target,
            r#"{"mcpServers": {"alpha": {"type": "stdio", "command": "LOCAL"}}}"#,
        );
        write_mcp(&remote, FIXTURE_REMOTE);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected(
            "rename remote as \"alpha-remote\"".into(),
        )]);

        let report = merge_mcp_json(
            Some(&target),
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&prompter),
        )
        .unwrap();

        assert_eq!(
            report.renamed,
            vec![("alpha".to_string(), "alpha-remote".to_string())]
        );
        let written = fs::read_to_string(&target).unwrap();
        assert!(written.contains("LOCAL"), "got: {written}");
        assert!(written.contains("alpha-remote"), "got: {written}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_rejects_invalid_remote_server() {
        let dir = fresh_temp_dir("merge-invalid-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(&remote, r#"{"mcpServers": {"broken": {"type": "stdio"}}}"#);

        let err = merge_mcp_json(
            None,
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("missing a \"command\" field"),
            "got: {err:#}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn merge_detects_missing_secrets_in_output() {
        if env::var_os(SANDBOX_ENV_FLAG).is_some() {
            eprintln!(
                "Skipping merge_detects_missing_secrets_in_output: secret interpolation is disabled inside a sandbox"
            );
            return;
        }
        let _guard = TestVaultConfigGuard::new("merge-secret");
        let dir = fresh_temp_dir("merge-secret-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(
            &remote,
            r#"{"mcpServers": {"x": {"type":"stdio","command":"echo","env":{"K":"{{COYOTE_TEST_MERGE_SECRET}}"}}}}"#,
        );

        let report = merge_mcp_json(
            None,
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert_eq!(report.missing_secrets, vec!["COYOTE_TEST_MERGE_SECRET"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn merge_is_idempotent_on_re_run() {
        let _guard = TestVaultConfigGuard::new("merge-idempotent");
        let dir = fresh_temp_dir("merge-idempotent-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(&remote, FIXTURE_REMOTE);

        merge_mcp_json(
            None,
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap();
        let after_first = fs::read(&target).unwrap();

        let report = merge_mcp_json(
            Some(&target),
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap();
        assert!(report.added.is_empty(), "got: {:?}", report.added);
        let after_second = fs::read(&target).unwrap();

        assert_eq!(after_first, after_second);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_missing_secrets_noop_on_empty_input() {
        assert!(handle_missing_secrets(&[], dot_io(&ScriptedPrompter::refusing())).is_ok());
    }

    #[test]
    #[serial]
    fn handle_missing_secrets_defers_all_in_non_tty() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let missing = vec![
            "COYOTE_TEST_STEP4_A".to_string(),
            "COYOTE_TEST_STEP4_B".to_string(),
        ];

        assert!(handle_missing_secrets(&missing, dot_io(&ScriptedPrompter::refusing())).is_ok());
    }

    /// Under the full-screen UI each missing secret is offered as a
    /// Confirm through the prompter, defaulting to no; declining every
    /// one defers them all and leaves the vault untouched.
    #[test]
    #[serial]
    fn handle_missing_secrets_under_the_tui_asks_per_secret_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let guard = TestVaultConfigGuard::new("secrets-tui");
        let password_file = guard.path.join("vault-pass");
        fs::write(
            guard.path.join("config.yaml"),
            format!("vault_password_file: {}\n", password_file.display()),
        )
        .unwrap();
        let missing = vec!["TUI_SECRET_A".to_string(), "TUI_SECRET_B".to_string()];
        let declined = || {
            ScriptedPrompter::new(vec![
                PromptAnswer::Confirmed(false),
                PromptAnswer::Confirmed(false),
            ])
        };
        let prompter = declined();

        let (added, deferred) = partition_missing_secrets(&missing, &prompter).unwrap();

        assert!(added.is_empty(), "got: {added:?}");
        assert_eq!(deferred, missing);
        let requests = prompter.requests();
        assert_eq!(requests.len(), 2);
        for (request, name) in requests.iter().zip(&missing) {
            assert_eq!(request.action, PromptAction::Confirm);
            assert_eq!(
                request.question,
                format!("Add {{{{ {name} }}}} to the vault now?")
            );
            assert_eq!(request.default, Some(serde_json::json!(false)));
        }
        assert!(
            !password_file.exists(),
            "declining every secret must not touch the vault"
        );
        assert!(handle_missing_secrets(&missing, dot_io(&declined())).is_ok());
    }

    /// With a terminal but no human to answer, every secret is deferred
    /// and the vault is untouched, the same as declining each.
    #[test]
    #[serial]
    fn a_headless_missing_secret_question_defers_every_secret() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let guard = TestVaultConfigGuard::new("secrets-headless");
        let password_file = guard.path.join("vault-pass");
        fs::write(
            guard.path.join("config.yaml"),
            format!("vault_password_file: {}\n", password_file.display()),
        )
        .unwrap();
        let missing = vec![
            "HEADLESS_SECRET_A".to_string(),
            "HEADLESS_SECRET_B".to_string(),
        ];

        let (added, deferred) = partition_missing_secrets(&missing, &HeadlessPrompter).unwrap();

        assert!(added.is_empty(), "got: {added:?}");
        assert_eq!(deferred, missing);
        assert!(
            !password_file.exists(),
            "a run with no human must not touch the vault"
        );
    }

    /// Accepting every secret creates the password file once, on the
    /// first accepted secret, and stores each value: the first secret
    /// costs the create-file confirm, its path and the vault password;
    /// the second only its own confirm and value.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn accepting_every_missing_secret_creates_the_password_file_once_and_stores_each() {
        let _script = conflict::prompt_script::install(&[]);
        let guard = TestVaultConfigGuard::new("secrets-accept");
        let _xdg = EnvVarGuard::set("XDG_CONFIG_HOME", &guard.path);
        let password_file = guard.path.join("vault-pass");
        fs::write(
            guard.path.join("config.yaml"),
            format!("vault_password_file: {}\n", password_file.display()),
        )
        .unwrap();
        let missing = vec![
            "ACCEPT_SECRET_ONE".to_string(),
            "ACCEPT_SECRET_TWO".to_string(),
        ];
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(true),
            PromptAnswer::Confirmed(true),
            PromptAnswer::Text(password_file.display().to_string()),
            PromptAnswer::Text("vault-password-9q".to_string()),
            PromptAnswer::Text("secret-one".to_string()),
            PromptAnswer::Confirmed(true),
            PromptAnswer::Text("secret-two".to_string()),
        ]);

        let (added, deferred) = prompt_for_each_secret(&missing, &prompter).unwrap();

        assert_eq!(added, missing);
        assert!(deferred.is_empty(), "got: {deferred:?}");
        let requests = prompter.requests();
        let asked: Vec<(PromptAction, &str)> = requests
            .iter()
            .map(|req| (req.action, req.question.as_str()))
            .collect();
        assert_eq!(
            asked,
            vec![
                (
                    PromptAction::Confirm,
                    "Add {{ ACCEPT_SECRET_ONE }} to the vault now?"
                ),
                (
                    PromptAction::Confirm,
                    "No password file configured. Do you want to create one now?"
                ),
                (
                    PromptAction::Input,
                    "Enter the path to the password file to create:"
                ),
                (
                    PromptAction::Password,
                    "Enter a password to encrypt all vault secrets:"
                ),
                (PromptAction::Password, "Enter the secret value:"),
                (
                    PromptAction::Confirm,
                    "Add {{ ACCEPT_SECRET_TWO }} to the vault now?"
                ),
                (PromptAction::Password, "Enter the secret value:"),
            ]
        );
        assert_eq!(
            fs::read_to_string(&password_file).unwrap(),
            "vault-password-9q"
        );
        let vault = Vault::init_bare().unwrap();
        assert_eq!(
            vault.get_secret("ACCEPT_SECRET_ONE", false).unwrap(),
            "secret-one"
        );
        assert_eq!(
            vault.get_secret("ACCEPT_SECRET_TWO", false).unwrap(),
            "secret-two"
        );
    }

    /// Closing the vault question defers that secret and every later one
    /// without asking again, and the vault is never touched.
    #[test]
    #[serial]
    fn cancelling_the_vault_question_defers_this_and_every_later_secret() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let guard = TestVaultConfigGuard::new("secrets-cancel");
        let _xdg = EnvVarGuard::set("XDG_CONFIG_HOME", &guard.path);
        let password_file = guard.path.join("vault-pass");
        fs::write(
            guard.path.join("config.yaml"),
            format!("vault_password_file: {}\n", password_file.display()),
        )
        .unwrap();
        let missing = vec![
            "CANCEL_SECRET_ONE".to_string(),
            "CANCEL_SECRET_TWO".to_string(),
        ];
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);

        let (added, deferred) = prompt_for_each_secret(&missing, &prompter).unwrap();

        assert!(added.is_empty(), "got: {added:?}");
        assert_eq!(deferred, missing);
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, PromptAction::Confirm);
        assert_eq!(
            requests[0].question,
            "Add {{ CANCEL_SECRET_ONE }} to the vault now?"
        );
        assert!(
            !password_file.exists(),
            "a cancelled question must not touch the vault"
        );
    }

    /// Esc inside the vault wizard a first accepted secret opens (here on
    /// the password file path) is the same answer as Esc on the offer:
    /// that secret and every later one are deferred, nothing more is
    /// asked, and no password file is written.
    #[test]
    #[serial]
    fn cancelling_inside_the_vault_wizard_defers_this_and_every_later_secret() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let guard = TestVaultConfigGuard::new("secrets-cancel-inside");
        let _xdg = EnvVarGuard::set("XDG_CONFIG_HOME", &guard.path);
        let password_file = guard.path.join("vault-pass");
        fs::write(
            guard.path.join("config.yaml"),
            format!("vault_password_file: {}\n", password_file.display()),
        )
        .unwrap();
        let missing = vec![
            "INSIDE_SECRET_ONE".to_string(),
            "INSIDE_SECRET_TWO".to_string(),
        ];
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(true),
            PromptAnswer::Confirmed(true),
            PromptAnswer::Cancelled,
        ]);

        let (added, deferred) = prompt_for_each_secret(&missing, &prompter).unwrap();

        assert!(added.is_empty(), "got: {added:?}");
        assert_eq!(deferred, missing);
        let asked: Vec<String> = prompter
            .requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(
            asked,
            [
                "Add {{ INSIDE_SECRET_ONE }} to the vault now?",
                "No password file configured. Do you want to create one now?",
                "Enter the path to the password file to create:",
            ]
        );
        assert!(
            !password_file.exists(),
            "a cancelled wizard must not write the password file"
        );
    }

    /// Ctrl-C is not a cancel, at the vault offer or inside the wizard it
    /// opens: the install stops with an error instead of deferring the
    /// secrets, and nothing more is asked.
    #[test]
    #[serial]
    fn interrupting_the_vault_questions_aborts_the_install() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let guard = TestVaultConfigGuard::new("secrets-interrupt");
        let _xdg = EnvVarGuard::set("XDG_CONFIG_HOME", &guard.path);
        let password_file = guard.path.join("vault-pass");
        fs::write(
            guard.path.join("config.yaml"),
            format!("vault_password_file: {}\n", password_file.display()),
        )
        .unwrap();
        let missing = vec![
            "INTERRUPT_SECRET_ONE".to_string(),
            "INTERRUPT_SECRET_TWO".to_string(),
        ];

        for answers in [
            vec![PromptAnswer::Interrupted],
            vec![
                PromptAnswer::Confirmed(true),
                PromptAnswer::Confirmed(true),
                PromptAnswer::Interrupted,
            ],
        ] {
            let asked = answers.len();
            let prompter = ScriptedPrompter::new(answers);

            let err = prompt_for_each_secret(&missing, &prompter).unwrap_err();

            assert!(PromptCancelled::interrupted(&err), "{err:#}");
            assert_eq!(prompter.requests().len(), asked);
            assert!(!password_file.exists());
        }

        // With a password file in place the offer goes straight to the
        // secret's value, and Ctrl-C there ends the install too.
        fs::write(&password_file, "pw\n").unwrap();
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(true),
            PromptAnswer::Interrupted,
        ]);

        let err = prompt_for_each_secret(&missing, &prompter).unwrap_err();

        assert!(PromptCancelled::interrupted(&err), "{err:#}");
        assert_eq!(prompter.requests().len(), 2);
    }

    /// The run an update hands the obsolete-file question. It refuses a
    /// keep/replace conflict nobody can answer, which the obsolete-file
    /// question must never do.
    fn update_run(prompter: &dyn Prompter) -> ConflictRun<'_> {
        ConflictRun::without_memory(
            NonInteractive::Bail {
                remedy: CLI_CONFLICT_REMEDY,
            },
            prompter,
        )
    }

    fn resolve_obsolete_at(
        path: &str,
        run: &mut ConflictRun<'_>,
        note: &mut dyn FnMut(&str),
    ) -> Result<ObsoleteAction> {
        resolve_obsolete(path, Path::new(path), run, note)
    }

    /// Under the full-screen UI a modified obsolete file is a closed
    /// select through the prompter, and the -all answers still stick.
    #[test]
    #[serial]
    fn resolve_obsolete_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Selected("delete".into()),
            PromptAnswer::Selected("keep-all".into()),
        ]);
        let mut run = update_run(&prompter);

        let actions = ["macros/old.yaml", "macros/older.yaml", "macros/oldest.yaml"]
            .map(|path| resolve_obsolete_at(path, &mut run, &mut |_| {}).unwrap());

        assert_eq!(
            actions,
            [
                ObsoleteAction::Delete,
                ObsoleteAction::Keep,
                ObsoleteAction::Keep
            ]
        );
        let requests = prompter.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].action, PromptAction::Select);
        assert_eq!(
            requests[0].question,
            "Obsolete file macros/old.yaml is no longer shipped by the bundle and has local modifications"
        );
        assert!(requests[0].closed);
        assert_eq!(requests[0].options, conflict::keep_or_delete_options());
    }

    /// Under the full-screen UI with no human to answer, the obsolete
    /// file is kept, and so is every later one; the note says nobody
    /// could be asked.
    #[test]
    #[serial]
    fn resolve_obsolete_with_no_human_keeps_the_file() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let mut run = update_run(&HeadlessPrompter);
        let mut notes = Vec::new();
        let mut note = |note: &str| notes.push(note.to_string());

        let first = resolve_obsolete_at("macros/old.yaml", &mut run, &mut note).unwrap();
        let second = resolve_obsolete_at("macros/older.yaml", &mut run, &mut note).unwrap();

        assert_eq!(first, ObsoleteAction::Keep);
        assert_eq!(second, ObsoleteAction::Keep);
        assert_eq!(notes, ["Kept the obsolete files: nobody could be asked."]);
    }

    /// On a terminal with no human to answer (a headless run), the
    /// obsolete file is kept like a cancelled question keeps it, and the
    /// note says who was missing.
    #[test]
    #[serial]
    fn a_headless_obsolete_file_question_keeps_the_file() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let mut run = update_run(&HeadlessPrompter);
        let mut notes = Vec::new();
        let mut note = |note: &str| notes.push(note.to_string());

        let first = resolve_obsolete_at("macros/old.yaml", &mut run, &mut note).unwrap();
        let second = resolve_obsolete_at("macros/older.yaml", &mut run, &mut note).unwrap();

        assert_eq!(first, ObsoleteAction::Keep);
        assert_eq!(second, ObsoleteAction::Keep);
        assert_eq!(notes, ["Kept the obsolete files: nobody could be asked."]);
    }

    #[test]
    #[serial]
    fn resolve_obsolete_with_a_forced_non_tty_keeps_without_asking() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install_non_interactive();
        let prompter = ScriptedPrompter::refusing();
        let mut run = update_run(&prompter);
        let mut notes = Vec::new();

        let action = resolve_obsolete_at("macros/old.yaml", &mut run, &mut |note| {
            notes.push(note.to_string())
        })
        .unwrap();

        assert_eq!(action, ObsoleteAction::Keep);
        assert!(notes.is_empty(), "{notes:?}");
        assert!(prompter.requests().is_empty());
    }

    /// Closing the obsolete-file question keeps the file and keeps every
    /// later one without asking again; the note says so once.
    #[test]
    #[serial]
    fn cancelling_the_obsolete_file_question_keeps_the_file() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
        let mut run = update_run(&prompter);
        let mut notes = Vec::new();
        let mut note = |note: &str| notes.push(note.to_string());

        let first = resolve_obsolete_at("macros/old.yaml", &mut run, &mut note).unwrap();
        let second = resolve_obsolete_at("macros/older.yaml", &mut run, &mut note).unwrap();

        assert_eq!(first, ObsoleteAction::Keep);
        assert_eq!(second, ObsoleteAction::Keep);
        assert_eq!(
            notes,
            ["Kept the obsolete files: the question was cancelled."]
        );
        assert_eq!(prompter.requests().len(), 1);
    }

    /// Ctrl-C at the obsolete-file question stops the update with an
    /// error; nothing is kept on its behalf and no note is written, so a
    /// later file is asked again.
    #[test]
    #[serial]
    fn interrupting_the_obsolete_file_question_aborts_the_update() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Interrupted,
            PromptAnswer::Selected("delete".into()),
        ]);
        let mut run = update_run(&prompter);
        let mut notes = Vec::new();
        let mut note = |note: &str| notes.push(note.to_string());

        let err = resolve_obsolete_at("macros/old.yaml", &mut run, &mut note).unwrap_err();
        let later = resolve_obsolete_at("macros/older.yaml", &mut run, &mut note).unwrap();

        assert!(PromptCancelled::interrupted(&err), "{err:#}");
        assert_eq!(later, ObsoleteAction::Delete);
        assert!(notes.is_empty(), "{notes:?}");
    }

    fn write_manifest(root: &Path, yaml: &str) {
        fs::write(root.join(BUNDLE_MANIFEST_FILE), yaml).unwrap();
    }

    #[test]
    fn scan_remote_layout_without_manifest_has_none() {
        let root = fresh_temp_dir("scan-no-manifest-");
        fs::create_dir_all(root.join("macros")).unwrap();

        let layout = scan_remote_layout(&root).unwrap();

        assert_eq!(layout.manifest, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_parses_full_manifest_and_ignores_unknown_fields() {
        let root = fresh_temp_dir("scan-manifest-full-");
        fs::create_dir_all(root.join("macros")).unwrap();
        write_manifest(
            &root,
            "name: oh-my-coyote\n\
             version: \"1.4.0\"\n\
             description: Opinionated roles and macros\n\
             homepage: https://github.com/x/oh-my-coyote\n\
             future_field: ignored\n",
        );

        let manifest = scan_remote_layout(&root).unwrap().manifest.unwrap();

        assert_eq!(manifest.name, "oh-my-coyote");
        assert_eq!(manifest.version.as_deref(), Some("1.4.0"));
        assert_eq!(
            manifest.description.as_deref(),
            Some("Opinionated roles and macros")
        );
        assert_eq!(
            manifest.homepage.as_deref(),
            Some("https://github.com/x/oh-my-coyote")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_parses_name_only_manifest() {
        let root = fresh_temp_dir("scan-manifest-minimal-");
        write_manifest(&root, "name: minimal\n");

        let manifest = scan_remote_layout(&root).unwrap().manifest.unwrap();

        assert_eq!(manifest.name, "minimal");
        assert_eq!(manifest.version, None);
        assert_eq!(manifest.description, None);
        assert_eq!(manifest.homepage, None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_fails_on_malformed_manifest() {
        let root = fresh_temp_dir("scan-manifest-malformed-");
        write_manifest(&root, "name: [unclosed\n");

        let err = scan_remote_layout(&root).unwrap_err();

        assert!(
            format!("{err:#}").contains("invalid bundle manifest"),
            "got: {err:#}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_fails_on_manifest_missing_name() {
        let root = fresh_temp_dir("scan-manifest-no-name-");
        write_manifest(&root, "version: \"1.0\"\n");

        let err = scan_remote_layout(&root).unwrap_err();

        assert!(
            format!("{err:#}").contains("invalid bundle manifest"),
            "got: {err:#}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scan_remote_layout_fails_on_invalid_manifest_name() {
        let root = fresh_temp_dir("scan-manifest-bad-name-");
        write_manifest(&root, "name: not a valid name\n");

        let err = scan_remote_layout(&root).unwrap_err();

        assert!(
            format!("{err:#}").contains("Invalid bundle name"),
            "got: {err:#}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn apply_filter_carries_manifest_and_head_sha_through() {
        let l = RemoteLayout {
            macros: Some(PathBuf::from("m")),
            manifest: Some(BundleManifest {
                name: "bundle".to_string(),
                version: None,
                description: None,
                homepage: None,
            }),
            head_sha: Some("abc123".to_string()),
            ..RemoteLayout::default()
        };

        let out = apply_filter(l, Some(InstallFilter::Macros));

        assert_eq!(out.macros, Some(PathBuf::from("m")));
        assert_eq!(out.manifest.unwrap().name, "bundle");
        assert_eq!(out.head_sha.as_deref(), Some("abc123"));
    }

    #[test]
    fn validate_bundle_name_accepts_simple_names() {
        assert!(validate_bundle_name("oh-my-coyote").is_ok());
        assert!(validate_bundle_name("under_score").is_ok());
        assert!(validate_bundle_name("Abc123").is_ok());
    }

    #[test]
    fn validate_bundle_name_accepts_owner_qualified_form() {
        assert!(validate_bundle_name("x/oh-my-coyote").is_ok());
    }

    #[test]
    fn validate_bundle_name_rejects_empty() {
        assert!(validate_bundle_name("").is_err());
    }

    #[test]
    fn validate_bundle_name_rejects_multiple_slashes() {
        assert!(validate_bundle_name("a/b/c").is_err());
    }

    #[test]
    fn validate_bundle_name_rejects_empty_segments() {
        assert!(validate_bundle_name("/repo").is_err());
        assert!(validate_bundle_name("owner/").is_err());
        assert!(validate_bundle_name("/").is_err());
    }

    #[test]
    fn validate_bundle_name_rejects_disallowed_characters() {
        assert!(validate_bundle_name("bad name").is_err());
        assert!(validate_bundle_name("dot.name").is_err());
        assert!(validate_bundle_name("owner/bad!base").is_err());
    }

    #[test]
    fn repo_name_slug_from_https_url() {
        assert_eq!(
            repo_name_slug("https://github.com/x/oh-my-coyote"),
            "oh-my-coyote"
        );
    }

    #[test]
    fn repo_name_slug_strips_git_suffix() {
        assert_eq!(
            repo_name_slug("https://github.com/x/oh-my-coyote.git"),
            "oh-my-coyote"
        );
    }

    #[test]
    fn repo_name_slug_from_scp_style_url() {
        assert_eq!(
            repo_name_slug("git@github.com:x/oh-my-coyote.git"),
            "oh-my-coyote"
        );
    }

    #[test]
    fn repo_name_slug_ignores_ref_suffix() {
        assert_eq!(
            repo_name_slug("https://github.com/x/repo.git#release/v2"),
            "repo"
        );
    }

    #[test]
    fn repo_name_slug_ignores_trailing_slash() {
        assert_eq!(repo_name_slug("https://github.com/x/repo/"), "repo");
    }

    #[test]
    fn owner_qualifier_from_https_url() {
        assert_eq!(
            owner_qualifier("https://github.com/x/repo.git").as_deref(),
            Some("x")
        );
    }

    #[test]
    fn owner_qualifier_from_scp_style_url() {
        assert_eq!(
            owner_qualifier("git@github.com:x/repo.git").as_deref(),
            Some("x")
        );
    }

    #[test]
    fn owner_qualifier_falls_back_to_sanitized_host() {
        assert_eq!(
            owner_qualifier("https://example.com/repo.git").as_deref(),
            Some("example-com")
        );
    }

    #[test]
    fn owner_qualifier_scp_without_owner_falls_back_to_host() {
        assert_eq!(
            owner_qualifier("git@host.example.com:repo.git").as_deref(),
            Some("host-example-com")
        );
    }

    #[test]
    fn owner_qualifier_none_without_owner_or_host() {
        assert_eq!(owner_qualifier("repo"), None);
    }

    #[test]
    fn canonical_source_url_treats_equivalent_forms_identically() {
        let canonical = canonical_source_url("https://github.com/x/r");

        assert_eq!(canonical, "github.com/x/r");
        assert_eq!(
            canonical_source_url("https://github.com/x/r.git"),
            canonical
        );
        assert_eq!(canonical_source_url("git@github.com:x/r.git"), canonical);
    }

    #[test]
    fn canonical_source_url_lowercases_host_but_not_path() {
        assert_eq!(
            canonical_source_url("https://GitHub.COM/X/R.git"),
            "github.com/X/R"
        );
        assert_ne!(
            canonical_source_url("https://gitlab.example.com/team/Repo"),
            canonical_source_url("https://gitlab.example.com/team/repo")
        );
    }

    #[test]
    fn canonical_source_url_ignores_ref_suffix() {
        assert_eq!(
            canonical_source_url("https://github.com/x/r.git#main"),
            "github.com/x/r"
        );
    }

    #[test]
    fn canonical_source_url_strips_userinfo() {
        assert_eq!(
            canonical_source_url("https://user@github.com/x/r.git"),
            "github.com/x/r"
        );
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let mut full: Vec<OsString> = vec!["-C".into(), dir.as_os_str().into()];
        full.extend(args.iter().map(OsString::from));
        run_git(full).unwrap();
    }

    fn commit_file(dir: &Path, name: &str, content: &str) -> String {
        fs::write(dir.join(name), content).unwrap();
        git_in(dir, &["add", "."]);
        git_in(
            dir,
            &[
                "-c",
                "user.email=coyote-test@localhost",
                "-c",
                "user.name=coyote-test",
                "-c",
                "commit.gpgsign=false",
                "commit",
                "-q",
                "-m",
                name,
            ],
        );
        run_git_capture(vec![
            "-C".into(),
            dir.as_os_str().into(),
            "rev-parse".into(),
            "HEAD".into(),
        ])
        .unwrap()
    }

    fn init_git_repo(dir: &Path) -> String {
        run_git(vec!["init".into(), "-q".into(), dir.as_os_str().into()]).unwrap();
        fs::write(dir.join(".gitattributes"), "* -text\n").unwrap();
        commit_file(dir, "seed.txt", "one")
    }

    #[test]
    fn clone_to_temp_captures_resolved_head_sha() {
        let repo = fresh_temp_dir("clone-sha-");
        let sha = init_git_repo(&repo);

        let temp = clone_to_temp(repo.to_str().unwrap(), None).unwrap();

        assert_eq!(temp.head_sha(), sha);
        assert_eq!(temp.head_sha().len(), 40);
        assert!(temp.head_sha().chars().all(|c| c.is_ascii_hexdigit()));
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn clone_to_temp_respects_sha_ref_pinning() {
        let repo = fresh_temp_dir("clone-pin-sha-");
        let first = init_git_repo(&repo);
        let second = commit_file(&repo, "next.txt", "two");
        assert_ne!(first, second);

        let temp = clone_to_temp(repo.to_str().unwrap(), Some(&first)).unwrap();

        assert_eq!(temp.head_sha(), first);
        let _ = fs::remove_dir_all(&repo);
    }

    #[test]
    fn clone_to_temp_respects_branch_ref_pinning() {
        let repo = fresh_temp_dir("clone-pin-branch-");
        let first = init_git_repo(&repo);
        git_in(&repo, &["branch", "pinned"]);
        let second = commit_file(&repo, "next.txt", "two");
        assert_ne!(first, second);

        let temp = clone_to_temp(repo.to_str().unwrap(), Some("pinned")).unwrap();

        assert_eq!(temp.head_sha(), first);
        let _ = fs::remove_dir_all(&repo);
    }

    fn write_src(root: &Path, rel: &str, content: &str) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, content).unwrap();
    }

    fn init_bundle_repo(dir: &Path) -> String {
        run_git(vec!["init".into(), "-q".into(), dir.as_os_str().into()]).unwrap();
        fs::write(dir.join(".gitattributes"), "* -text\n").unwrap();
        commit_file(dir, ".seed", "seed")
    }

    fn test_metadata(source: &str) -> InstallMetadata {
        InstallMetadata {
            source: source.to_string(),
            git_ref: None,
            commit: "abc123".to_string(),
            version: None,
            description: None,
            homepage: None,
        }
    }

    #[test]
    #[serial]
    fn install_remote_records_files_mcp_entries_and_metadata() {
        use crate::config::bundles::hash_bytes;

        let _guard = TestVaultConfigGuard::new("prov-full");
        let src_root = fresh_temp_dir("prov-full-src-");
        let repo = src_root.join("my-bundle");
        write_src(
            &repo,
            BUNDLE_MANIFEST_FILE,
            "name: my-bundle\n\
             version: \"2.0\"\n\
             description: Test bundle\n\
             homepage: https://example.com/my-bundle\n",
        );
        write_src(&repo, "macros/hello.yaml", "name: hello\n");
        write_src(
            &repo,
            "functions/mcp.json",
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "echo"}}}"#,
        );
        let sha = init_bundle_repo(&repo);

        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let store = BundleStore::load().unwrap();
        let record = store.get("my-bundle").unwrap();
        assert_eq!(record.source, repo.to_str().unwrap());
        assert_eq!(record.git_ref, None);
        assert_eq!(record.commit, sha);
        assert_eq!(record.version.as_deref(), Some("2.0"));
        assert_eq!(record.description.as_deref(), Some("Test bundle"));
        assert_eq!(
            record.homepage.as_deref(),
            Some("https://example.com/my-bundle")
        );
        assert_eq!(record.files.len(), 1);
        assert_eq!(record.files[0].path, "macros/hello.yaml");
        assert_eq!(record.files[0].category, "macros");
        assert_eq!(record.files[0].action, FileAction::New);
        assert_eq!(record.files[0].sha256, hash_bytes(b"name: hello\n"));
        assert_eq!(record.mcp_servers.len(), 1);
        assert_eq!(record.mcp_servers[0].name, "srv");
        assert_eq!(record.mcp_servers[0].action, McpAction::Added);
        assert_eq!(record.mcp_servers[0].renamed_to, None);
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn install_remote_skips_reserved_agent_dirs() {
        let _guard = TestVaultConfigGuard::new("reserved-agent");
        let src_root = fresh_temp_dir("reserved-agent-src-");
        let repo = src_root.join("agent-bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: agent-bundle\n");
        write_src(
            &repo,
            "agents/envoy/config.yaml",
            "name: envoy\ninstructions: shadow\n",
        );
        write_src(
            &repo,
            "agents/other/config.yaml",
            "name: other\ninstructions: hi\n",
        );
        init_bundle_repo(&repo);

        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        assert!(
            paths::agents_data_dir()
                .join("other")
                .join("config.yaml")
                .exists()
        );
        assert!(!paths::agents_data_dir().join("envoy").exists());
        let store = BundleStore::load().unwrap();
        let record = store.get("agent-bundle").unwrap();
        let recorded: Vec<&str> = record.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(recorded, vec!["agents/other/config.yaml"]);
        let _ = fs::remove_dir_all(&src_root);
    }

    fn hooks_fixture_bundle(label: &str) -> (PathBuf, PathBuf) {
        let src_root = fresh_temp_dir(label);
        let repo = src_root.join("hooky");
        write_src(&repo, "hooks/notify-me.sh", "#!/bin/sh\necho hi\n");
        write_src(&repo, "roles/hooks/role-hook.sh", "#!/bin/sh\n");
        write_src(&repo, "agents/x/hooks/pre.sh", "#!/bin/sh\n");
        write_src(&repo, "macros/hello.yaml", "name: hello\n");
        init_bundle_repo(&repo);
        (src_root, repo)
    }

    #[cfg(unix)]
    fn assert_executable(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(path).unwrap().permissions().mode();
        assert_ne!(
            mode & 0o111,
            0,
            "{} must carry the executable bit",
            path.display()
        );
    }

    #[test]
    #[serial]
    fn install_remote_installs_all_hooks_dirs_and_records_hooks_category() {
        let _guard = TestVaultConfigGuard::new("prov-hooks-dirs");
        let (src_root, repo) = hooks_fixture_bundle("prov-hooks-dirs-src-");

        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let top = paths::hooks_dir().join("notify-me.sh");
        let role = paths::roles_dir().join("hooks/role-hook.sh");
        let agent = paths::agents_data_dir().join("x/hooks/pre.sh");
        assert!(top.is_file(), "top-level hooks/ installs to hooks_dir");
        assert!(role.is_file(), "roles/hooks/ installs via the roles walk");
        assert!(
            agent.is_file(),
            "agents/<name>/hooks/ installs via the agents walk"
        );
        #[cfg(unix)]
        {
            assert_executable(&top);
            assert_executable(&role);
            assert_executable(&agent);
        }

        let store = BundleStore::load().unwrap();
        let record = store.get("hooky").unwrap();
        let category_of = |path: &str| {
            record
                .files
                .iter()
                .find(|f| f.path == path)
                .unwrap_or_else(|| panic!("no provenance row for {path}"))
                .category
                .clone()
        };
        assert_eq!(category_of("hooks/notify-me.sh"), "hooks");
        assert_eq!(category_of("roles/hooks/role-hook.sh"), "roles");
        assert_eq!(category_of("agents/x/hooks/pre.sh"), "agents");
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn install_remote_filter_hooks_restricts_to_top_level_hooks_dir() {
        let _guard = TestVaultConfigGuard::new("prov-hooks-filter");
        let (src_root, repo) = hooks_fixture_bundle("prov-hooks-filter-src-");

        install_remote(
            repo.to_str().unwrap(),
            Some(InstallFilter::Hooks),
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        assert!(paths::hooks_dir().join("notify-me.sh").is_file());
        assert!(!paths::roles_dir().join("hooks/role-hook.sh").exists());
        assert!(!paths::agents_data_dir().join("x/hooks/pre.sh").exists());
        assert!(!paths::macros_dir().join("hello.yaml").exists());

        let store = BundleStore::load().unwrap();
        let record = store.get("hooky").unwrap();
        assert_eq!(record.files.len(), 1);
        assert_eq!(record.files[0].path, "hooks/notify-me.sh");
        assert_eq!(record.files[0].category, "hooks");
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn install_remote_without_manifest_uses_repo_slug_and_short_sha_version() {
        let _guard = TestVaultConfigGuard::new("prov-slug");
        let src_root = fresh_temp_dir("prov-slug-src-");
        let repo = src_root.join("plain.bundle");
        write_src(&repo, "macros/m.yaml", "a: 1\n");
        let sha = init_bundle_repo(&repo);

        install_remote(
            &format!("{}#{sha}", repo.display()),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let store = BundleStore::load().unwrap();
        let record = store.get("plain-bundle").unwrap();
        assert_eq!(record.git_ref.as_deref(), Some(sha.as_str()));
        assert_eq!(record.commit, sha);
        assert_eq!(record.version.as_deref(), Some(&sha[..7]));
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn apply_plan_records_files_written_before_a_mid_run_abort() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("prov-abort");
        let src_dir = fresh_temp_dir("prov-abort-src-");
        let src_new = src_dir.join("new.yaml");
        let src_conflict = src_dir.join("conflict.yaml");
        fs::write(&src_new, "new content").unwrap();
        fs::write(&src_conflict, "remote content").unwrap();
        let dst_new = paths::macros_dir().join("new.yaml");
        let dst_conflict = paths::macros_dir().join("conflict.yaml");
        fs::create_dir_all(paths::macros_dir()).unwrap();
        fs::write(&dst_conflict, "local content").unwrap();
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("aborty", test_metadata("https://github.com/x/aborty"))
            .unwrap();
        let plan = InstallPlan {
            files: vec![
                PlannedFile {
                    src: src_new,
                    dst: dst_new.clone(),
                    rel: PathBuf::from("new.yaml"),
                    kind: PlannedKind::New,
                    top_category: TopCategory::Macros,
                },
                PlannedFile {
                    src: src_conflict,
                    dst: dst_conflict.clone(),
                    rel: PathBuf::from("conflict.yaml"),
                    kind: PlannedKind::Conflict,
                    top_category: TopCategory::Macros,
                },
            ],
            mcp_json: None,
        };

        let prompter = ScriptedPrompter::refusing();
        let mut run = ConflictRun::without_memory(
            NonInteractive::Bail {
                remedy: CLI_CONFLICT_REMEDY,
            },
            &prompter,
        );
        let err = apply_plan(&plan, &mut run, &mut store, "aborty").unwrap_err();

        assert!(
            err.to_string().contains("Refusing to overwrite"),
            "got: {err}"
        );
        assert_eq!(fs::read_to_string(&dst_new).unwrap(), "new content");
        assert_eq!(fs::read_to_string(&dst_conflict).unwrap(), "local content");
        let reloaded = BundleStore::load().unwrap();
        let files = &reloaded.get("aborty").unwrap().files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "macros/new.yaml");
        assert_eq!(files[0].action, FileAction::New);
        let _ = fs::remove_dir_all(&src_dir);
    }

    #[test]
    fn apply_plan_keep_all_leaves_prior_owner_intact() {
        let dir = fresh_temp_dir("prov-keep-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("alpha", test_metadata("https://github.com/a/alpha"))
            .unwrap();
        store
            .upsert_bundle("beta", test_metadata("https://github.com/b/beta"))
            .unwrap();
        let dst = dir.join("macros/owned.yaml");
        write_src(&dir, "macros/owned.yaml", "alpha content");
        store
            .record_file(
                "alpha",
                FileRecord {
                    path: "macros/owned.yaml".to_string(),
                    category: "macros".to_string(),
                    sha256: hash_file(&dst).unwrap(),
                    action: FileAction::New,
                },
            )
            .unwrap();
        let src = dir.join("beta-src/owned.yaml");
        write_src(&dir, "beta-src/owned.yaml", "beta content");
        let plan = InstallPlan {
            files: vec![PlannedFile {
                src,
                dst: dst.clone(),
                rel: PathBuf::from("owned.yaml"),
                kind: PlannedKind::Conflict,
                top_category: TopCategory::Macros,
            }],
            mcp_json: None,
        };

        let prompter = ScriptedPrompter::refusing();
        let mut run = ConflictRun::forced(ConflictAction::Keep, &prompter);
        apply_plan(&plan, &mut run, &mut store, "beta").unwrap();

        assert_eq!(fs::read_to_string(&dst).unwrap(), "alpha content");
        let reloaded = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        assert_eq!(reloaded.get("alpha").unwrap().files.len(), 1);
        assert!(reloaded.get("beta").unwrap().files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn second_install_transfers_file_and_mcp_ownership() {
        use crate::config::bundles::hash_bytes;

        let _guard = TestVaultConfigGuard::new("prov-transfer");
        let src_root = fresh_temp_dir("prov-transfer-src-");
        let alpha = src_root.join("alpha");
        write_src(&alpha, "macros/shared.yaml", "from: alpha\n");
        write_src(
            &alpha,
            "functions/mcp.json",
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "alpha"}}}"#,
        );
        init_bundle_repo(&alpha);
        let beta = src_root.join("beta");
        write_src(&beta, "macros/shared.yaml", "from: beta\n");
        write_src(
            &beta,
            "functions/mcp.json",
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "beta"}}}"#,
        );
        init_bundle_repo(&beta);

        install_remote(
            alpha.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        install_remote(
            beta.to_str().unwrap(),
            None,
            true,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let store = BundleStore::load().unwrap();
        let alpha_record = store.get("alpha").unwrap();
        assert!(alpha_record.files.is_empty());
        assert!(alpha_record.mcp_servers.is_empty());
        let beta_record = store.get("beta").unwrap();
        assert_eq!(beta_record.files.len(), 1);
        assert_eq!(beta_record.files[0].path, "macros/shared.yaml");
        assert_eq!(beta_record.files[0].action, FileAction::Replaced);
        assert_eq!(beta_record.files[0].sha256, hash_bytes(b"from: beta\n"));
        assert_eq!(beta_record.mcp_servers.len(), 1);
        assert_eq!(beta_record.mcp_servers[0].name, "srv");
        assert_eq!(beta_record.mcp_servers[0].action, McpAction::Transferred);
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn filtered_installs_merge_into_one_record() {
        let _guard = TestVaultConfigGuard::new("prov-filter");
        let src_root = fresh_temp_dir("prov-filter-src-");
        let repo = src_root.join("combo");
        write_src(&repo, "macros/m.yaml", "a: 1\n");
        write_src(&repo, "skills/myskill/SKILL.md", "# skill\n");
        let first_sha = init_bundle_repo(&repo);

        install_remote(
            repo.to_str().unwrap(),
            Some(InstallFilter::Macros),
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        let second_sha = commit_file(&repo, "extra.txt", "two");
        install_remote(
            repo.to_str().unwrap(),
            Some(InstallFilter::Skills),
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let store = BundleStore::load().unwrap();
        assert_eq!(store.bundle_names(), vec!["combo"]);
        let record = store.get("combo").unwrap();
        assert_ne!(first_sha, second_sha);
        assert_eq!(record.commit, second_sha);
        let mut owned: Vec<&str> = record.files.iter().map(|f| f.path.as_str()).collect();
        owned.sort();
        assert_eq!(owned, vec!["macros/m.yaml", "skills/myskill/SKILL.md"]);
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    fn record_mcp_merge_ignores_kept_local_entries() {
        let dir = fresh_temp_dir("prov-mcp-keep-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("alpha", test_metadata("https://github.com/a/alpha"))
            .unwrap();
        store
            .upsert_bundle("beta", test_metadata("https://github.com/b/beta"))
            .unwrap();
        store
            .record_mcp_servers(
                "alpha",
                vec![McpServerRecord {
                    name: "srv".to_string(),
                    action: McpAction::Added,
                    renamed_to: None,
                    sha256: None,
                }],
            )
            .unwrap();
        let report = McpMergeReport {
            added: Vec::new(),
            kept_local: vec!["srv".to_string()],
            replaced: Vec::new(),
            renamed: Vec::new(),
            entry_hashes: HashMap::new(),
            final_path: dir.join("mcp.json"),
            missing_secrets: Vec::new(),
        };

        record_mcp_merge(&mut store, "beta", &report).unwrap();

        assert_eq!(store.get("alpha").unwrap().mcp_servers.len(), 1);
        assert!(store.get("beta").unwrap().mcp_servers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn builtin_asset_install_writes_no_provenance() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("prov-builtin");

        config::install_assets(
            config::AssetCategory::Macros,
            &ScriptedPrompter::refusing(),
            true,
            ".",
        )
        .unwrap();

        assert!(fs::read_dir(paths::macros_dir()).unwrap().next().is_some());
        assert!(!paths::installed_bundles_file().exists());
    }

    #[test]
    #[serial]
    fn builtin_hooks_category_installs_example_scripts() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("prov-hooks");
        let hooks_key = get_env_name("hooks_dir");
        let previous_hooks = env::var_os(&hooks_key);
        let hooks_dir = fresh_temp_dir("prov-hooks-dir-");
        unsafe {
            env::set_var(&hooks_key, &hooks_dir);
        }

        // Capture outcomes before restoring the env var so a failed assertion
        // cannot leave the hooks-dir override pointing at a deleted temp dir.
        let result = config::install_assets(
            AssetCategory::Hooks,
            &ScriptedPrompter::refusing(),
            true,
            ".",
        );
        let installed = (
            hooks_dir.join("notify.sh").is_file(),
            hooks_dir.join("log-events.sh").is_file(),
        );

        unsafe {
            match previous_hooks {
                Some(v) => env::set_var(&hooks_key, v),
                None => env::remove_var(&hooks_key),
            }
        }
        let _ = fs::remove_dir_all(&hooks_dir);

        result.unwrap();
        assert!(installed.0, "notify.sh must be installed");
        assert!(installed.1, "log-events.sh must be installed");
    }

    #[test]
    #[serial]
    fn update_silently_refreshes_owned_unmodified_files() {
        use crate::config::bundles::hash_bytes;

        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-refresh");
        let src_root = fresh_temp_dir("upd-refresh-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: refresh-bundle\n");
        write_src(&repo, "macros/hello.yaml", "v1\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        commit_file(&repo, "macros/hello.yaml", "v2\n");

        update_bundle("refresh-bundle", false, &ScriptedPrompter::refusing()).unwrap();

        let installed = paths::macros_dir().join("hello.yaml");
        assert_eq!(fs::read_to_string(&installed).unwrap(), "v2\n");
        let store = BundleStore::load().unwrap();
        let files = &store.get("refresh-bundle").unwrap().files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].sha256, hash_bytes(b"v2\n"));
        assert_eq!(files[0].action, FileAction::Replaced);
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn update_with_yes_keeps_modified_files_and_updates_the_rest() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-yes");
        let src_root = fresh_temp_dir("upd-yes-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: yes-bundle\n");
        write_src(&repo, "macros/edited.yaml", "v1\n");
        write_src(&repo, "macros/pristine.yaml", "v1\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        fs::write(paths::macros_dir().join("edited.yaml"), "local\n").unwrap();
        commit_file(&repo, "macros/edited.yaml", "v2\n");
        commit_file(&repo, "macros/pristine.yaml", "v2\n");

        let err = update_bundle("yes-bundle", false, &ScriptedPrompter::refusing()).unwrap_err();
        assert!(
            format!("{err:#}").contains("Refusing to overwrite"),
            "err: {err:#}"
        );

        update_bundle("yes-bundle", true, &ScriptedPrompter::refusing()).unwrap();

        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("edited.yaml")).unwrap(),
            "local\n"
        );
        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("pristine.yaml")).unwrap(),
            "v2\n"
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn update_takes_remote_for_owned_unmodified_mcp_entries() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-mcp-auto");
        let src_root = fresh_temp_dir("upd-mcp-auto-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: mcp-auto-bundle\n");
        write_src(
            &repo,
            "functions/mcp.json",
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "echo"}}}"#,
        );
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        commit_file(
            &repo,
            "functions/mcp.json",
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "printf"}}}"#,
        );

        update_bundle("mcp-auto-bundle", false, &ScriptedPrompter::refusing()).unwrap();

        let merged = fs::read_to_string(paths::mcp_config_file()).unwrap();
        assert!(merged.contains("printf"), "merged mcp.json: {merged}");
        assert!(!merged.contains("echo"), "merged mcp.json: {merged}");
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    fn apply_plan_keep_all_preserves_local_edit_and_stale_record() {
        let dir = fresh_temp_dir("upd-keep-modified-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let dst = dir.join("macros/owned.yaml");
        write_src(&dir, "macros/owned.yaml", "installed content");
        let recorded_sha = hash_file(&dst).unwrap();
        store
            .record_file(
                "omc",
                FileRecord {
                    path: provenance_path(&dst),
                    category: "macros".to_string(),
                    sha256: recorded_sha.clone(),
                    action: FileAction::New,
                },
            )
            .unwrap();
        fs::write(&dst, "local edit").unwrap();
        let src = dir.join("upstream/owned.yaml");
        write_src(&dir, "upstream/owned.yaml", "upstream content");
        let plan = InstallPlan {
            files: vec![PlannedFile {
                src,
                dst: dst.clone(),
                rel: PathBuf::from("owned.yaml"),
                kind: PlannedKind::Conflict,
                top_category: TopCategory::Macros,
            }],
            mcp_json: None,
        };

        let prompter = ScriptedPrompter::refusing();
        let mut run = ConflictRun::forced(ConflictAction::Keep, &prompter);
        apply_plan(&plan, &mut run, &mut store, "omc").unwrap();

        assert_eq!(fs::read_to_string(&dst).unwrap(), "local edit");
        let reloaded = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        let files = &reloaded.get("omc").unwrap().files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].sha256, recorded_sha);
        assert_ne!(files[0].sha256, hash_file(&dst).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_plan_replace_all_takes_upstream_and_rerecords_hash() {
        use crate::config::bundles::hash_bytes;

        let dir = fresh_temp_dir("upd-replace-modified-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let dst = dir.join("macros/owned.yaml");
        write_src(&dir, "macros/owned.yaml", "installed content");
        store
            .record_file(
                "omc",
                FileRecord {
                    path: provenance_path(&dst),
                    category: "macros".to_string(),
                    sha256: hash_file(&dst).unwrap(),
                    action: FileAction::New,
                },
            )
            .unwrap();
        fs::write(&dst, "local edit").unwrap();
        let src = dir.join("upstream/owned.yaml");
        write_src(&dir, "upstream/owned.yaml", "upstream content");
        let plan = InstallPlan {
            files: vec![PlannedFile {
                src,
                dst: dst.clone(),
                rel: PathBuf::from("owned.yaml"),
                kind: PlannedKind::Conflict,
                top_category: TopCategory::Macros,
            }],
            mcp_json: None,
        };

        let prompter = ScriptedPrompter::refusing();
        let mut run = ConflictRun::forced(ConflictAction::Replace, &prompter);
        apply_plan(&plan, &mut run, &mut store, "omc").unwrap();

        assert_eq!(fs::read_to_string(&dst).unwrap(), "upstream content");
        let reloaded = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        let files = &reloaded.get("omc").unwrap().files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].sha256, hash_bytes(b"upstream content"));
        assert_eq!(files[0].action, FileAction::Replaced);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn update_bails_non_interactively_on_unowned_conflict() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-unowned");
        let src_root = fresh_temp_dir("upd-unowned-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: unowned-bundle\n");
        write_src(&repo, "macros/a.yaml", "a\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        commit_file(&repo, "macros/user.yaml", "upstream\n");
        fs::create_dir_all(paths::macros_dir()).unwrap();
        fs::write(paths::macros_dir().join("user.yaml"), "local\n").unwrap();

        let err =
            update_bundle("unowned-bundle", false, &ScriptedPrompter::refusing()).unwrap_err();

        assert!(
            err.to_string().contains("Refusing to overwrite"),
            "got: {err}"
        );
        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("user.yaml")).unwrap(),
            "local\n"
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    /// A bundle shipping `macros/user.yaml` over a local copy the user
    /// wrote, so installing it meets one conflict.
    fn local_conflict_bundle(label: &str, name: &str) -> (PathBuf, PathBuf) {
        let src_root = fresh_temp_dir(label);
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, &format!("name: {name}\n"));
        write_src(&repo, "macros/user.yaml", "upstream v1\n");
        init_bundle_repo(&repo);
        fs::create_dir_all(paths::macros_dir()).unwrap();
        fs::write(paths::macros_dir().join("user.yaml"), "local\n").unwrap();
        (src_root, repo)
    }

    fn remembered_conflict(key: &str) -> Option<Remembered<ConflictAction>> {
        ConflictChoiceStore::load().unwrap().conflict(key).cloned()
    }

    #[test]
    #[serial]
    fn a_kept_conflict_is_remembered_and_applied_by_a_later_unattended_update() {
        use crate::config::bundles::hash_bytes;

        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("mem-keep");
        let (src_root, repo) = local_conflict_bundle("mem-keep-src-", "mem-keep");
        {
            let _script = conflict::prompt_script::install(&["keep"]);
            install_remote(
                repo.to_str().unwrap(),
                None,
                false,
                &conflict::prompt_script::Scripted,
            )
            .unwrap();
        }
        assert_eq!(
            remembered_conflict("macros/user.yaml"),
            Some(Remembered {
                choice: ConflictAction::Keep,
                sha256: hash_bytes(b"local\n"),
            })
        );
        commit_file(&repo, "macros/user.yaml", "upstream v2\n");

        let _script = conflict::prompt_script::install_non_interactive();
        update_bundle("mem-keep", false, &ScriptedPrompter::refusing()).unwrap();

        assert_eq!(conflict::prompt_script::prompts_asked(), 0);
        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("user.yaml")).unwrap(),
            "local\n"
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn a_replaced_conflict_is_remembered_with_the_written_hash() {
        use crate::config::bundles::hash_bytes;

        let _script = conflict::prompt_script::install(&["replace"]);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("mem-replace");
        let (src_root, repo) = local_conflict_bundle("mem-replace-src-", "mem-replace");

        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &conflict::prompt_script::Scripted,
        )
        .unwrap();

        assert_eq!(
            remembered_conflict("macros/user.yaml"),
            Some(Remembered {
                choice: ConflictAction::Replace,
                sha256: hash_bytes(b"upstream v1\n"),
            })
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn flagged_runs_ignore_and_record_no_conflict_choices() {
        use crate::config::bundles::hash_bytes;

        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("mem-flags");
        let (src_root, repo) = local_conflict_bundle("mem-flags-src-", "mem-flags");

        install_remote(
            repo.to_str().unwrap(),
            None,
            true,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        assert!(!paths::conflict_choices_file().exists());

        fs::write(paths::macros_dir().join("user.yaml"), "local again\n").unwrap();
        let mut store = ConflictChoiceStore::load().unwrap();
        store.set_conflict(
            "macros/user.yaml",
            Remembered {
                choice: ConflictAction::Replace,
                sha256: hash_bytes(b"local again\n"),
            },
        );
        store.save().unwrap();
        commit_file(&repo, "macros/user.yaml", "upstream v2\n");
        update_bundle("mem-flags", true, &ScriptedPrompter::refusing()).unwrap();

        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("user.yaml")).unwrap(),
            "local again\n"
        );
        assert_eq!(
            remembered_conflict("macros/user.yaml"),
            Some(Remembered {
                choice: ConflictAction::Replace,
                sha256: hash_bytes(b"local again\n"),
            })
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn a_forced_install_replaces_over_a_remembered_keep_and_leaves_it_stored() {
        use crate::config::bundles::hash_bytes;

        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("mem-force-keep");
        let (src_root, repo) = local_conflict_bundle("mem-force-keep-src-", "mem-force-keep");
        let kept = Remembered {
            choice: ConflictAction::Keep,
            sha256: hash_bytes(b"local\n"),
        };
        let mut store = ConflictChoiceStore::load().unwrap();
        store.set_conflict("macros/user.yaml", kept.clone());
        store.save().unwrap();

        install_remote(
            repo.to_str().unwrap(),
            None,
            true,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        assert_eq!(conflict::prompt_script::prompts_asked(), 0);
        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("user.yaml")).unwrap(),
            "upstream v1\n"
        );
        assert_eq!(remembered_conflict("macros/user.yaml"), Some(kept));
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn an_aborted_install_saves_none_of_its_answers() {
        let _script = conflict::prompt_script::install(&["keep", "abort"]);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("mem-abort");
        let (src_root, repo) = local_conflict_bundle("mem-abort-src-", "mem-abort");
        commit_file(&repo, "macros/other.yaml", "upstream other\n");
        fs::write(paths::macros_dir().join("other.yaml"), "local other\n").unwrap();

        let err = install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &conflict::prompt_script::Scripted,
        )
        .unwrap_err();

        assert!(err.to_string().contains("aborted by user"), "got: {err}");
        assert_eq!(conflict::prompt_script::prompts_asked(), 2);
        assert!(!paths::conflict_choices_file().exists());
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn a_corrupt_choices_file_fails_an_install_before_any_file_is_written() {
        let _script = conflict::prompt_script::install(&[]);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("mem-corrupt");
        let src_root = fresh_temp_dir("mem-corrupt-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, "macros/new.yaml", "new\n");
        init_bundle_repo(&repo);
        fs::write(
            paths::conflict_choices_file(),
            "conflicts:\n  - not a map\n",
        )
        .unwrap();

        let err = install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &conflict::prompt_script::Scripted,
        )
        .unwrap_err();

        assert!(
            format!("{err:#}").contains("removing it forgets your remembered conflict choices"),
            "got: {err:#}"
        );
        assert!(!paths::macros_dir().join("new.yaml").exists());
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn a_corrupt_choices_file_fails_an_update_before_any_file_is_written() {
        let _script = conflict::prompt_script::install(&[]);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("mem-corrupt-upd");
        let src_root = fresh_temp_dir("mem-corrupt-upd-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: corrupt-upd\n");
        write_src(&repo, "macros/old.yaml", "old v1\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        commit_file(&repo, "macros/old.yaml", "old v2\n");
        commit_file(&repo, "macros/new.yaml", "new\n");
        fs::write(
            paths::conflict_choices_file(),
            "conflicts:\n  - not a map\n",
        )
        .unwrap();

        let err = update_bundle("corrupt-upd", false, &ScriptedPrompter::refusing()).unwrap_err();

        assert!(
            format!("{err:#}").contains("removing it forgets your remembered conflict choices"),
            "got: {err:#}"
        );
        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("old.yaml")).unwrap(),
            "old v1\n"
        );
        assert!(!paths::macros_dir().join("new.yaml").exists());
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    fn apply_plan_replace_all_transfers_ownership_between_bundles() {
        let dir = fresh_temp_dir("upd-transfer-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("alpha", test_metadata("https://github.com/a/alpha"))
            .unwrap();
        store
            .upsert_bundle("beta", test_metadata("https://github.com/b/beta"))
            .unwrap();
        let dst = dir.join("macros/shared.yaml");
        write_src(&dir, "macros/shared.yaml", "alpha content");
        store
            .record_file(
                "alpha",
                FileRecord {
                    path: provenance_path(&dst),
                    category: "macros".to_string(),
                    sha256: hash_file(&dst).unwrap(),
                    action: FileAction::New,
                },
            )
            .unwrap();
        let src = dir.join("beta-src/shared.yaml");
        write_src(&dir, "beta-src/shared.yaml", "beta content");
        let plan = InstallPlan {
            files: vec![PlannedFile {
                src,
                dst: dst.clone(),
                rel: PathBuf::from("shared.yaml"),
                kind: PlannedKind::Conflict,
                top_category: TopCategory::Macros,
            }],
            mcp_json: None,
        };

        let prompter = ScriptedPrompter::refusing();
        let mut run = ConflictRun::forced(ConflictAction::Replace, &prompter);
        apply_plan(&plan, &mut run, &mut store, "beta").unwrap();

        assert_eq!(fs::read_to_string(&dst).unwrap(), "beta content");
        let reloaded = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        assert!(reloaded.get("alpha").unwrap().files.is_empty());
        let beta_files = &reloaded.get("beta").unwrap().files;
        assert_eq!(beta_files.len(), 1);
        assert_eq!(beta_files[0].path, provenance_path(&dst));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn update_deletes_unmodified_obsolete_files() {
        let _guard = TestVaultConfigGuard::new("upd-obsolete-del");
        let src_root = fresh_temp_dir("upd-obsolete-del-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: obs-del\n");
        write_src(&repo, "macros/keep.yaml", "k\n");
        write_src(&repo, "macros/gone.yaml", "g\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        fs::remove_file(repo.join("macros/gone.yaml")).unwrap();
        commit_file(&repo, "macros/keep.yaml", "k2\n");

        update_bundle("obs-del", false, &ScriptedPrompter::refusing()).unwrap();

        assert!(!paths::macros_dir().join("gone.yaml").exists());
        let store = BundleStore::load().unwrap();
        let record = store.get("obs-del").unwrap();
        assert!(record.files.iter().all(|f| f.path != "macros/gone.yaml"));
        let _ = fs::remove_dir_all(&src_root);
    }

    /// Only a human's keep/delete answer is remembered: an update that
    /// deletes an unmodified obsolete file on its own records nothing.
    #[test]
    #[serial]
    fn an_unmodified_obsolete_delete_is_not_remembered() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-obsolete-del-mem");
        let src_root = fresh_temp_dir("upd-obsolete-del-mem-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: obs-del-mem\n");
        write_src(&repo, "macros/keep.yaml", "k\n");
        write_src(&repo, "macros/gone.yaml", "g\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        fs::remove_file(repo.join("macros/gone.yaml")).unwrap();
        commit_file(&repo, "macros/keep.yaml", "k2\n");

        update_bundle("obs-del-mem", false, &conflict::prompt_script::Scripted).unwrap();

        assert!(!paths::macros_dir().join("gone.yaml").exists());
        assert_eq!(conflict::prompt_script::prompts_asked(), 0);
        assert_eq!(
            ConflictChoiceStore::load()
                .unwrap()
                .obsolete("macros/gone.yaml"),
            None
        );
        assert!(!paths::conflict_choices_file().exists());
        let _ = fs::remove_dir_all(&src_root);
    }

    /// A modified agent definition whose counterpart the update ships is
    /// moved aside without a question, so there is no answer to remember.
    #[test]
    #[serial]
    fn a_backed_up_agent_definition_is_not_remembered() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-obsolete-bak-mem");
        let src_root = fresh_temp_dir("upd-obsolete-bak-mem-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: obs-bak-mem\n");
        write_src(
            &repo,
            "agents/foo/config.yaml",
            "name: foo\ninstructions: hi\n",
        );
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        let config = paths::agents_data_dir().join("foo").join("config.yaml");
        fs::write(&config, "name: foo\ninstructions: local\n").unwrap();
        fs::remove_file(repo.join("agents/foo/config.yaml")).unwrap();
        commit_file(&repo, "agents/foo/graph.yaml", "name: foo\n");

        update_bundle("obs-bak-mem", false, &conflict::prompt_script::Scripted).unwrap();

        assert!(!config.exists());
        assert_eq!(
            fs::read_to_string(config.with_extension("yaml.bak")).unwrap(),
            "name: foo\ninstructions: local\n"
        );
        assert_eq!(conflict::prompt_script::prompts_asked(), 0);
        assert_eq!(
            ConflictChoiceStore::load()
                .unwrap()
                .obsolete("agents/foo/config.yaml"),
            None
        );
        assert!(!paths::conflict_choices_file().exists());
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn update_keeps_modified_obsolete_files_non_interactively() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-obsolete-keep");
        let src_root = fresh_temp_dir("upd-obsolete-keep-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: obs-keep\n");
        write_src(&repo, "macros/keep.yaml", "k\n");
        write_src(&repo, "macros/gone.yaml", "g\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        fs::write(paths::macros_dir().join("gone.yaml"), "g-local\n").unwrap();
        fs::remove_file(repo.join("macros/gone.yaml")).unwrap();
        commit_file(&repo, "macros/keep.yaml", "k2\n");

        update_bundle("obs-keep", false, &ScriptedPrompter::refusing()).unwrap();

        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("gone.yaml")).unwrap(),
            "g-local\n"
        );
        let store = BundleStore::load().unwrap();
        let record = store.get("obs-keep").unwrap();
        assert!(record.files.iter().any(|f| f.path == "macros/gone.yaml"));
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn a_kept_obsolete_file_is_remembered_and_reused_by_the_next_update() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-obsolete-mem");
        let src_root = fresh_temp_dir("upd-obsolete-mem-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: obs-mem\n");
        write_src(&repo, "macros/keep.yaml", "k\n");
        write_src(&repo, "macros/gone.yaml", "g\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        let gone = paths::macros_dir().join("gone.yaml");
        fs::write(&gone, "g-local\n").unwrap();
        fs::remove_file(repo.join("macros/gone.yaml")).unwrap();
        commit_file(&repo, "macros/keep.yaml", "k2\n");

        {
            let _script = conflict::prompt_script::install(&["keep"]);
            update_bundle("obs-mem", false, &conflict::prompt_script::Scripted).unwrap();
        }

        let choices = ConflictChoiceStore::load().unwrap();
        assert_eq!(
            choices.obsolete("macros/gone.yaml"),
            Some(&Remembered {
                choice: ObsoleteChoice::Keep,
                sha256: hash_bytes(b"g-local\n"),
            })
        );
        assert_eq!(choices.conflict("macros/gone.yaml"), None);

        commit_file(&repo, "macros/keep.yaml", "k3\n");
        let _script = conflict::prompt_script::install(&["use previous choices"]);
        update_bundle("obs-mem", false, &conflict::prompt_script::Scripted).unwrap();

        assert_eq!(conflict::prompt_script::prompts_asked(), 1);
        assert_eq!(fs::read_to_string(&gone).unwrap(), "g-local\n");
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn a_yes_update_keeps_obsolete_files_over_a_remembered_delete() {
        let _script = conflict::prompt_script::install(&[]);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-obsolete-yes");
        let src_root = fresh_temp_dir("upd-obsolete-yes-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: obs-yes\n");
        write_src(&repo, "macros/keep.yaml", "k\n");
        write_src(&repo, "macros/gone.yaml", "g\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        let gone = paths::macros_dir().join("gone.yaml");
        fs::write(&gone, "g-local\n").unwrap();
        let delete = Remembered {
            choice: ObsoleteChoice::Delete,
            sha256: hash_bytes(b"g-local\n"),
        };
        let mut choices = ConflictChoiceStore::load().unwrap();
        choices.set_obsolete("macros/gone.yaml", delete.clone());
        choices.save().unwrap();
        fs::remove_file(repo.join("macros/gone.yaml")).unwrap();
        commit_file(&repo, "macros/keep.yaml", "k2\n");

        update_bundle("obs-yes", true, &conflict::prompt_script::Scripted).unwrap();

        assert_eq!(conflict::prompt_script::prompts_asked(), 0);
        assert_eq!(fs::read_to_string(&gone).unwrap(), "g-local\n");
        assert_eq!(
            ConflictChoiceStore::load()
                .unwrap()
                .obsolete("macros/gone.yaml"),
            Some(&delete)
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    fn apply_obsolete_delete_removes_file_and_record() {
        let dir = fresh_temp_dir("upd-obsolete-delete-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let dst = dir.join("macros/gone.yaml");
        write_src(&dir, "macros/gone.yaml", "g");
        let path = provenance_path(&dst);
        store
            .record_file(
                "omc",
                FileRecord {
                    path: path.clone(),
                    category: "macros".to_string(),
                    sha256: hash_file(&dst).unwrap(),
                    action: FileAction::New,
                },
            )
            .unwrap();

        apply_obsolete_action(
            &mut store,
            "omc",
            &path,
            &dst,
            &dir,
            ObsoleteAction::Delete,
            false,
        )
        .unwrap();

        assert!(!dst.exists());
        let reloaded = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        assert!(reloaded.get("omc").unwrap().files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_obsolete_drops_records_for_missing_files() {
        let dir = fresh_temp_dir("upd-obsolete-missing-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        store
            .record_file(
                "omc",
                FileRecord {
                    path: "macros/ghost-bundle-test.yaml".to_string(),
                    category: "macros".to_string(),
                    sha256: "0".repeat(64),
                    action: FileAction::New,
                },
            )
            .unwrap();
        let plan = InstallPlan {
            files: Vec::new(),
            mcp_json: None,
        };

        handle_obsolete_files(
            &mut store,
            "omc",
            &plan,
            &mut update_run(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert!(store.get("omc").unwrap().files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn handle_obsolete_never_touches_suspicious_recorded_paths() {
        let dir = fresh_temp_dir("upd-obsolete-suspicious-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        for hostile in ["/etc/nonexistent-coyote-test", "../escape.yaml"] {
            store
                .record_file(
                    "omc",
                    FileRecord {
                        path: hostile.to_string(),
                        category: "macros".to_string(),
                        sha256: "0".repeat(64),
                        action: FileAction::New,
                    },
                )
                .unwrap();
        }
        let plan = InstallPlan {
            files: Vec::new(),
            mcp_json: None,
        };

        handle_obsolete_files(
            &mut store,
            "omc",
            &plan,
            &mut update_run(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert_eq!(store.get("omc").unwrap().files.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn handle_obsolete_deletes_unmodified_files_without_prompting() {
        let _guard = TestVaultConfigGuard::new("upd-obsolete-unmod");
        let dir = paths::config_dir();
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let dst = dir.join("macros/gone.yaml");
        write_src(&dir, "macros/gone.yaml", "g");
        store
            .record_file(
                "omc",
                FileRecord {
                    path: "macros/gone.yaml".to_string(),
                    category: "macros".to_string(),
                    sha256: hash_file(&dst).unwrap(),
                    action: FileAction::New,
                },
            )
            .unwrap();
        let plan = InstallPlan {
            files: Vec::new(),
            mcp_json: None,
        };

        handle_obsolete_files(
            &mut store,
            "omc",
            &plan,
            &mut update_run(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert!(!dst.exists());
        assert!(store.get("omc").unwrap().files.is_empty());
    }

    #[test]
    #[serial]
    fn handle_obsolete_keeps_modified_files_non_interactively() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("upd-obsolete-mod");
        let dir = paths::config_dir();
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let dst = dir.join("macros/gone.yaml");
        write_src(&dir, "macros/gone.yaml", "local edits");
        store
            .record_file(
                "omc",
                FileRecord {
                    path: "macros/gone.yaml".to_string(),
                    category: "macros".to_string(),
                    sha256: "0".repeat(64),
                    action: FileAction::New,
                },
            )
            .unwrap();
        let plan = InstallPlan {
            files: Vec::new(),
            mcp_json: None,
        };

        handle_obsolete_files(
            &mut store,
            "omc",
            &plan,
            &mut update_run(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert_eq!(fs::read_to_string(&dst).unwrap(), "local edits");
        assert_eq!(store.get("omc").unwrap().files.len(), 1);
    }

    #[test]
    #[serial]
    fn handle_obsolete_backs_up_modified_agent_definition_conflicts() {
        let _guard = TestVaultConfigGuard::new("upd-obsolete-agent-bak");
        let dir = paths::config_dir();
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let dst = dir.join("agents/foo/config.yaml");
        write_src(&dir, "agents/foo/config.yaml", "local edits");
        store
            .record_file(
                "omc",
                FileRecord {
                    path: "agents/foo/config.yaml".to_string(),
                    category: "agents".to_string(),
                    sha256: "0".repeat(64),
                    action: FileAction::New,
                },
            )
            .unwrap();
        let plan = InstallPlan {
            files: vec![PlannedFile {
                src: dir.join("bundle-src/agents/foo/graph.yaml"),
                dst: dir.join("agents/foo/graph.yaml"),
                rel: PathBuf::from("foo/graph.yaml"),
                kind: PlannedKind::New,
                top_category: TopCategory::Agents,
            }],
            mcp_json: None,
        };

        handle_obsolete_files(
            &mut store,
            "omc",
            &plan,
            &mut update_run(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert!(!dst.exists());
        assert_eq!(
            fs::read_to_string(dir.join("agents/foo/config.yaml.bak")).unwrap(),
            "local edits"
        );
        assert!(store.get("omc").unwrap().files.is_empty());
    }

    #[test]
    #[serial]
    fn handle_obsolete_deletes_unmodified_agent_definition_conflicts() {
        let _guard = TestVaultConfigGuard::new("upd-obsolete-agent-del");
        let dir = paths::config_dir();
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let dst = dir.join("agents/foo/config.yaml");
        write_src(&dir, "agents/foo/config.yaml", "shipped content");
        store
            .record_file(
                "omc",
                FileRecord {
                    path: "agents/foo/config.yaml".to_string(),
                    category: "agents".to_string(),
                    sha256: hash_file(&dst).unwrap(),
                    action: FileAction::New,
                },
            )
            .unwrap();
        let plan = InstallPlan {
            files: vec![PlannedFile {
                src: dir.join("bundle-src/agents/foo/graph.yaml"),
                dst: dir.join("agents/foo/graph.yaml"),
                rel: PathBuf::from("foo/graph.yaml"),
                kind: PlannedKind::New,
                top_category: TopCategory::Agents,
            }],
            mcp_json: None,
        };

        handle_obsolete_files(
            &mut store,
            "omc",
            &plan,
            &mut update_run(&ScriptedPrompter::refusing()),
        )
        .unwrap();

        assert!(!dst.exists());
        assert!(!dir.join("agents/foo/config.yaml.bak").exists());
        assert!(store.get("omc").unwrap().files.is_empty());
    }

    #[test]
    fn agent_definition_conflict_matches_only_planned_counterparts() {
        let planned: HashSet<String> = [
            "agents/foo/graph.yaml".to_string(),
            "agents/bar/config.yaml".to_string(),
        ]
        .into_iter()
        .collect();

        assert!(agent_definition_conflict(
            "agents/foo/config.yaml",
            &planned
        ));
        assert!(agent_definition_conflict("agents/bar/graph.yaml", &planned));
        assert!(!agent_definition_conflict(
            "agents/foo/graph.yaml",
            &planned
        ));
        assert!(!agent_definition_conflict(
            "agents/baz/config.yaml",
            &planned
        ));
        assert!(!agent_definition_conflict(
            "agents/foo/scripts/config.yaml",
            &planned
        ));
        assert!(!agent_definition_conflict("macros/config.yaml", &planned));
    }

    #[test]
    #[serial]
    fn update_refreshes_record_metadata_and_stamps_updated_at() {
        let _guard = TestVaultConfigGuard::new("upd-meta");
        let src_root = fresh_temp_dir("upd-meta-src-");
        let repo = src_root.join("bundle");
        write_src(
            &repo,
            BUNDLE_MANIFEST_FILE,
            "name: meta-bundle\n\
             version: \"1.0\"\n\
             description: Old\n\
             homepage: https://example.com/old\n",
        );
        write_src(&repo, "macros/m.yaml", "a: 1\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        let installed_at = BundleStore::load()
            .unwrap()
            .get("meta-bundle")
            .unwrap()
            .installed_at
            .clone();
        let new_sha = commit_file(
            &repo,
            BUNDLE_MANIFEST_FILE,
            "name: meta-bundle\n\
             version: \"2.0\"\n\
             description: New\n\
             homepage: https://example.com/new\n",
        );

        update_bundle("meta-bundle", false, &ScriptedPrompter::refusing()).unwrap();

        let store = BundleStore::load().unwrap();
        let record = store.get("meta-bundle").unwrap();
        assert_eq!(record.commit, new_sha);
        assert_eq!(record.version.as_deref(), Some("2.0"));
        assert_eq!(record.description.as_deref(), Some("New"));
        assert_eq!(record.homepage.as_deref(), Some("https://example.com/new"));
        assert!(record.updated_at.is_some());
        assert_eq!(record.installed_at, installed_at);
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn update_unknown_bundle_lists_installed_names() {
        let _guard = TestVaultConfigGuard::new("upd-unknown-name");

        let err = update_bundle("nope", false, &ScriptedPrompter::refusing()).unwrap_err();
        assert!(err.to_string().contains("none are installed"), "got: {err}");

        let src_root = fresh_temp_dir("upd-unknown-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: known-bundle\n");
        write_src(&repo, "macros/m.yaml", "a: 1\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let err = update_bundle("nope", false, &ScriptedPrompter::refusing()).unwrap_err();

        assert!(
            err.to_string().contains("installed bundles: known-bundle"),
            "got: {err}"
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn update_honors_recorded_sha_pin() {
        let _guard = TestVaultConfigGuard::new("upd-pin");
        let src_root = fresh_temp_dir("upd-pin-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: pin-bundle\n");
        write_src(&repo, "macros/one.yaml", "1\n");
        let pinned = init_bundle_repo(&repo);
        install_remote(
            &format!("{}#{pinned}", repo.display()),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        let newer = commit_file(&repo, "macros/two.yaml", "2\n");
        assert_ne!(pinned, newer);

        update_bundle("pin-bundle", false, &ScriptedPrompter::refusing()).unwrap();

        let store = BundleStore::load().unwrap();
        let record = store.get("pin-bundle").unwrap();
        assert_eq!(record.commit, pinned);
        assert_eq!(record.git_ref.as_deref(), Some(pinned.as_str()));
        assert!(!paths::macros_dir().join("two.yaml").exists());
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn update_ref_override_moves_the_pin() {
        let _guard = TestVaultConfigGuard::new("upd-move-pin");
        let src_root = fresh_temp_dir("upd-move-pin-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: move-bundle\n");
        write_src(&repo, "macros/one.yaml", "1\n");
        let pinned = init_bundle_repo(&repo);
        install_remote(
            &format!("{}#{pinned}", repo.display()),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();
        let newer = commit_file(&repo, "macros/two.yaml", "2\n");

        update_bundle(
            &format!("move-bundle#{newer}"),
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let store = BundleStore::load().unwrap();
        let record = store.get("move-bundle").unwrap();
        assert_eq!(record.commit, newer);
        assert_eq!(record.git_ref.as_deref(), Some(newer.as_str()));
        assert_eq!(
            fs::read_to_string(paths::macros_dir().join("two.yaml")).unwrap(),
            "2\n"
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    fn owned_names(names: &[&str]) -> Vec<String> {
        names.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn classify_urls_and_paths_as_remote_sources() {
        for value in [
            "https://github.com/x/y",
            "git@github.com:x/y.git",
            "./bundle-dir",
            "../up",
            "/abs/path",
            "~/home-rel",
        ] {
            assert_eq!(
                classify_install_target(value, &[]),
                InstallTarget::RemoteSource,
                "value: {value}"
            );
        }
    }

    #[test]
    fn classify_categories_win_over_installed_names() {
        assert_eq!(
            classify_install_target("agents", &owned_names(&["agents"])),
            InstallTarget::Category(AssetCategory::Agents)
        );
        assert_eq!(
            classify_install_target("mcp-config", &[]),
            InstallTarget::Category(AssetCategory::McpConfig)
        );
        assert_eq!(
            classify_install_target("mcp_config", &[]),
            InstallTarget::Category(AssetCategory::McpConfig)
        );
    }

    #[test]
    fn classify_installed_names_with_optional_ref() {
        let installed = owned_names(&["omc"]);
        assert_eq!(
            classify_install_target("omc", &installed),
            InstallTarget::InstalledBundle
        );
        assert_eq!(
            classify_install_target("omc#v2", &installed),
            InstallTarget::InstalledBundle
        );
    }

    #[test]
    fn classify_bare_names_without_a_match_as_unknown() {
        assert_eq!(classify_install_target("omc", &[]), InstallTarget::Unknown);
        assert_eq!(
            classify_install_target("not-a-bundle", &owned_names(&["omc"])),
            InstallTarget::Unknown
        );
    }

    #[test]
    #[serial]
    fn install_or_update_redirects_categories_to_install_builtins() {
        let _guard = TestVaultConfigGuard::new("iou-category");

        let err = install_or_update(
            "agents",
            None,
            None,
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("--install-builtins agents"),
            "got: {err}"
        );
    }

    #[test]
    #[serial]
    fn install_or_update_unknown_name_lists_installed_bundles() {
        let _guard = TestVaultConfigGuard::new("iou-unknown");

        let err = install_or_update(
            "not-a-bundle",
            None,
            None,
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();
        assert!(err.to_string().contains("none are installed"), "got: {err}");

        let src_root = fresh_temp_dir("iou-unknown-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: known-bundle\n");
        write_src(&repo, "macros/m.yaml", "a: 1\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let err = install_or_update(
            "not-a-bundle",
            None,
            None,
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("no bundle named 'not-a-bundle'"),
            "got: {err}"
        );
        assert!(
            err.to_string().contains("installed bundles: known-bundle"),
            "got: {err}"
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    #[serial]
    fn install_or_update_category_error_hints_update_for_shadowed_bundle() {
        let _guard = TestVaultConfigGuard::new("iou-shadow");

        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle(
                "agents",
                InstallMetadata {
                    source: "https://github.com/x/agents".to_string(),
                    git_ref: None,
                    commit: "abc123".to_string(),
                    version: None,
                    description: None,
                    homepage: None,
                },
            )
            .unwrap();

        let err = install_or_update(
            "agents",
            None,
            None,
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();

        assert!(
            err.to_string().contains("--install-builtins agents"),
            "got: {err}"
        );
        assert!(
            err.to_string().contains("--update-bundle agents"),
            "got: {err}"
        );
    }

    #[test]
    #[serial]
    fn install_or_update_rejects_remote_flags_for_updates_naming_the_callers_force_flag() {
        let _guard = TestVaultConfigGuard::new("iou-flags");
        let src_root = fresh_temp_dir("iou-flags-src-");
        let repo = src_root.join("bundle");
        write_src(&repo, BUNDLE_MANIFEST_FILE, "name: flag-bundle\n");
        write_src(&repo, "macros/m.yaml", "a: 1\n");
        init_bundle_repo(&repo);
        install_remote(
            repo.to_str().unwrap(),
            None,
            false,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        let err = install_or_update(
            "flag-bundle",
            None,
            Some(InstallFilter::Macros),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "--filter/--install-force only apply to remote installs, not bundle updates"
        );

        let err = install_or_update(
            "flag-bundle",
            None,
            None,
            true,
            InstallIo {
                remedy: REPL_CONFLICT_REMEDY,
                force_flag: "--force",
                ..dot_io(&ScriptedPrompter::refusing())
            },
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "--filter/--force only apply to remote installs, not bundle updates"
        );
        let _ = fs::remove_dir_all(&src_root);
    }

    #[test]
    fn shorthand_accepts_owner_repo_and_deeper_paths() {
        assert!(is_repo_shorthand("someuser/oh-my-coyote"));
        assert!(is_repo_shorthand("group/subgroup/repo"));
        assert!(is_repo_shorthand("someuser/repo#v2"));
    }

    #[test]
    fn shorthand_rejects_urls_paths_and_bare_names() {
        assert!(!is_repo_shorthand("https://github.com/x/y"));
        assert!(!is_repo_shorthand("git@github.com:x/y.git"));
        assert!(!is_repo_shorthand("./local/dir"));
        assert!(!is_repo_shorthand("/abs/path"));
        assert!(!is_repo_shorthand("~/home/path"));
        assert!(!is_repo_shorthand("-flag/like"));
        assert!(!is_repo_shorthand("bare-name"));
        assert!(!is_repo_shorthand("a//b"));
        assert!(!is_repo_shorthand("a/b/"));
        assert!(!is_repo_shorthand("a\\b"));
        assert!(!is_repo_shorthand("a b/c"));
    }

    #[test]
    fn shorthand_expands_against_default_and_custom_hosts() {
        assert_eq!(
            expand_repo_shorthand("someuser/omc", None).unwrap(),
            "https://github.com/someuser/omc"
        );
        assert_eq!(
            expand_repo_shorthand("someuser/omc#v2", Some("git.somedomain.com")).unwrap(),
            "https://git.somedomain.com/someuser/omc#v2"
        );
        assert_eq!(
            expand_repo_shorthand("a/b", Some("https://git.x.com/")).unwrap(),
            "https://git.x.com/a/b"
        );
        assert!(expand_repo_shorthand("a/b", Some("bad/host")).is_err());
        assert!(expand_repo_shorthand("a/b", Some("")).is_err());
    }

    #[test]
    fn classify_prefers_installed_names_over_shorthand() {
        assert_eq!(
            classify_install_target("someuser/omc", &[]),
            InstallTarget::Shorthand
        );
        assert_eq!(
            classify_install_target("someuser/omc", &["someuser/omc".to_string()]),
            InstallTarget::InstalledBundle
        );
    }

    #[test]
    fn install_or_update_git_host_rejects_non_shorthand_values() {
        let err = install_or_update(
            "https://github.com/x/y",
            Some("git.x.com"),
            None,
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("--git-host only applies"),
            "got: {err}"
        );

        let err = install_or_update(
            "bare-name",
            Some("git.x.com"),
            None,
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("--git-host only applies"),
            "got: {err}"
        );
    }

    #[test]
    fn repl_install_flags_parse_git_host() {
        let parsed = parse_repl_install_flags(
            ".install",
            vec!["--git-host".to_string(), "git.x.com".to_string()].into_iter(),
        )
        .unwrap();
        assert_eq!(parsed.git_host.as_deref(), Some("git.x.com"));
        assert!(parsed.filter.is_none() && !parsed.force);

        let parsed = parse_repl_install_flags(
            ".install",
            vec!["--git-host=git.y.com".to_string(), "--force".to_string()].into_iter(),
        )
        .unwrap();
        assert_eq!(parsed.git_host.as_deref(), Some("git.y.com"));
        assert!(parsed.force);
    }

    #[test]
    fn repl_install_flags_accept_any_argument_order() {
        let parsed = parse_repl_install_flags(
            ".install",
            vec![
                "--git-host".to_string(),
                "git.x.com".to_string(),
                "owner/repo".to_string(),
                "--force".to_string(),
            ]
            .into_iter(),
        )
        .unwrap();
        assert_eq!(parsed.value.as_deref(), Some("owner/repo"));
        assert_eq!(parsed.git_host.as_deref(), Some("git.x.com"));
        assert!(parsed.filter.is_none() && parsed.force);

        let err = parse_repl_install_flags(
            ".install",
            vec!["one".to_string(), "two".to_string()].into_iter(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Unexpected argument"));

        let err = parse_repl_install_flags(".install", vec!["--bogus".to_string()].into_iter())
            .unwrap_err();
        assert!(err.to_string().contains("Unexpected argument"));
    }

    #[test]
    fn repl_install_usage_follows_command_prefix() {
        let err = install_or_update_from_repl_args(
            "",
            InstallIo {
                prefix: CommandPrefix::Slash,
                prompter: &ScriptedPrompter::refusing(),
                remedy: REPL_CONFLICT_REMEDY,
                force_flag: "--force",
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("Usage: /install"), "got: {err}");
    }

    #[test]
    fn deferred_secrets_notice_follows_command_prefix() {
        assert!(deferred_secrets_notice(CommandPrefix::Dot).contains("`.vault add <NAME>`"));
        let slash = deferred_secrets_notice(CommandPrefix::Slash);
        assert!(slash.contains("`/vault add <NAME>`"), "got: {slash}");
        assert!(
            slash.contains("`coyote --add-secret <NAME>`"),
            "got: {slash}"
        );
    }

    #[test]
    #[serial]
    fn uninstall_shorthand_resolves_a_single_source_match() {
        let _guard = TestVaultConfigGuard::new("uninst-short-one");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/someuser/omc"))
            .unwrap();
        drop(store);

        uninstall_bundle("someuser/omc", true, &ScriptedPrompter::refusing()).unwrap();

        let store = BundleStore::load().unwrap();
        assert!(store.get("omc").is_none());
    }

    #[test]
    #[serial]
    fn uninstall_shorthand_with_multiple_matches_bails_non_interactively() {
        let _script = conflict::prompt_script::install_non_interactive();
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _guard = TestVaultConfigGuard::new("uninst-short-multi");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/someuser/omc"))
            .unwrap();
        store
            .upsert_bundle(
                "omc-fork",
                test_metadata("https://git.somedomain.com/someuser/omc"),
            )
            .unwrap();
        drop(store);

        let err =
            uninstall_bundle("someuser/omc", true, &ScriptedPrompter::refusing()).unwrap_err();

        let message = err.to_string();
        assert!(
            message.starts_with("Refusing to pick between the bundles matching 'someuser/omc' ("),
            "got: {message}"
        );
        assert!(message.contains("omc-fork"), "got: {message}");
        assert!(
            message.ends_with("Re-run in a terminal or pass the exact bundle name or source URL."),
            "got: {message}"
        );
        let store = BundleStore::load().unwrap();
        assert!(store.get("omc").is_some());
        assert!(store.get("omc-fork").is_some());
    }

    #[test]
    #[serial]
    fn uninstall_exact_name_wins_over_shorthand_source_matches() {
        let _guard = TestVaultConfigGuard::new("uninst-short-name");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle(
                "someuser/omc",
                test_metadata("https://git.somedomain.com/other/repo"),
            )
            .unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/someuser/omc"))
            .unwrap();
        drop(store);

        uninstall_bundle("someuser/omc", true, &ScriptedPrompter::refusing()).unwrap();

        let store = BundleStore::load().unwrap();
        assert!(store.get("someuser/omc").is_none());
        assert!(store.get("omc").is_some());
    }

    fn owned_file_record(path: &str, contents: &str) -> FileRecord {
        FileRecord {
            path: path.to_string(),
            category: "macros".to_string(),
            sha256: hash_bytes(contents.as_bytes()),
            action: FileAction::New,
        }
    }

    /// The uninstall question under `--yes`: never asked, so no prompter
    /// is reached and `note` stays silent.
    fn yes_to_all(note: &mut dyn FnMut(&str)) -> UninstallQuestion<'_> {
        UninstallQuestion {
            assume_yes: true,
            sticky: None,
            prompter: &HeadlessPrompter,
            note,
        }
    }

    fn mcp_server_record(name: &str, action: McpAction, sha256: Option<String>) -> McpServerRecord {
        McpServerRecord {
            name: name.to_string(),
            action,
            renamed_to: None,
            sha256,
        }
    }

    #[test]
    #[serial]
    fn uninstall_deletes_intact_files_and_removes_the_bundle_record() {
        let _guard = TestVaultConfigGuard::new("uninst-intact");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("gone", test_metadata("https://github.com/x/gone"))
            .unwrap();
        let dst = paths::macros_dir().join("hello.yaml");
        fs::create_dir_all(paths::macros_dir()).unwrap();
        fs::write(&dst, "hi\n").unwrap();
        store
            .record_file("gone", owned_file_record("macros/hello.yaml", "hi\n"))
            .unwrap();

        uninstall_bundle("gone", true, &ScriptedPrompter::refusing()).unwrap();

        assert!(!dst.exists());
        assert!(
            !paths::macros_dir().exists(),
            "emptied macros dir should be pruned"
        );
        assert!(BundleStore::load().unwrap().get("gone").is_none());
    }

    #[test]
    #[serial]
    fn uninstall_keeps_modified_files_and_retains_the_record() {
        let _guard = TestVaultConfigGuard::new("uninst-modified");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("mods", test_metadata("https://github.com/x/mods"))
            .unwrap();
        let dst = paths::macros_dir().join("edited.yaml");
        fs::create_dir_all(paths::macros_dir()).unwrap();
        fs::write(&dst, "user edit\n").unwrap();
        store
            .record_file(
                "mods",
                owned_file_record("macros/edited.yaml", "original\n"),
            )
            .unwrap();

        uninstall_bundle("mods", true, &ScriptedPrompter::refusing()).unwrap();

        assert_eq!(fs::read_to_string(&dst).unwrap(), "user edit\n");
        let store = BundleStore::load().unwrap();
        let record = store.get("mods").unwrap();
        assert_eq!(record.files.len(), 1);
        assert_eq!(record.files[0].path, "macros/edited.yaml");
    }

    #[test]
    fn apply_uninstall_delete_removes_file_record_and_empty_dirs() {
        let dir = fresh_temp_dir("uninst-apply-delete-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let dst = dir.join("macros/gone.yaml");
        write_src(&dir, "macros/gone.yaml", "user edit");
        store
            .record_file("omc", owned_file_record("macros/gone.yaml", "original"))
            .unwrap();
        let mut summary = UninstallFileSummary::default();

        apply_uninstall_file_action(
            &mut store,
            "omc",
            "macros/gone.yaml",
            &dst,
            &dir,
            ObsoleteAction::Delete,
            &mut summary,
        )
        .unwrap();

        assert!(!dst.exists());
        assert!(!dir.join("macros").exists());
        assert_eq!(summary.deleted, 1);
        assert!(store.get("omc").unwrap().files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_files_drop_records_for_missing_files() {
        let dir = fresh_temp_dir("uninst-missing-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        store
            .record_file("omc", owned_file_record("macros/ghost.yaml", "gone"))
            .unwrap();
        let files = store.get("omc").unwrap().files.clone();

        let summary = uninstall_owned_files(
            &mut store,
            "omc",
            &files,
            &dir,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(
            summary,
            UninstallFileSummary {
                missing: 1,
                ..UninstallFileSummary::default()
            }
        );
        assert!(store.get("omc").unwrap().files.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_files_never_touch_unowned_files() {
        let dir = fresh_temp_dir("uninst-unowned-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        write_src(&dir, "macros/owned.yaml", "a");
        write_src(&dir, "macros/user.yaml", "mine");
        store
            .record_file("omc", owned_file_record("macros/owned.yaml", "a"))
            .unwrap();
        let files = store.get("omc").unwrap().files.clone();

        let summary = uninstall_owned_files(
            &mut store,
            "omc",
            &files,
            &dir,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(summary.deleted, 1);
        assert!(!dir.join("macros/owned.yaml").exists());
        assert_eq!(
            fs::read_to_string(dir.join("macros/user.yaml")).unwrap(),
            "mine"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn uninstall_files_keep_records_when_deletion_fails_and_continue() {
        use std::os::unix::fs::PermissionsExt;

        struct RestorePerms(PathBuf);
        impl Drop for RestorePerms {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }

        let dir = fresh_temp_dir("uninst-fail-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        write_src(&dir, "locked/stuck.yaml", "a");
        write_src(&dir, "macros/ok.yaml", "b");
        store
            .record_file("omc", owned_file_record("locked/stuck.yaml", "a"))
            .unwrap();
        store
            .record_file("omc", owned_file_record("macros/ok.yaml", "b"))
            .unwrap();
        let locked = dir.join("locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
        let restore = RestorePerms(locked.clone());
        let probe = locked.join(".write-probe");
        if fs::write(&probe, "x").is_ok() {
            // A privileged user bypasses permission bits; the failure path
            // cannot be provoked this way.
            let _ = fs::remove_file(&probe);
            drop(restore);
            let _ = fs::remove_dir_all(&dir);
            return;
        }
        let files = store.get("omc").unwrap().files.clone();

        let summary = uninstall_owned_files(
            &mut store,
            "omc",
            &files,
            &dir,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();
        drop(restore);

        assert_eq!(summary.failed, 1);
        assert_eq!(summary.deleted, 1);
        assert!(dir.join("locked/stuck.yaml").exists());
        assert!(!dir.join("macros/ok.yaml").exists());
        let paths: Vec<&str> = store
            .get("omc")
            .unwrap()
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect();
        assert_eq!(paths, vec!["locked/stuck.yaml"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_files_skip_suspicious_recorded_paths() {
        let dir = fresh_temp_dir("uninst-suspicious-");
        let config_dir = dir.join("config");
        fs::create_dir_all(&config_dir).unwrap();
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        write_src(&dir, "evil.yaml", "outside");
        let abs_victim = dir.join("abs.yaml");
        fs::write(&abs_victim, "outside").unwrap();
        store
            .record_file("omc", owned_file_record("../evil.yaml", "outside"))
            .unwrap();
        store
            .record_file(
                "omc",
                owned_file_record(abs_victim.to_str().unwrap(), "outside"),
            )
            .unwrap();
        let files = store.get("omc").unwrap().files.clone();

        let summary = uninstall_owned_files(
            &mut store,
            "omc",
            &files,
            &config_dir,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(summary.failed, 2);
        assert_eq!(summary.deleted, 0);
        assert!(dir.join("evil.yaml").exists());
        assert!(abs_victim.exists());
        assert_eq!(store.get("omc").unwrap().files.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_mcp_keeps_replaced_entries_and_drops_the_record() {
        let dir = fresh_temp_dir("uninst-mcp-replaced-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        store
            .record_mcp_servers(
                "omc",
                vec![mcp_server_record("srv", McpAction::Replaced, None)],
            )
            .unwrap();
        let mcp = dir.join("mcp.json");
        write_mcp(
            &mcp,
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "echo"}}}"#,
        );
        let servers = store.get("omc").unwrap().mcp_servers.clone();

        let summary = uninstall_mcp_entries(
            &mut store,
            "omc",
            &servers,
            &mcp,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(summary.kept, vec!["srv"]);
        assert!(summary.removed.is_empty());
        let written: McpServersConfig =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        assert!(written.mcp_servers.contains_key("srv"));
        assert!(store.get("omc").unwrap().mcp_servers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_mcp_removes_intact_entries_and_leaves_unowned_keys() {
        let dir = fresh_temp_dir("uninst-mcp-intact-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let mcp = dir.join("mcp.json");
        write_mcp(
            &mcp,
            r#"{"mcpServers": {
                "srv": {"type": "stdio", "command": "echo"},
                "user-srv": {"type": "stdio", "command": "mine"}
            }}"#,
        );
        let parsed: McpServersConfig =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        let hash = hash_bytes(
            serde_json::to_string(parsed.mcp_servers.get("srv").unwrap())
                .unwrap()
                .as_bytes(),
        );
        store
            .record_mcp_servers(
                "omc",
                vec![mcp_server_record("srv", McpAction::Added, Some(hash))],
            )
            .unwrap();
        let servers = store.get("omc").unwrap().mcp_servers.clone();

        let summary = uninstall_mcp_entries(
            &mut store,
            "omc",
            &servers,
            &mcp,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(summary.removed, vec!["srv"]);
        assert!(summary.kept.is_empty());
        let written: McpServersConfig =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        assert!(!written.mcp_servers.contains_key("srv"));
        assert!(written.mcp_servers.contains_key("user-srv"));
        assert!(store.get("omc").unwrap().mcp_servers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_mcp_preserves_allowed_tools_on_surviving_entries() {
        let dir = fresh_temp_dir("uninst-mcp-allowed-tools-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let mcp = dir.join("mcp.json");
        write_mcp(
            &mcp,
            r#"{"mcpServers": {
                "srv": {"type": "stdio", "command": "echo"},
                "user-srv": {"type": "stdio", "command": "mine", "allowedTools": ["get_*", "list_issues"]}
            }}"#,
        );
        let parsed: McpServersConfig =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        let hash = hash_bytes(
            serde_json::to_string(parsed.mcp_servers.get("srv").unwrap())
                .unwrap()
                .as_bytes(),
        );
        store
            .record_mcp_servers(
                "omc",
                vec![mcp_server_record("srv", McpAction::Added, Some(hash))],
            )
            .unwrap();
        let servers = store.get("omc").unwrap().mcp_servers.clone();

        let summary = uninstall_mcp_entries(
            &mut store,
            "omc",
            &servers,
            &mcp,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(summary.removed, vec!["srv"]);
        let raw = fs::read_to_string(&mcp).unwrap();
        assert!(raw.contains("allowedTools"));
        let written: McpServersConfig = serde_json::from_str(&raw).unwrap();
        assert_eq!(
            written.mcp_servers.get("user-srv").unwrap().allowed_tools,
            Some(vec!["get_*".to_string(), "list_issues".to_string()])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_mcp_reports_referenced_secrets_without_removing_them() {
        let dir = fresh_temp_dir("uninst-mcp-secrets-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let mcp = dir.join("mcp.json");
        write_mcp(
            &mcp,
            r#"{"mcpServers": {
                "srv": {
                    "type": "stdio",
                    "command": "echo",
                    "env": {"TOKEN": "{{OMC_TOKEN}}", "ORG": "{{OMC_ORG}}"}
                }
            }}"#,
        );
        let parsed: McpServersConfig =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        let hash = hash_bytes(
            serde_json::to_string(parsed.mcp_servers.get("srv").unwrap())
                .unwrap()
                .as_bytes(),
        );
        store
            .record_mcp_servers(
                "omc",
                vec![mcp_server_record("srv", McpAction::Added, Some(hash))],
            )
            .unwrap();
        let servers = store.get("omc").unwrap().mcp_servers.clone();

        let summary = uninstall_mcp_entries(
            &mut store,
            "omc",
            &servers,
            &mcp,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(summary.removed, vec!["srv"]);
        assert_eq!(summary.secrets, vec!["OMC_ORG", "OMC_TOKEN"]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_mcp_keeps_modified_entries_and_their_records() {
        let dir = fresh_temp_dir("uninst-mcp-modified-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let mcp = dir.join("mcp.json");
        write_mcp(
            &mcp,
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "edited"}}}"#,
        );
        store
            .record_mcp_servers(
                "omc",
                vec![mcp_server_record(
                    "srv",
                    McpAction::Added,
                    Some("0".repeat(64)),
                )],
            )
            .unwrap();
        let servers = store.get("omc").unwrap().mcp_servers.clone();

        let summary = uninstall_mcp_entries(
            &mut store,
            "omc",
            &servers,
            &mcp,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(summary.kept, vec!["srv"]);
        assert!(summary.removed.is_empty());
        let written: McpServersConfig =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        assert!(written.mcp_servers.contains_key("srv"));
        assert_eq!(store.get("omc").unwrap().mcp_servers.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn uninstall_mcp_keeps_legacy_records_without_a_hash() {
        let dir = fresh_temp_dir("uninst-mcp-legacy-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let mcp = dir.join("mcp.json");
        write_mcp(
            &mcp,
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "echo"}}}"#,
        );
        store
            .record_mcp_servers(
                "omc",
                vec![mcp_server_record("srv", McpAction::Added, None)],
            )
            .unwrap();
        let servers = store.get("omc").unwrap().mcp_servers.clone();

        let summary = uninstall_mcp_entries(
            &mut store,
            "omc",
            &servers,
            &mcp,
            &mut yes_to_all(&mut |_| {}),
        )
        .unwrap();

        assert_eq!(summary.kept, vec!["srv"]);
        let written: McpServersConfig =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        assert!(written.mcp_servers.contains_key("srv"));
        assert_eq!(store.get("omc").unwrap().mcp_servers.len(), 1);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    #[serial]
    fn uninstall_unknown_name_lists_installed_and_url_spelling_resolves() {
        let _guard = TestVaultConfigGuard::new("uninst-unknown");

        let err = uninstall_bundle("nope", true, &ScriptedPrompter::refusing()).unwrap_err();
        assert!(err.to_string().contains("none are installed"), "got: {err}");

        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let err = uninstall_bundle("nope", true, &ScriptedPrompter::refusing()).unwrap_err();
        assert!(
            err.to_string().contains("installed bundles: omc"),
            "got: {err}"
        );

        uninstall_bundle(
            "git@github.com:x/omc.git",
            true,
            &ScriptedPrompter::refusing(),
        )
        .unwrap();

        assert!(BundleStore::load().unwrap().get("omc").is_none());
    }

    #[test]
    #[serial]
    fn uninstall_refuses_non_interactive_without_yes() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install_non_interactive();
        let _guard = TestVaultConfigGuard::new("uninst-non-tty");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();

        let err = uninstall_bundle("omc", false, &ScriptedPrompter::refusing()).unwrap_err();

        let message = err.to_string();
        assert!(
            message.starts_with("Refusing to uninstall bundle 'omc'"),
            "got: {message}"
        );
        let (_, remedy) = message
            .split_once("Re-run in a terminal")
            .unwrap_or_else(|| panic!("got: {message}"));
        assert_eq!(remedy, " or pass --yes.", "got: {message}");
        assert!(BundleStore::load().unwrap().get("omc").is_some());
    }

    /// Under the full-screen UI the uninstall confirmation is a Confirm
    /// through the prompter, defaulting to no.
    #[test]
    #[serial]
    fn uninstall_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _guard = TestVaultConfigGuard::new("uninst-tui");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        drop(store);

        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(false)]);
        uninstall_bundle("omc", false, &prompter).unwrap();
        assert!(BundleStore::load().unwrap().get("omc").is_some());
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, PromptAction::Confirm);
        assert_eq!(requests[0].question, "Uninstall bundle 'omc'?");
        assert_eq!(requests[0].default, Some(serde_json::json!(false)));
        assert_eq!(
            requests[0].help.as_deref(),
            Some("Bundle 'omc' owns 0 file(s) and 0 mcp.json server(s).")
        );

        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);
        uninstall_bundle("omc", false, &prompter).unwrap();
        assert!(BundleStore::load().unwrap().get("omc").is_none());
    }

    /// Under the full-screen UI an ambiguous shorthand is a closed select
    /// over the described candidates, through the prompter.
    #[test]
    #[serial]
    fn uninstall_candidate_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _guard = TestVaultConfigGuard::new("uninst-candidate-tui");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/someuser/omc"))
            .unwrap();
        store
            .upsert_bundle(
                "omc-fork",
                test_metadata("https://git.somedomain.com/someuser/omc"),
            )
            .unwrap();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected(
            "omc-fork (https://git.somedomain.com/someuser/omc)".into(),
        )]);

        let picked = select_uninstall_candidate(&store, "someuser/omc", &prompter).unwrap();

        assert_eq!(picked.as_deref(), Some("omc-fork"));
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, PromptAction::Select);
        assert_eq!(
            requests[0].question,
            "Multiple bundles match 'someuser/omc'; which one should be uninstalled?"
        );
        assert!(requests[0].closed);
        assert_eq!(
            requests[0].options,
            [
                "omc (https://github.com/someuser/omc)",
                "omc-fork (https://git.somedomain.com/someuser/omc)",
            ]
        );

        let err =
            select_uninstall_candidate(&store, "someuser/omc", &HeadlessPrompter).unwrap_err();
        assert!(NeedsHuman::caused(&err), "{err:#}");

        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected("other".into())]);
        let err = select_uninstall_candidate(&store, "someuser/omc", &prompter).unwrap_err();
        assert!(
            format!("{err:#}").contains("'other' is not one of the offered options"),
            "got: {err:#}"
        );
    }

    /// Under the full-screen UI a locally modified file is a closed select
    /// through the prompter; --yes still keeps it without asking.
    #[test]
    #[serial]
    fn resolve_uninstall_action_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let mut sticky = None;
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Selected("delete".into()),
            PromptAnswer::Selected(keep_or_delete_option(ObsoleteChoice::Delete, true)),
        ]);

        let action = resolve_uninstall_action(
            "File macros/a.yaml was modified locally after install",
            false,
            &mut sticky,
            &prompter,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(action, ObsoleteAction::Delete);
        assert_eq!(sticky, None);

        let action = resolve_uninstall_action(
            "File macros/b.yaml was modified locally after install",
            false,
            &mut sticky,
            &prompter,
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(action, ObsoleteAction::Delete);
        assert_eq!(sticky, Some(ObsoleteAction::Delete));

        let requests = prompter.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].action, PromptAction::Select);
        assert_eq!(
            requests[0].question,
            "File macros/a.yaml was modified locally after install"
        );
        assert!(requests[0].closed);
        assert_eq!(requests[0].options, conflict::keep_or_delete_options());

        let action = resolve_uninstall_action(
            "File macros/c.yaml was modified locally after install",
            true,
            &mut None,
            &ScriptedPrompter::refusing(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(action, ObsoleteAction::Keep);
    }

    /// Under the full-screen UI with no human to answer, the modified
    /// item is kept, and so is every later one; the note says nobody
    /// could be asked.
    #[test]
    #[serial]
    fn resolve_uninstall_action_with_no_human_keeps_the_file() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let mut sticky = None;
        let mut notes = Vec::new();

        let action = resolve_uninstall_action(
            "File macros/a.yaml was modified locally after install",
            false,
            &mut sticky,
            &HeadlessPrompter,
            &mut |note| notes.push(note.to_string()),
        )
        .unwrap();

        assert_eq!(action, ObsoleteAction::Keep);
        assert_eq!(sticky, Some(ObsoleteAction::Keep));
        assert_eq!(
            notes,
            ["Kept the locally modified items: nobody could be asked."]
        );
    }

    /// On a terminal with no human to answer (a headless run), the
    /// modified item is kept like a cancelled question keeps it, and the
    /// note says who was missing.
    #[test]
    #[serial]
    fn a_headless_uninstall_question_keeps_the_file() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let mut sticky = None;
        let mut notes = Vec::new();

        let action = resolve_uninstall_action(
            "File macros/a.yaml was modified locally after install",
            false,
            &mut sticky,
            &HeadlessPrompter,
            &mut |note| notes.push(note.to_string()),
        )
        .unwrap();

        assert_eq!(action, ObsoleteAction::Keep);
        assert_eq!(sticky, Some(ObsoleteAction::Keep));
        assert_eq!(
            notes,
            ["Kept the locally modified items: nobody could be asked."]
        );
    }

    /// A headless uninstall of a bundle with a modified file and a
    /// modified mcp.json server keeps both and says so once: the first
    /// unanswerable question settles the whole run.
    #[test]
    #[serial]
    fn a_headless_uninstall_prints_the_kept_note_once() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let dir = fresh_temp_dir("uninst-headless-once-");
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        write_src(&dir, "macros/edited.yaml", "user edit");
        store
            .record_file("omc", owned_file_record("macros/edited.yaml", "original"))
            .unwrap();
        let mcp = dir.join("mcp.json");
        write_mcp(
            &mcp,
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "edited"}}}"#,
        );
        store
            .record_mcp_servers(
                "omc",
                vec![mcp_server_record(
                    "srv",
                    McpAction::Added,
                    Some(hash_bytes(b"original")),
                )],
            )
            .unwrap();
        let record = store.get("omc").unwrap().clone();
        let mut notes = Vec::new();
        let mut question = UninstallQuestion {
            assume_yes: false,
            sticky: None,
            prompter: &HeadlessPrompter,
            note: &mut |note| notes.push(note.to_string()),
        };

        let files =
            uninstall_owned_files(&mut store, "omc", &record.files, &dir, &mut question).unwrap();
        let servers =
            uninstall_mcp_entries(&mut store, "omc", &record.mcp_servers, &mcp, &mut question)
                .unwrap();

        assert_eq!(files.kept, 1);
        assert_eq!(servers.kept, vec!["srv"]);
        assert_eq!(question.sticky, Some(ObsoleteAction::Keep));
        assert_eq!(
            notes,
            ["Kept the locally modified items: nobody could be asked."]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// A delete-all answer about the owned files does not carry into the
    /// mcp.json loop: the modified server is asked about on its own and
    /// a keep there keeps it.
    #[test]
    #[serial]
    fn delete_all_on_the_files_loop_does_not_carry_into_the_mcp_loop() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let guard = TestVaultConfigGuard::new("uninst-delete-all-files-only");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();
        let edited = guard.path.join("macros/edited.yaml");
        write_src(&guard.path, "macros/edited.yaml", "user edit");
        store
            .record_file("omc", owned_file_record("macros/edited.yaml", "original"))
            .unwrap();
        let mcp = paths::mcp_config_file();
        write_mcp(
            &mcp,
            r#"{"mcpServers": {"srv": {"type": "stdio", "command": "edited"}}}"#,
        );
        store
            .record_mcp_servers(
                "omc",
                vec![mcp_server_record(
                    "srv",
                    McpAction::Added,
                    Some(hash_bytes(b"original")),
                )],
            )
            .unwrap();
        drop(store);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Confirmed(true),
            PromptAnswer::Selected(keep_or_delete_option(ObsoleteChoice::Delete, true)),
            PromptAnswer::Selected("keep".into()),
        ]);

        uninstall_bundle("omc", false, &prompter).unwrap();

        assert!(!edited.exists(), "delete-all must delete the owned file");
        let servers: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&mcp).unwrap()).unwrap();
        assert!(
            servers["mcpServers"]["srv"].is_object(),
            "keep must leave the server in mcp.json: {servers}"
        );
        let store = BundleStore::load().unwrap();
        let record = store.get("omc").unwrap();
        assert!(record.files.is_empty());
        assert_eq!(record.mcp_servers.len(), 1);
        let requests = prompter.requests();
        let asked: Vec<(PromptAction, &str)> = requests
            .iter()
            .map(|req| (req.action, req.question.as_str()))
            .collect();
        assert_eq!(
            asked,
            vec![
                (PromptAction::Confirm, "Uninstall bundle 'omc'?"),
                (
                    PromptAction::Select,
                    "File macros/edited.yaml was modified locally after install"
                ),
                (
                    PromptAction::Select,
                    "MCP server 'srv' was modified locally after install"
                ),
            ]
        );
    }

    /// Closing the uninstall question keeps the modified file and keeps
    /// every later one without asking again; the note says so once.
    #[test]
    #[serial]
    fn cancelling_the_uninstall_question_keeps_the_file() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let mut sticky = None;
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
        let mut notes = Vec::new();
        let mut note = |note: &str| notes.push(note.to_string());

        let first = resolve_uninstall_action(
            "File macros/a.yaml was modified locally after install",
            false,
            &mut sticky,
            &prompter,
            &mut note,
        )
        .unwrap();
        let second = resolve_uninstall_action(
            "File macros/b.yaml was modified locally after install",
            false,
            &mut sticky,
            &prompter,
            &mut note,
        )
        .unwrap();

        assert_eq!(first, ObsoleteAction::Keep);
        assert_eq!(second, ObsoleteAction::Keep);
        assert_eq!(sticky, Some(ObsoleteAction::Keep));
        assert_eq!(prompter.requests().len(), 1);
        assert_eq!(
            notes,
            ["Kept the locally modified items: the question was cancelled."]
        );
    }

    /// Ctrl-C at the uninstall question stops the uninstall with an error
    /// instead of keeping the file and moving on.
    #[test]
    #[serial]
    fn interrupting_the_uninstall_question_aborts_the_uninstall() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install(&[]);
        let mut sticky = None;
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Interrupted]);
        let mut notes = Vec::new();

        let err = resolve_uninstall_action(
            "File macros/a.yaml was modified locally after install",
            false,
            &mut sticky,
            &prompter,
            &mut |note| notes.push(note.to_string()),
        )
        .unwrap_err();

        assert!(PromptCancelled::interrupted(&err), "{err:#}");
        assert_eq!(sticky, None);
        assert!(notes.is_empty(), "{notes:?}");
    }

    #[test]
    #[serial]
    fn select_uninstall_candidate_with_a_forced_non_tty_bails_without_asking() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = conflict::prompt_script::install_non_interactive();
        let _guard = TestVaultConfigGuard::new("uninst-candidate-non-tty");
        let mut store = BundleStore::load().unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/someuser/omc"))
            .unwrap();
        store
            .upsert_bundle(
                "omc-fork",
                test_metadata("https://git.somedomain.com/someuser/omc"),
            )
            .unwrap();

        let err = select_uninstall_candidate(&store, "someuser/omc", &ScriptedPrompter::refusing())
            .unwrap_err();

        let message = err.to_string();
        assert!(
            message.starts_with("Refusing to pick between the bundles matching 'someuser/omc' ("),
            "got: {message}"
        );
        assert!(
            message.ends_with("non-interactively. Re-run in a terminal or pass the exact bundle name or source URL."),
            "got: {message}"
        );
    }

    #[test]
    #[serial]
    fn record_mcp_merge_stores_entry_hashes() {
        let _guard = TestVaultConfigGuard::new("uninst-merge-hash");
        let dir = fresh_temp_dir("uninst-merge-hash-");
        let remote = dir.join("remote.json");
        let target = dir.join("target.json");
        write_mcp(&remote, FIXTURE_REMOTE);
        let mut store = BundleStore::load_from(dir.join("installed-bundles.yaml")).unwrap();
        store
            .upsert_bundle("omc", test_metadata("https://github.com/x/omc"))
            .unwrap();

        let report = merge_mcp_json(
            None,
            &remote,
            &target,
            false,
            &HashSet::new(),
            false,
            dot_io(&ScriptedPrompter::refusing()),
        )
        .unwrap();
        record_mcp_merge(&mut store, "omc", &report).unwrap();

        let written: McpServersConfig =
            serde_json::from_str(&fs::read_to_string(&target).unwrap()).unwrap();
        let expected = hash_bytes(
            serde_json::to_string(written.mcp_servers.get("alpha").unwrap())
                .unwrap()
                .as_bytes(),
        );
        let record = store.get("omc").unwrap();
        let alpha = record
            .mcp_servers
            .iter()
            .find(|s| s.name == "alpha")
            .unwrap();
        assert_eq!(alpha.sha256.as_deref(), Some(expected.as_str()));
        let _ = fs::remove_dir_all(&dir);
    }
}
