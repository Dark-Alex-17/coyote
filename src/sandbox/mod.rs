use anyhow::{Context, Result, anyhow, bail};
use rust_embed::RustEmbed;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::{env, io};
use which::which;

pub(crate) mod kit;
#[cfg(test)]
mod live_tests;
pub(crate) mod mcp_credentials;
mod mesh;
mod mixins;
pub(crate) mod preflight;
pub(crate) mod worker_box;

pub(crate) use mcp_credentials::sandbox_secret_env_var;

use crate::config::AppConfig;
use crate::config::CONFIG_FILE_NAME;
use crate::config::Config;
use crate::config::VAULT_DATA_FILE_NAME;
use crate::config::paths;
use crate::mcp::McpServer;
use crate::mcp::oauth;
use crate::rag::RagData;
use crate::sandbox::mcp_credentials::{CredentialSource, MCP_MIXIN_NAME};
use crate::sandbox::mesh::{MeshForward, MeshSandboxPlan};
use crate::sandbox::mixins::DiscoveredKit;
use crate::utils::fs::write_private_atomic;
use crate::utils::{get_env_name, run_command_with_output};
use crate::vault::SECRET_RE;
use crate::vault::Vault;

const SBX_BINARY: &str = "sbx";
pub(crate) const SANDBOX_ENV_FLAG: &str = "IS_SANDBOX";
/// Oldest sbx release Coyote supports for its kits.
const MIN_SBX_VERSION: (u64, u64, u64) = (0, 45, 0);

#[derive(RustEmbed)]
#[folder = "assets/sbx-kit/"]
#[exclude = "**/.*"]
struct EmbeddedKit;

#[derive(Debug, PartialEq, Eq)]
pub struct SandboxInvocation {
    pub name: Option<String>,
    pub fresh: bool,
    pub forwarded: Vec<OsString>,
}

/// Runs before clap so that every other flag reaches the inner Coyote
/// untouched, even one the host binary does not know.
pub fn split_sandbox_args(args: &[OsString]) -> Result<Option<SandboxInvocation>> {
    let separator = args
        .iter()
        .position(|arg| arg == "--")
        .unwrap_or(args.len());
    let (options, trailing) = args.split_at(separator);
    if !options
        .iter()
        .any(|arg| arg == "--sandbox" || has_prefix(arg, "--sandbox="))
    {
        return Ok(None);
    }

    let mut invocation = SandboxInvocation {
        name: None,
        fresh: false,
        forwarded: Vec::with_capacity(args.len()),
    };
    let mut options = options.iter();
    while let Some(arg) = options.next() {
        if arg == "--sandbox" {
            continue;
        }
        if arg == "--fresh" {
            invocation.fresh = true;
            continue;
        }
        if has_prefix(arg, "--sandbox=") {
            bail!("--sandbox takes no value; pass the name with --sandbox-name <NAME>");
        }
        if has_prefix(arg, "--fresh=") {
            bail!("--fresh takes no value");
        }
        let value = if arg == "--sandbox-name" {
            sandbox_name_value(options.next().ok_or_else(missing_name_value)?)?
        } else if has_prefix(arg, "--sandbox-name=") {
            sandbox_name_value(arg)?.split_off("--sandbox-name=".len())
        } else {
            invocation.forwarded.push(arg.clone());
            continue;
        };
        if value.trim().is_empty() {
            return Err(missing_name_value());
        }
        if value.starts_with('-') {
            bail!("--sandbox-name requires a value (got '{value}', which looks like a flag)");
        }
        if invocation.name.replace(value).is_some() {
            bail!("--sandbox-name given more than once");
        }
    }
    invocation.forwarded.extend_from_slice(trailing);

    Ok(Some(invocation))
}

fn has_prefix(arg: &OsStr, prefix: &str) -> bool {
    arg.as_encoded_bytes().starts_with(prefix.as_bytes())
}

fn missing_name_value() -> anyhow::Error {
    anyhow!("--sandbox-name requires a value")
}

fn sandbox_name_value(value: &OsString) -> Result<String> {
    value
        .to_str()
        .map(str::to_string)
        .ok_or_else(|| anyhow!("--sandbox-name must be valid UTF-8"))
}

pub fn launch(invocation: SandboxInvocation) -> Result<i32> {
    let SandboxInvocation {
        name,
        fresh,
        forwarded,
    } = invocation;
    ensure_sbx_installed()?;
    bail_if_nested()?;

    let name = resolve_name(name)?;
    let kit_path = resolve_kit_path()?;

    let config_path = paths::config_file();
    if !config_path.exists() {
        bail!("No Coyote config found. Run `coyote` on your host to complete setup first.");
    }
    let (config, config_content) = Config::load_from_file(&config_path)?;

    // Preflight runs before any `sbx secret set` (LLM key included) and
    // before the vault is opened: a refused composition must register no
    // sbx secret (an MCP token would otherwise sit under a service id the
    // base kit binds) and must not ask for a vault password it will not use.
    let abstract_sockets = cfg!(any(target_os = "linux", target_os = "android"));
    let mesh_plan = launch_mesh_plan(fresh, || mesh::plan(&config.mesh, abstract_sockets));
    let mixin_plan = if fresh {
        None
    } else {
        plan_generated_mixin(mesh_plan.forward())?
    };
    let mixin_yaml = mixin_plan.as_ref().map(|plan| plan.yaml.as_str());
    for warning in mesh::launch_warnings(&mesh_plan, &name, abstract_sockets, mesh::tcp_accepts) {
        eprintln!("{warning}");
    }
    let composition = if sandbox_exists(&name)? {
        None
    } else {
        Some(check_composition(&kit_path, mixin_plan.as_ref())?)
    };

    let bootstrap = AppConfig {
        vault_password_file: config.vault_password_file.clone(),
        secrets_provider: config.secrets_provider.clone(),
        ..AppConfig::default()
    };
    let vault = Vault::init(&bootstrap)?;
    let registered = sbx_registered_secrets()?;
    inject_llm_secret(&config_content, &vault, &registered.services)?;
    let mut custom_plans: BTreeMap<String, CustomSecretPlan> = BTreeMap::new();
    if !fresh {
        collect_rag_custom_secrets(&mut custom_plans)?;
    }

    if let Some(plan) = &mixin_plan {
        provision_mcp_secrets(&vault, &registered, &plan.credentials, &mut custom_plans)?;
    }
    let new_custom_envs = provision_custom_secrets(&vault, &registered, custom_plans)?;

    if let Some((discovered, generated)) = composition {
        mixins::log_discovery(&discovered);
        create_sandbox(
            &name,
            &kit_path,
            &discovered,
            generated.as_ref().map(|kit| kit.dir.as_path()),
            Path::new("."),
        )?;
        persist_mixin_hash(&name, mixin_yaml);
        if !fresh {
            let config_dir = paths::config_dir();
            let config_override =
                select_config_override(&mesh_plan, &name, &config_dir, &config_path, |path| {
                    fs::read_to_string(path)
                        .with_context(|| format!("Failed to read {}", path.display()))
                });
            if let ConfigOverride::Unavailable(warning) = &config_override {
                eprintln!("{warning}");
            }
            let copied = copy_host_files(&name, config_override.content(), CopyPolicy::Full)?;
            if let Some(warning) =
                post_copy_warning(&name, &config_dir, &mesh_plan, &copied.config_override)
            {
                eprintln!("{warning}");
            }
        }
    } else {
        info!("Re-attaching to existing sandbox '{name}'");
        if !fresh {
            warn_if_mixin_drifted(&name, mixin_yaml);
            if !new_custom_envs.is_empty() {
                eprintln!(
                    "Custom secret env var(s) {} were just registered; restart sandbox \
                     '{name}' for them to appear in its environment.",
                    mcp_credentials::quoted_list(&new_custom_envs)
                );
            }
        }
    }

    exec_coyote(&name, &forwarded)
}

pub(crate) fn ensure_sbx_installed() -> Result<()> {
    which(SBX_BINARY).map_err(|_| {
        anyhow!(
            "`sbx` binary not found in PATH.\n\n\
             Install Docker Sandboxes:\n  https://docs.docker.com/ai/sandboxes/get-started/"
        )
    })?;

    let (success, stdout, stderr) = match run_command_with_output(SBX_BINARY, &["version"], None) {
        Ok(output) => output,
        Err(err) => {
            warn!("Could not run `sbx version` ({err:#}); proceeding");
            return Ok(());
        }
    };
    if !success {
        warn!("`sbx version` exited with an error; proceeding");
        return Ok(());
    }

    check_sbx_version(parse_sbx_version(&format!("{stdout}\n{stderr}")))
}

fn parse_sbx_version(text: &str) -> Option<(u64, u64, u64)> {
    text.split_whitespace().find_map(|token| {
        let parts: Vec<u64> = token
            .strip_prefix('v')?
            .split('.')
            .map(|part| part.parse().ok())
            .collect::<Option<_>>()?;
        match parts.as_slice() {
            [major, minor, patch] => Some((*major, *minor, *patch)),
            _ => None,
        }
    })
}

fn check_sbx_version(parsed: Option<(u64, u64, u64)>) -> Result<()> {
    let Some(found) = parsed else {
        warn!("Could not determine the sbx version; proceeding");
        return Ok(());
    };
    if found < MIN_SBX_VERSION {
        let (major, minor, patch) = found;
        let (min_major, min_minor, min_patch) = MIN_SBX_VERSION;
        bail!(
            "sbx v{major}.{minor}.{patch} is too old: Coyote's sandbox kits use the v3 kit \
             format, which needs sbx v{min_major}.{min_minor}.{min_patch} or newer \
             (https://docs.docker.com/ai/sandboxes/get-started/)"
        );
    }

    Ok(())
}

pub(crate) fn bail_if_nested() -> Result<()> {
    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        bail!("Refusing to nest sandboxes: ${SANDBOX_ENV_FLAG} is set, already inside one");
    }

    Ok(())
}

fn resolve_name(name: Option<String>) -> Result<String> {
    let Some(name) = name else {
        let cwd = env::current_dir().context("Failed to determine current directory")?;
        let basename = cwd.file_name().and_then(|s| s.to_str()).ok_or_else(|| {
            anyhow!(
                "Could not derive sandbox name from current directory; pass --sandbox-name <NAME>"
            )
        })?;
        return name_from_basename(basename);
    };

    let sanitized = sanitize_name(&name);
    if sanitized.is_empty() {
        bail!("Sandbox name '{name}' sanitizes to an empty string");
    }

    Ok(sanitized)
}

fn name_from_basename(basename: &str) -> Result<String> {
    let sanitized = sanitize_name(basename);
    if sanitized.is_empty() {
        bail!(
            "Could not derive a valid sandbox name from '{basename}'; pass --sandbox-name <NAME>"
        );
    }

    Ok(sanitized)
}

fn sanitize_name(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut last_was_dash = false;
    for ch in input.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_was_dash = false;
        } else if !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }

    out.trim_matches('-').to_string()
}

fn resolve_kit_path() -> Result<PathBuf> {
    if let Some(path) = paths::sandbox_kit_override() {
        if !path.exists() {
            bail!(
                "$COYOTE_SANDBOX_KIT is set but path does not exist: {}",
                path.display()
            );
        }

        kit::load(&path)?.check_workload()?;
        debug!(
            "Using kit override from $COYOTE_SANDBOX_KIT: {}",
            path.display()
        );

        return Ok(path);
    }

    extract_embedded_kit()
}

fn extract_embedded_kit() -> Result<PathBuf> {
    let root = paths::sbx_kits_dir();
    let kit_dir = paths::base_kit_dir();
    let hash_file = paths::base_kit_hash_file();
    let new_hash = compute_kit_hash()?;
    if let Ok(existing) = fs::read_to_string(&hash_file)
        && existing == new_hash
        && kit_dir.is_dir()
    {
        match kit::load(&kit_dir).and_then(|kit| kit.check_workload()) {
            Ok(()) => return Ok(kit_dir),
            Err(err) => debug!("Rewriting cached sbx kit at {}: {err:#}", kit_dir.display()),
        }
    }

    if kit_dir.is_dir() {
        fs::remove_dir_all(&kit_dir)
            .with_context(|| format!("Failed to clear stale kit at {}", kit_dir.display()))?;
    } else if kit_dir.exists() {
        fs::remove_file(&kit_dir).with_context(|| {
            format!(
                "Failed to remove file in the way of kit dir {}",
                kit_dir.display()
            )
        })?;
    }
    fs::create_dir_all(&root).with_context(|| format!("Failed to create {}", root.display()))?;

    for entry in EmbeddedKit::iter() {
        let file = EmbeddedKit::get(&entry)
            .ok_or_else(|| anyhow!("Embedded kit file missing during extraction: {entry}"))?;
        let dest = root.join(entry.as_ref());
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("Failed to create {}", parent.display()))?;
        }

        fs::write(&dest, &file.data)
            .with_context(|| format!("Failed to write {}", dest.display()))?;
    }

    fs::write(&hash_file, &new_hash)
        .with_context(|| format!("Failed to write {}", hash_file.display()))?;
    kit::load(&kit_dir)
        .and_then(|kit| kit.check_workload())
        .with_context(|| {
            format!(
                "extracted base kit at {} is not a valid workload kit",
                kit_dir.display()
            )
        })?;
    debug!("Extracted embedded sbx kit to {}", kit_dir.display());

    Ok(kit_dir)
}

fn compute_kit_hash() -> Result<String> {
    let mut hasher = Sha256::new();
    let mut entries: Vec<_> = EmbeddedKit::iter().collect();
    entries.sort();

    for entry in &entries {
        let file = EmbeddedKit::get(entry)
            .ok_or_else(|| anyhow!("Embedded kit file missing during hash: {entry}"))?;
        hasher.update(entry.as_bytes());
        hasher.update(b"\0");
        hasher.update(&file.data);
    }

    Ok(format!("{:x}", hasher.finalize()))
}

/// The generated launch mixin (handle `coyote-mcp`) is baked into a sandbox at
/// create time and never re-applied on re-attach, so its hash is persisted per
/// sandbox to detect when the MCP or mesh config drifts from the rules the
/// sandbox runs with. An absent mixin hashes as the empty string, keeping the
/// comparison total.
fn generated_mixin_hash(mixin: Option<&str>) -> String {
    let mut hasher = Sha256::new();
    hasher.update(mixin.unwrap_or("").as_bytes());
    format!("{:x}", hasher.finalize())
}

fn persist_mixin_hash(name: &str, mixin: Option<&str>) {
    let path = paths::sandbox_mixin_hash_file(name);
    let write = |path: &Path| -> io::Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        fs::write(path, generated_mixin_hash(mixin))
    };

    if let Err(e) = write(&path) {
        eprintln!(
            "Warning: failed to record the sandbox mixin hash at {} ({e}); \
             stale-rule detection is disabled for sandbox '{name}'.",
            path.display()
        );
    }
}

fn warn_if_mixin_drifted(name: &str, mixin: Option<&str>) {
    let path = paths::sandbox_mixin_hash_file(name);
    let Ok(stored) = fs::read_to_string(&path) else {
        return;
    };

    if stored.trim() != generated_mixin_hash(mixin) {
        eprintln!(
            "Warning: the MCP or mesh config changed since sandbox '{name}' was created; \
             its baked-in network, credential and mesh rules are stale. Remove and \
             re-create the sandbox to apply the new rules: sbx rm {name}"
        );
    }
}

fn inject_llm_secret(
    config_content: &str,
    vault: &Vault,
    registered: &HashSet<String>,
) -> Result<()> {
    let value: serde_yaml::Value = serde_yaml::from_str(config_content)
        .context("Failed to parse config for LLM secret injection")?;

    let Some(clients) = value.get("clients").and_then(|v| v.as_sequence()) else {
        return Ok(());
    };

    for client in clients {
        let Some(api_key) = client.get("api_key").and_then(|v| v.as_str()) else {
            continue;
        };

        let Some(caps) = SECRET_RE.captures(api_key)? else {
            continue;
        };
        let secret_name = caps[1].to_string();

        let client_type = client.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let client_name = client.get("name").and_then(|v| v.as_str());
        let service = provider_to_sbx_service(client_type, client_name);

        if registered.contains(&service) {
            eprintln!(
                "Secret for '{service}' already registered with sbx. \
                 To update it, run: sbx secret set --force {service}"
            );
            continue;
        }

        let secret_value = vault
            .get_secret(&secret_name, false)
            .with_context(|| format!("Failed to decrypt LLM api_key secret '{secret_name}'"))?;

        sbx_secret_set(&service, &SbxSecretValue::Stdin(&secret_value))?;
    }

    Ok(())
}

/// Everything the MCP and mesh config ask of the sandbox, worked out before
/// any secret is registered: the credentials to provision, the rendered
/// generated launch mixin (handle `coyote-mcp`) and, for each proxy-managed
/// credential it declares, the vault secret name its sandbox service id was
/// derived from, so a service id collision can be explained in the user's
/// terms.
struct GeneratedMixinPlan {
    credentials: Vec<mcp_credentials::CredentialSpec>,
    yaml: String,
    secret_names: BTreeMap<String, String>,
}

/// Reads the MCP config and renders the generated launch mixin (handle
/// `coyote-mcp`): network egress for every remote MCP server, credential
/// declarations and, with `mesh`, the forward to the host rnsd. `None` when
/// there is no forward and the config references no remote servers and no
/// secrets. Reads which remote servers have a stored OAuth token file but
/// touches neither the vault nor sbx: the composition is preflighted on the
/// plan first and `provision_mcp_secrets` registers the credentials after.
fn plan_generated_mixin(mesh: Option<MeshForward>) -> Result<Option<GeneratedMixinPlan>> {
    let (credentials, allow_entries) = mcp_mixin_parts()?;
    if credentials.is_empty() && allow_entries.is_empty() && mesh.is_none() {
        return Ok(None);
    }

    let yaml = mcp_credentials::render_mixin_yaml(
        &credentials,
        &allow_entries,
        &mesh
            .map(|forward| forward.mixin_extras())
            .unwrap_or_default(),
    )?;
    let secret_names = credentials
        .iter()
        .filter(|c| c.proxy_managed)
        .filter_map(|c| match &c.source {
            CredentialSource::VaultSecret(secret_name) => {
                Some((c.service_id.clone(), secret_name.clone()))
            }
            CredentialSource::McpOAuth { .. } => None,
        })
        .collect();
    Ok(Some(GeneratedMixinPlan {
        credentials,
        yaml,
        secret_names,
    }))
}

/// The credentials and server allow entries the MCP config contributes to the
/// generated mixin; both empty when there is no config or no `mcpServers`.
fn mcp_mixin_parts() -> Result<(Vec<mcp_credentials::CredentialSpec>, Vec<String>)> {
    let mcp_path = paths::mcp_config_file();
    if !mcp_path.exists() {
        return Ok(Default::default());
    }

    let content = fs::read_to_string(&mcp_path)
        .with_context(|| format!("Failed to read {}", mcp_path.display()))?;
    let mcp: Value = serde_json::from_str(&content)
        .with_context(|| format!("Failed to parse {}", mcp_path.display()))?;

    let Some(servers) = mcp.get("mcpServers").and_then(|v| v.as_object()) else {
        return Ok(Default::default());
    };

    let credentials = mcp_credentials::collect_credentials(servers, &mcp_oauth_servers(servers))?;
    let allow_entries = mcp_credentials::collect_server_allow_entries(servers);
    Ok((credentials, allow_entries))
}

/// Remote MCP servers with a stored host OAuth token. An entry that does not
/// parse is skipped: the in-box client rejects it too, and an unrelated
/// config problem must not fail the launch.
fn mcp_oauth_servers(servers: &serde_json::Map<String, Value>) -> BTreeSet<String> {
    servers
        .iter()
        .filter(
            |(name, raw)| match serde_json::from_value::<McpServer>((*raw).clone()) {
                Ok(server) => server.is_remote() && oauth::has_stored_mcp_token(name),
                Err(e) => {
                    debug!("Not provisioning an OAuth token for MCP server '{name}': {e}");
                    false
                }
            },
        )
        .map(|(name, _)| name.clone())
        .collect()
}

/// The host command sbx runs to fetch an MCP server's OAuth token. The cache
/// dir is pinned so the command reads the token store this launch saw.
fn mcp_oauth_token_command(server: &str) -> Result<String> {
    let exe = env::current_exe().context("Failed to locate the coyote executable")?;
    token_command_line(&paths::cache_dir(), &exe, server)
}

fn token_command_line(cache_dir: &Path, exe: &Path, server: &str) -> Result<String> {
    let cache_dir = cache_dir
        .to_str()
        .ok_or_else(|| anyhow!("Cache dir is not valid UTF-8: {}", cache_dir.display()))?;
    let exe = exe
        .to_str()
        .ok_or_else(|| anyhow!("Executable path is not valid UTF-8: {}", exe.display()))?;
    let cache_env = format!("{}={cache_dir}", get_env_name("cache_dir"));
    Ok(format!(
        "env {} {} {} {}",
        shell_words::quote(&cache_env),
        shell_words::quote(exe),
        oauth::MCP_OAUTH_TOKEN_FLAG,
        shell_words::quote(server)
    ))
}

/// Decides whether an existing proxy-managed registration is kept. Vault
/// secrets are write-once, so theirs is kept. A proxy-managed OAuth token
/// command is re-registered on every launch, which also heals a
/// registration that points at a moved executable.
fn keeps_existing_registration(
    source: &CredentialSource,
    service_id: &str,
    registered: &SbxSecrets,
) -> bool {
    matches!(source, CredentialSource::VaultSecret(_)) && registered.services.contains(service_id)
}

/// Registers one sbx secret per planned MCP credential. Proxy-managed
/// credentials go through `sbx secret set` and are declared in the mixin.
/// The rest (slot-conflicted or non-header secrets) go through
/// `sbx secret set-custom`; they are only accumulated into `custom_plans`
/// here. `provision_custom_secrets` registers each env var once with the
/// union of targets from every source (MCP and RAG) that needs it.
fn provision_mcp_secrets(
    vault: &Vault,
    registered: &SbxSecrets,
    credentials: &[mcp_credentials::CredentialSpec],
    custom_plans: &mut BTreeMap<String, CustomSecretPlan>,
) -> Result<()> {
    for credential in credentials {
        if !credential.proxy_managed {
            let value = match &credential.source {
                CredentialSource::VaultSecret(secret_name) => CustomSecretValue::Vault {
                    secret_name: secret_name.clone(),
                    strict: true,
                },
                CredentialSource::McpOAuth { server } => {
                    CustomSecretValue::Command(mcp_oauth_token_command(server)?)
                }
            };
            add_custom_secret_plan(
                custom_plans,
                &credential.env_var,
                value,
                credential.custom_hosts.iter().cloned(),
                format!(
                    "MCP server(s) {}",
                    mcp_credentials::quoted_list(&credential.servers)
                ),
            )?;
            continue;
        }

        if keeps_existing_registration(&credential.source, &credential.service_id, registered) {
            eprintln!(
                "Secret for '{}' already registered with sbx. \
                 To update it, run: sbx secret set --force {}",
                credential.service_id, credential.service_id
            );
            continue;
        }

        match &credential.source {
            CredentialSource::VaultSecret(secret_name) => {
                let secret_value = vault
                    .get_secret(secret_name, false)
                    .with_context(|| mcp_secret_missing_hint(secret_name, &credential.servers))?;
                sbx_secret_set(
                    &credential.service_id,
                    &SbxSecretValue::Stdin(&secret_value),
                )?;
            }
            CredentialSource::McpOAuth { server } => {
                let command = mcp_oauth_token_command(server)?;
                sbx_secret_set(&credential.service_id, &SbxSecretValue::Command(&command))?;
            }
        }
    }

    Ok(())
}

/// Discovers the mixin kits, writes the generated launch mixin (handle
/// `coyote-mcp`) when the plan calls for one and checks the whole set against
/// the base kit. The kits returned are the ones `create_sandbox` applies.
fn check_composition(
    kit_path: &Path,
    mixin_plan: Option<&GeneratedMixinPlan>,
) -> Result<(Vec<DiscoveredKit>, Option<kit::KitDir>)> {
    let discovered = mixins::discover()?;
    let generated = mixin_plan
        .map(|plan| mixins::write_generated_kit(MCP_MIXIN_NAME, &plan.yaml))
        .transpose()?;
    let no_secret_names = BTreeMap::new();
    let secret_names = mixin_plan.map_or(&no_secret_names, |plan| &plan.secret_names);
    check_kits(kit_path, &discovered, generated.as_ref(), secret_names)?;
    Ok((discovered, generated))
}

fn check_kits(
    kit_path: &Path,
    kits: &[DiscoveredKit],
    generated: Option<&kit::KitDir>,
    secret_names: &BTreeMap<String, String>,
) -> Result<()> {
    let base = kit::load(kit_path)?;
    preflight::check(&base, kits, generated, secret_names)
}

fn mcp_secret_missing_hint(secret_name: &str, servers: &[String]) -> String {
    format!(
        "Secret '{secret_name}' referenced by MCP server(s) {} not found \
         in vault. Add it with: coyote --add-secret {}",
        mcp_credentials::quoted_list(servers),
        secret_name
    )
}

/// One custom secret to provision, accumulated across every source (RAG
/// driver configs, demoted MCP credentials) before anything is registered,
/// so an env var shared by several sources gets exactly one registration
/// with the union of their target hosts.
#[derive(Debug, PartialEq, Eq)]
struct CustomSecretPlan {
    value: CustomSecretValue,
    hosts: BTreeSet<String>,
    /// Human labels ("RAG 'docs'", "MCP server(s) 'kong'") for notices.
    sources: BTreeSet<String>,
}

impl CustomSecretPlan {
    fn sources_text(&self) -> String {
        self.sources.iter().cloned().collect::<Vec<_>>().join(", ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CustomSecretValue {
    Vault {
        secret_name: String,
        /// When false a missing vault secret only warns (RAG behavior); any
        /// strict source (MCP) upgrades the whole plan to a hard error.
        strict: bool,
    },
    /// A host command sbx runs for the value: an MCP server's OAuth token.
    Command(String),
}

impl CustomSecretValue {
    /// Subject of the notices printed while provisioning the secret.
    fn label(&self) -> String {
        match self {
            Self::Vault { secret_name, .. } => format!("Secret '{secret_name}'"),
            Self::Command(_) => "The OAuth token".to_string(),
        }
    }

    fn same_source(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Vault { secret_name: a, .. }, Self::Vault { secret_name: b, .. }) => a == b,
            (Self::Command(a), Self::Command(b)) => a == b,
            _ => false,
        }
    }
}

fn add_custom_secret_plan(
    plans: &mut BTreeMap<String, CustomSecretPlan>,
    env_var: &str,
    value: CustomSecretValue,
    hosts: impl IntoIterator<Item = String>,
    source: String,
) -> Result<()> {
    let plan = match plans.entry(env_var.to_string()) {
        Entry::Vacant(entry) => entry.insert(CustomSecretPlan {
            value,
            hosts: BTreeSet::new(),
            sources: BTreeSet::new(),
        }),
        Entry::Occupied(entry) => {
            let plan = entry.into_mut();
            if !plan.value.same_source(&value) {
                bail!(
                    "Sandbox env var {env_var} would carry two different values: {} \
                     (used by {}) and {} (used by {source})",
                    plan.value.label(),
                    plan.sources_text(),
                    value.label()
                );
            }
            if let (
                CustomSecretValue::Vault { strict, .. },
                CustomSecretValue::Vault {
                    strict: incoming, ..
                },
            ) = (&mut plan.value, &value)
            {
                *strict |= *incoming;
            }
            plan
        }
    };
    plan.hosts.extend(hosts);
    plan.sources.insert(source);
    Ok(())
}

/// Target hosts for a custom secret. A vault secret falls back to the `'**'`
/// wildcard (match any host) when none could be derived, so it is still
/// provisioned; an OAuth token never does and is skipped (`None`) instead.
fn custom_secret_targets(plan: &CustomSecretPlan) -> Option<Vec<String>> {
    if !plan.hosts.is_empty() {
        return Some(plan.hosts.iter().cloned().collect());
    }

    match &plan.value {
        CustomSecretValue::Vault { secret_name, .. } => {
            eprintln!(
                "Warning: no target host could be derived for secret '{secret_name}'; \
                 registering its sandbox custom secret with the wildcard target '**', \
                 so the proxy replaces its placeholder in headers sent to ANY host."
            );
            Some(vec!["**".to_string()])
        }
        CustomSecretValue::Command(_) => {
            eprintln!(
                "Warning: no target host could be derived for the OAuth token used by {}; \
                 it is not provisioned, because the wildcard target '**' would let the \
                 proxy send it to ANY host.",
                plan.sources_text()
            );
            None
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CustomSecretAction {
    /// No custom secret is registered for this env var yet.
    Register {
        targets: Vec<String>,
    },
    Covered,
    /// Targets drifted. sbx cannot update targets in place, so the existing
    /// registration is removed (by placeholder) and re-registered with the
    /// union of old and new targets. A union so that scope widened outside
    /// Coyote is never narrowed. Values are re-seeded from the vault, so
    /// this is an update, not a deletion.
    Replace {
        placeholder: String,
        targets: Vec<String>,
    },
}

fn plan_custom_secret_action(
    existing: Option<&CustomSecret>,
    wanted: &[String],
) -> CustomSecretAction {
    let Some(existing) = existing else {
        return CustomSecretAction::Register {
            targets: wanted.to_vec(),
        };
    };

    let covered =
        existing.targets.contains("**") || wanted.iter().all(|t| existing.targets.contains(t));
    if covered {
        return CustomSecretAction::Covered;
    }

    let targets: Vec<String> = existing
        .targets
        .iter()
        .chain(wanted.iter())
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    CustomSecretAction::Replace {
        placeholder: existing.placeholder.clone(),
        targets,
    }
}

/// Registers every accumulated custom secret with sbx and returns the env
/// vars that were newly (re-)registered. An already-covered registration is
/// kept for vault values and token commands alike, because re-registering
/// would change the placeholder that running sandboxes hold. Re-registration
/// happens only on target drift. A token command registered from a moved
/// executable therefore stays stale until the user runs
/// `sbx secret rm --placeholder <placeholder> -f` and relaunches.
fn provision_custom_secrets(
    vault: &Vault,
    registered: &SbxSecrets,
    plans: BTreeMap<String, CustomSecretPlan>,
) -> Result<Vec<String>> {
    let mut new_envs = Vec::new();
    for (env_var, plan) in plans {
        let Some(targets) = custom_secret_targets(&plan) else {
            continue;
        };
        let sources = plan.sources_text();
        eprintln!(
            "{} (used by {sources}) resolves to a proxy placeholder inside \
             the sandbox (env var {env_var}); the real value is only injected into \
             HTTP(S) request headers sent to: {}.",
            plan.value.label(),
            targets.join(", ")
        );

        let action = plan_custom_secret_action(registered.custom.get(&env_var), &targets);
        if let CustomSecretAction::Covered = action {
            eprintln!("Custom secret '{env_var}' already registered with sbx.");
            let existing = &registered.custom[&env_var];
            if existing.targets.contains("**") && targets != ["**"] {
                eprintln!(
                    "Note: the existing registration targets the wildcard '**', wider \
                     than the derived host(s) {}. To re-scope it, remove it with \
                     `sbx secret rm --placeholder {} -f` and re-launch.",
                    mcp_credentials::quoted_list(&targets),
                    existing.placeholder
                );
            }
            continue;
        }

        // Resolve the value BEFORE any removal so a missing vault secret
        // never destroys an existing registration.
        let secret_value;
        let value = match &plan.value {
            CustomSecretValue::Vault {
                secret_name,
                strict,
            } => {
                secret_value = match vault.get_secret(secret_name, false) {
                    Ok(value) => value,
                    Err(e) if !strict => {
                        eprintln!(
                            "Warning: could not load secret '{secret_name}' (used by {sources}): {e}. \
                             Requests that need it will fail inside the sandbox. \
                             Run `coyote --add-secret {secret_name}` to fix."
                        );
                        continue;
                    }
                    Err(e) => {
                        return Err(e).with_context(|| {
                            format!(
                                "Secret '{secret_name}' (used by {sources}) not found in vault. \
                                 Add it with: coyote --add-secret {secret_name}"
                            )
                        });
                    }
                };
                SbxSecretValue::Stdin(&secret_value)
            }
            CustomSecretValue::Command(command) => SbxSecretValue::Command(command),
        };

        let (targets, replaced) = match action {
            CustomSecretAction::Register { targets } => (targets, false),
            CustomSecretAction::Replace {
                placeholder,
                targets,
            } => {
                eprintln!(
                    "Updating the sbx custom secret for '{env_var}' to cover target \
                     host(s) {}.",
                    mcp_credentials::quoted_list(&targets)
                );

                if !sbx_secret_rm_custom(&placeholder)? {
                    continue;
                }

                (targets, true)
            }
            CustomSecretAction::Covered => unreachable!("handled above"),
        };

        if sbx_secret_set_custom(&env_var, &targets, &value)? {
            new_envs.push(env_var);
        } else if replaced {
            let source = match plan.value {
                CustomSecretValue::Vault { .. } => " from the vault",
                CustomSecretValue::Command(_) => "",
            };
            eprintln!(
                "Warning: the old registration for '{env_var}' was removed but \
                 re-registering it failed; it will be re-registered{source} on the \
                 next launch."
            );
        }
    }

    Ok(new_envs)
}

/// Accumulates every attached RAG's driver_config secrets into `custom_plans`
/// (bound to `COYOTE_SECRET_<NAME>`, the env var `interpolate_secrets`
/// resolves inside the sandbox). Non-strict: a missing vault secret warns at
/// provisioning time instead of failing the launch, meaning only that RAG's
/// queries would fail.
fn collect_rag_custom_secrets(custom_plans: &mut BTreeMap<String, CustomSecretPlan>) -> Result<()> {
    let rags_dir = paths::rags_dir();
    if !rags_dir.exists() {
        return Ok(());
    }
    for entry in fs::read_dir(&rags_dir)?.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("yaml") {
            continue;
        }
        let Some(stem) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .map(str::to_string)
        else {
            continue;
        };
        let Ok(raw) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(data) = serde_yaml::from_str::<RagData>(&raw) else {
            continue;
        };
        if !data.attached {
            continue;
        }
        let secret_names = driver_config_secret_names(&data);
        if secret_names.is_empty() {
            continue;
        }

        let hosts = rag_driver_hosts(&data);
        for secret_name in &secret_names {
            add_custom_secret_plan(
                custom_plans,
                &sandbox_secret_env_var(secret_name),
                CustomSecretValue::Vault {
                    secret_name: secret_name.clone(),
                    strict: false,
                },
                hosts.iter().cloned(),
                format!("RAG '{stem}'"),
            )?;
        }
    }

    Ok(())
}

fn driver_config_secret_names(data: &RagData) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for value in data.driver_config.values() {
        let trimmed = value.trim();
        let Ok(Some(caps)) = SECRET_RE.captures(trimmed) else {
            continue;
        };
        if caps.get(0).map(|m| m.as_str()) != Some(trimmed) {
            continue;
        }
        let Some(name) = caps.get(1).map(|m| m.as_str().trim()) else {
            continue;
        };
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// Derives custom-secret target hosts from a RAG's driver_config: any http(s)
/// URL in a value contributes its host, and the `host`/`url` keys also accept
/// a bare `host[:port]` value (e.g. `qdrant.example.com:6333`). Ports are
/// stripped (sbx custom-secret targets are host-only).
fn rag_driver_hosts(data: &RagData) -> Vec<String> {
    let mut hosts: BTreeSet<String> = BTreeSet::new();
    for (key, value) in &data.driver_config {
        let trimmed = value.trim();
        hosts.extend(mcp_credentials::hosts_in_text(trimmed));
        if (key == "host" || key == "url")
            && let Some(host) = bare_host(trimmed)
        {
            hosts.insert(host);
        }
    }

    hosts.into_iter().collect()
}

fn bare_host(value: &str) -> Option<String> {
    if value.is_empty()
        || value.contains("://")
        || value.contains("{{")
        || value.contains('/')
        || value.contains(char::is_whitespace)
    {
        return None;
    }

    let host = match value.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => host,
        Some(_) => value,
        None => value,
    };

    if host.is_empty() || host.contains(':') || host.starts_with('[') {
        return None;
    }

    Some(host.to_string())
}

fn provider_to_sbx_service(provider_type: &str, client_name: Option<&str>) -> String {
    match provider_type {
        "claude" => "anthropic".to_string(),
        "openai" => "openai".to_string(),
        "gemini" | "vertexai" => "gemini".to_string(),
        "openai-compatible" => client_name.unwrap_or("openai-compatible").to_string(),
        other => client_name.unwrap_or(other).to_string(),
    }
}

#[derive(Debug, Default)]
struct SbxSecrets {
    services: HashSet<String>,
    custom: HashMap<String, CustomSecret>,
}

#[derive(Debug)]
struct CustomSecret {
    targets: BTreeSet<String>,
    placeholder: String,
}

fn sbx_registered_secrets() -> Result<SbxSecrets> {
    let (success, stdout, stderr) = run_command_with_output(SBX_BINARY, &["secret", "ls"], None)
        .context("Failed to run `sbx secret ls`")?;

    if !success {
        eprintln!(
            "Warning: `sbx secret ls` failed ({}); Coyote cannot tell which secrets \
             are already registered and may attempt to re-register existing ones.",
            stderr.trim()
        );
        return Ok(SbxSecrets::default());
    }

    Ok(parse_sbx_secret_ls(&stdout))
}

fn parse_sbx_secret_ls(stdout: &str) -> SbxSecrets {
    let mut secrets = SbxSecrets::default();
    let mut in_custom = false;
    let mut in_header = true;
    let mut custom_body_lines = 0usize;
    let mut custom_rows = 0usize;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed == "CUSTOM SECRETS" {
            in_custom = true;
            in_header = true;
            continue;
        }
        if in_header {
            in_header = false;
            continue;
        }

        if in_custom {
            custom_body_lines += 1;
            let cols = split_columns(line);
            let [scope, targets, env, placeholder, ..] = cols.as_slice() else {
                continue;
            };
            custom_rows += 1;
            if *scope != "(global)" {
                continue;
            }
            secrets.custom.insert(
                (*env).to_string(),
                CustomSecret {
                    targets: targets.split(',').map(|t| t.trim().to_string()).collect(),
                    placeholder: (*placeholder).to_string(),
                },
            );
        } else {
            let mut parts = line.split_whitespace();
            let (Some(scope), Some(_kind), Some(name)) = (parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            if scope == "(global)" {
                secrets.services.insert(name.to_string());
            }
        }
    }

    if custom_body_lines > 0 && custom_rows == 0 {
        eprintln!(
            "Warning: no rows could be parsed from the CUSTOM SECRETS section of \
             `sbx secret ls`; its output format may have changed. Custom-secret \
             idempotency checks are disabled for this launch."
        );
    }

    secrets
}

fn split_columns(line: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut rest = line.trim();
    while !rest.is_empty() {
        match rest.find("  ") {
            Some(idx) => {
                out.push(&rest[..idx]);
                rest = rest[idx..].trim_start();
            }
            None => {
                out.push(rest);
                break;
            }
        }
    }

    out
}

enum SbxSecretValue<'a> {
    /// Written to sbx's stdin, so it never appears on argv.
    Stdin(&'a str),
    /// A host shell command sbx re-runs whenever its cached output is older
    /// than the refresh interval.
    Command(&'a str),
}

/// A `Command` registration replaces any existing one (`--force`); a stdin
/// value is written once and an existing registration is kept by the caller.
fn secret_set_args(service: &str, value: &SbxSecretValue) -> Vec<String> {
    let mut args = vec!["secret".to_string(), "set".to_string(), service.to_string()];
    if let SbxSecretValue::Command(command) = value {
        args.extend([
            "--force".to_string(),
            "--refresh".to_string(),
            oauth::sbx_mcp_oauth_refresh_arg(),
            "--command".to_string(),
            command.to_string(),
        ]);
    }

    args
}

fn secret_set_custom_args(
    env_var: &str,
    targets: &[String],
    value: &SbxSecretValue,
) -> Vec<String> {
    let mut args = vec![
        "secret".to_string(),
        "set-custom".to_string(),
        "--env".to_string(),
        env_var.to_string(),
    ];
    for target in targets {
        args.push("--host".to_string());
        args.push(target.clone());
    }
    if let SbxSecretValue::Command(command) = value {
        args.extend([
            "--command".to_string(),
            command.to_string(),
            "--refresh".to_string(),
            oauth::sbx_mcp_oauth_refresh_arg(),
        ]);
    }

    args
}

fn secret_set_hint(service: &str, value: &SbxSecretValue) -> String {
    match value {
        SbxSecretValue::Stdin(_) => {
            format!("sbx secret set {service} (the value is read from the prompt)")
        }
        SbxSecretValue::Command(_) => {
            format!("sbx {}", shell_words::join(secret_set_args(service, value)))
        }
    }
}

fn secret_set_custom_hint(env_var: &str, targets: &[String], value: &SbxSecretValue) -> String {
    match value {
        SbxSecretValue::Stdin(_) => {
            let host_flags: String = targets.iter().map(|t| format!(" --host '{t}'")).collect();
            format!(
                "sbx secret set-custom --env {env_var}{host_flags} \
                 (the value is read from the prompt)"
            )
        }
        SbxSecretValue::Command(_) => format!(
            "sbx {}",
            shell_words::join(secret_set_custom_args(env_var, targets, value))
        ),
    }
}

/// Runs an `sbx secret` registration. A `Stdin` value is piped in; a
/// `Command` registration needs no input.
fn run_sbx_secret_set(args: &[String], value: &SbxSecretValue) -> Result<ExitStatus> {
    let subcommand = format!("sbx {} {}", args[0], args[1]);
    let SbxSecretValue::Stdin(secret_value) = value else {
        return setup_command(args)
            .stdin(Stdio::null())
            .status()
            .with_context(|| format!("Failed to spawn `{subcommand}`"));
    };

    let mut child = setup_command(args)
        .stdin(Stdio::piped())
        .spawn()
        .with_context(|| format!("Failed to spawn `{subcommand}`"))?;

    if let Some(mut stdin_handle) = child.stdin.take()
        && let Err(e) = stdin_handle.write_all(secret_value.as_bytes())
        && e.kind() != io::ErrorKind::BrokenPipe
    {
        return Err(anyhow!(e).context(format!("Failed to write secret to `{subcommand}` stdin")));
    }

    child
        .wait()
        .with_context(|| format!("Failed to wait for `{subcommand}`"))
}

fn sbx_secret_set(service: &str, value: &SbxSecretValue) -> Result<()> {
    let status = run_sbx_secret_set(&secret_set_args(service, value), value)?;

    if !status.success() {
        eprintln!(
            "Warning: failed to register sbx secret '{service}' \
             (`sbx secret set {service}` exited with {status}). \
             Set it manually with: {}",
            secret_set_hint(service, value)
        );
    }

    Ok(())
}

fn sbx_secret_set_custom(
    env_var: &str,
    targets: &[String],
    value: &SbxSecretValue,
) -> Result<bool> {
    debug!(
        "sbx secret set-custom --env {env_var} (targets: {})",
        targets.join(", ")
    );

    let status = run_sbx_secret_set(&secret_set_custom_args(env_var, targets, value), value)?;

    if !status.success() {
        eprintln!(
            "Warning: failed to register sbx custom secret '{env_var}' \
             (`sbx secret set-custom` exited with {status}). Set it manually with: {}",
            secret_set_custom_hint(env_var, targets, value)
        );
    }

    Ok(status.success())
}

fn sbx_secret_rm_custom(placeholder: &str) -> Result<bool> {
    debug!("sbx secret rm --placeholder {placeholder} -f");
    let status = setup_command(["secret", "rm", "--placeholder", placeholder, "-f"])
        .status()
        .context("Failed to spawn `sbx secret rm`")?;

    if !status.success() {
        eprintln!(
            "Warning: failed to remove the outdated sbx custom secret \
             (`sbx secret rm --placeholder {placeholder} -f` exited with {status}); \
             its targets were left unchanged."
        );
    }

    Ok(status.success())
}

fn sandbox_exists(name: &str) -> Result<bool> {
    sandbox_exists_with(SBX_BINARY, name)
}

fn sandbox_exists_with(program: &str, name: &str) -> Result<bool> {
    let (success, stdout, stderr) =
        run_command_with_output(program, &["ls"], None).context("Failed to run `sbx ls`")?;
    if !success {
        bail!("`sbx ls` failed: {stderr}");
    }

    Ok(stdout
        .lines()
        .skip(1)
        .any(|line| line.split_whitespace().next() == Some(name)))
}

fn create_sandbox(
    name: &str,
    kit_path: &Path,
    kits: &[DiscoveredKit],
    credentials_kit: Option<&Path>,
    workspace: &Path,
) -> Result<()> {
    create_sandbox_with(
        SBX_BINARY,
        setup_stdin_mode(io::stdin().is_terminal()),
        name,
        kit_path,
        kits,
        credentials_kit,
        workspace,
    )
}

fn create_sandbox_with(
    program: &str,
    stdin: StdinMode,
    name: &str,
    kit_path: &Path,
    kits: &[DiscoveredKit],
    credentials_kit: Option<&Path>,
    workspace: &Path,
) -> Result<()> {
    info!("Creating sandbox '{name}'");
    let args = build_create_args(name, kit_path, kits, credentials_kit, workspace)?;
    debug!("sbx {}", args.join(" "));
    let status = setup_command_for(program, stdin, &args)
        .status()
        .context("Failed to spawn `sbx create`")?;

    if !status.success() {
        bail!("`sbx create` exited with {status}");
    }

    Ok(())
}

fn build_create_args(
    name: &str,
    kit_path: &Path,
    kits: &[DiscoveredKit],
    credentials_kit: Option<&Path>,
    workspace: &Path,
) -> Result<Vec<String>> {
    let kit_str = kit_path
        .to_str()
        .ok_or_else(|| anyhow!("Kit path is not valid UTF-8: {}", kit_path.display()))?;

    let mut args = vec![
        "create".to_string(),
        "--name".to_string(),
        name.to_string(),
        kit_str.to_string(),
    ];

    for kit in kits {
        let dir = kit
            .dir
            .to_str()
            .ok_or_else(|| anyhow!("Kit path is not valid UTF-8: {}", kit.dir.display()))?
            .to_string();
        args.push("--kit".to_string());
        args.push(dir);
    }

    if let Some(kit) = credentials_kit {
        let cred_str = kit
            .to_str()
            .ok_or_else(|| anyhow!("Credentials kit path is not valid UTF-8: {}", kit.display()))?
            .to_string();
        args.push("--kit".to_string());
        args.push(cred_str);
    }

    let workspace_str = workspace
        .to_str()
        .ok_or_else(|| anyhow!("Workspace path is not valid UTF-8: {}", workspace.display()))?;
    args.push(workspace_str.to_string());

    Ok(args)
}

/// What `copy_host_files` did with a replacement for the sandbox's config.yaml.
#[derive(Debug)]
enum OverrideOutcome {
    NotRequested,
    /// A replacement was asked for but no config.yaml entry was sent.
    Missing,
    Applied,
    /// The replacement could not be staged, so the host's config.yaml went over unchanged.
    Failed(anyhow::Error),
}

#[derive(Debug)]
struct CopyOutcome {
    config_override: OverrideOutcome,
}

/// What the sandbox's copy of config.yaml should be under a mesh plan.
#[derive(Debug, PartialEq, Eq)]
enum ConfigOverride {
    /// The host's config.yaml fits the sandbox as it is.
    Keep,
    Replace(String),
    /// The sandbox needs a different config.yaml but gets the host's; the warning names
    /// the fix.
    Unavailable(String),
}

impl ConfigOverride {
    fn content(&self) -> Option<&str> {
        match self {
            Self::Replace(content) => Some(content),
            Self::Keep | Self::Unavailable(_) => None,
        }
    }
}

/// `--fresh` launches without the mesh, so `plan` only runs for a normal launch.
fn launch_mesh_plan(fresh: bool, plan: impl FnOnce() -> MeshSandboxPlan) -> MeshSandboxPlan {
    if fresh { MeshSandboxPlan::Off } else { plan() }
}

/// Chooses the sandbox's config.yaml for `plan`. The copy sends
/// `config_dir/config.yaml`, so only that file is rewritten, read through `read`; when
/// `config_file` is somewhere else the override would not match the config in use.
fn select_config_override(
    plan: &MeshSandboxPlan,
    sandbox: &str,
    config_dir: &Path,
    config_file: &Path,
    read: impl FnOnce(&Path) -> Result<String>,
) -> ConfigOverride {
    if *plan == MeshSandboxPlan::Off {
        return ConfigOverride::Keep;
    }
    let copied = config_dir.join(CONFIG_FILE_NAME);
    if config_file != copied {
        return ConfigOverride::Unavailable(mesh::config_file_elsewhere_warning(
            sandbox, config_dir, plan,
        ));
    }
    match read(&copied).and_then(|host| plan.box_config(&host)) {
        Ok(Some(content)) => ConfigOverride::Replace(content),
        Ok(None) => ConfigOverride::Keep,
        Err(err) => ConfigOverride::Unavailable(mesh::override_failed_warning(sandbox, plan, &err)),
    }
}

/// The warning to print after the copy: the override could not be staged, or one was
/// requested but the host had no config.yaml to replace.
fn post_copy_warning(
    sandbox: &str,
    config_dir: &Path,
    plan: &MeshSandboxPlan,
    outcome: &OverrideOutcome,
) -> Option<String> {
    match outcome {
        OverrideOutcome::Failed(err) => Some(mesh::override_failed_warning(sandbox, plan, err)),
        OverrideOutcome::Missing => Some(mesh::no_config_yaml_warning(sandbox, config_dir, plan)),
        OverrideOutcome::NotRequested | OverrideOutcome::Applied => None,
    }
}

/// A temp dir removed on drop, so a staged file never outlives its copy, even when the
/// copy fails.
struct StagedDir(PathBuf);

impl Drop for StagedDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// The file `sbx cp` sends for one config-dir entry; a staged replacement lives as long
/// as this does.
struct CopySource {
    path: PathBuf,
    _staged: Option<StagedDir>,
}

/// What to send for the config-dir entry `path`: for config.yaml with `config_override`
/// set, a file holding the override staged under `temp_root`; otherwise `path` itself,
/// which is also the fallback when staging fails.
fn copy_source(
    path: &Path,
    config_override: Option<&str>,
    temp_root: &Path,
) -> (CopySource, OverrideOutcome) {
    let original = || CopySource {
        path: path.to_path_buf(),
        _staged: None,
    };
    let Some(content) = config_override
        .filter(|_| path.file_name().is_some_and(|n| n == CONFIG_FILE_NAME) && path.is_file())
    else {
        return (original(), OverrideOutcome::NotRequested);
    };
    match stage_config(content, temp_root) {
        Ok(staged) => (
            CopySource {
                path: staged.0.join(CONFIG_FILE_NAME),
                _staged: Some(staged),
            },
            OverrideOutcome::Applied,
        ),
        Err(err) => (original(), OverrideOutcome::Failed(err)),
    }
}

/// Writes `content` as an owner-only config.yaml in a fresh dir under `temp_root`. The
/// file keeps that name because `sbx cp` copies it into a directory.
fn stage_config(content: &str, temp_root: &Path) -> Result<StagedDir> {
    stage_config_in(create_staging_dir(temp_root)?, content)
}

/// Names every staging dir `create_staging_dir` makes, so a leftover one can be found.
pub(crate) const STAGING_DIR_PREFIX: &str = "coyote-sandbox-config-";

/// A fresh owner-only dir under `temp_root`.
fn create_staging_dir(temp_root: &Path) -> Result<StagedDir> {
    let dir = temp_root.join(format!(
        "{STAGING_DIR_PREFIX}{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4().simple()
    ));
    // Not recursive: an existing dir at this path is refused rather than reused.
    let mut builder = fs::DirBuilder::new();
    builder.recursive(false);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder
        .create(&dir)
        .with_context(|| format!("Failed to create {}", dir.display()))?;
    Ok(StagedDir(dir))
}

fn stage_config_in(staged: StagedDir, content: &str) -> Result<StagedDir> {
    let file = staged.0.join(CONFIG_FILE_NAME);
    write_private_atomic(&file, content)
        .with_context(|| format!("Failed to write {}", file.display()))?;
    Ok(staged)
}

/// Matches the private `SESSIONS_DIR_NAME` in the config module.
const AGENT_SESSIONS_DIR_NAME: &str = "sessions";

/// Matches `mesh::fsio::mesh_config_dir`.
const MESH_DIR_NAME: &str = "mesh";

/// Copies the config-dir dir `dir` into a fresh dir under `temp_root`, under the same
/// name so `sbx cp` lands it in the same place. With `skip_sessions` each agent's
/// session history is left out. Files at the resolved `excluded` paths are left out too.
fn stage_dir(
    dir: &Path,
    skip_sessions: bool,
    excluded: &[PathBuf],
    temp_root: &Path,
) -> Result<StagedDir> {
    let Some(name) = dir.file_name() else {
        bail!("No file name in {}", dir.display());
    };
    let staged = create_staging_dir(temp_root)?;
    copy_plain_tree(dir, &staged.0.join(name), skip_sessions, excluded, 0)
        .with_context(|| format!("Failed to stage {}", dir.display()))?;
    Ok(staged)
}

/// Copies `src` to the new dir `dest`, skipping anything that is not a plain file or
/// dir, so no symlink is followed. With `skip_sessions`, `<agent>/sessions` dirs (found
/// at `depth` 1) are skipped too, as is a file at one of the resolved `excluded` paths.
fn copy_plain_tree(
    src: &Path,
    dest: &Path,
    skip_sessions: bool,
    excluded: &[PathBuf],
    depth: usize,
) -> Result<()> {
    fs::create_dir(dest).with_context(|| format!("Failed to create {}", dest.display()))?;
    for entry in fs::read_dir(src).with_context(|| format!("Failed to read {}", src.display()))? {
        let entry = entry?;
        let from = entry.path();
        let to = dest.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if skip_sessions && depth == 1 && entry.file_name() == AGENT_SESSIONS_DIR_NAME {
                continue;
            }
            copy_plain_tree(&from, &to, skip_sessions, excluded, depth + 1)?;
        } else if file_type.is_file() && !is_excluded(&from, excluded) {
            fs::copy(&from, &to).with_context(|| format!("Failed to copy {}", from.display()))?;
        } else {
            debug!("Not copying {} into a worker run sandbox", from.display());
        }
    }
    Ok(())
}

/// `path` with symlinks and `..` resolved, so two spellings of one file compare equal; a
/// path that cannot be canonicalized, such as a missing file, is made absolute instead.
fn resolved_path(path: &Path) -> PathBuf {
    fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn is_excluded(path: &Path, excluded: &[PathBuf]) -> bool {
    !excluded.is_empty() && excluded.contains(&resolved_path(path))
}

/// Which host files a new sandbox gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyPolicy {
    /// The whole config dir except the vault data file, plus the OAuth token files.
    Full,
    /// Only config.yaml and the `WORKER_RUN_DIRS`, so the box gets no mesh state, vault
    /// data or OAuth tokens.
    WorkerRun,
    /// The whole config dir except sessions, mesh state and the vault data file, for a
    /// worker run on the host, which gets its vault data and OAuth tokens separately.
    LocalWorkerRun,
}

const AGENTS_DIR_NAME: &str = "agents";

const WORKER_RUN_DIRS: [&str; 4] = [AGENTS_DIR_NAME, "roles", "functions", "skills"];

const LOCAL_WORKER_RUN_SKIPPED: [&str; 3] =
    [AGENT_SESSIONS_DIR_NAME, MESH_DIR_NAME, VAULT_DATA_FILE_NAME];

impl CopyPolicy {
    fn sends(&self, name: &OsStr) -> bool {
        match self {
            Self::Full => name != VAULT_DATA_FILE_NAME,
            Self::WorkerRun => {
                name == CONFIG_FILE_NAME || WORKER_RUN_DIRS.iter().any(|&dir| name == dir)
            }
            Self::LocalWorkerRun => !LOCAL_WORKER_RUN_SKIPPED.iter().any(|&skip| name == skip),
        }
    }

    fn copies_oauth_tokens(self) -> bool {
        self == Self::Full
    }

    fn is_worker_run(self) -> bool {
        matches!(self, Self::WorkerRun | Self::LocalWorkerRun)
    }
}

/// `copy_config_entries_excluding` with nothing excluded.
fn copy_config_entries(
    config_dir: &Path,
    config_override: Option<&str>,
    policy: CopyPolicy,
    temp_root: &Path,
    copy: impl FnMut(&Path) -> Result<()>,
) -> Result<OverrideOutcome> {
    copy_config_entries_excluding(config_dir, config_override, policy, &[], temp_root, copy)
}

/// Passes each entry of `config_dir` that `policy` sends to `copy`, with a staged
/// `config_override` standing in for config.yaml. Under either worker run policy
/// everything is staged before anything is sent, and a missing override, a missing
/// config.yaml or a staging failure is an error rather than a reason to send the host
/// file. A worker run also leaves out the files at the `excluded` paths, at any depth;
/// other policies send whole entries and ignore `excluded`.
fn copy_config_entries_excluding(
    config_dir: &Path,
    config_override: Option<&str>,
    policy: CopyPolicy,
    excluded: &[PathBuf],
    temp_root: &Path,
    mut copy: impl FnMut(&Path) -> Result<()>,
) -> Result<OverrideOutcome> {
    if policy.is_worker_run() {
        let Some(content) = config_override else {
            bail!(
                "A worker run needs its rewritten config.yaml, but none was given; nothing was copied"
            );
        };
        let host_config = config_dir.join(CONFIG_FILE_NAME);
        if !host_config.is_file() {
            bail!(
                "A worker run needs {} to replace, but there is none; nothing was copied",
                host_config.display()
            );
        }
        let excluded: Vec<PathBuf> = excluded.iter().map(|path| resolved_path(path)).collect();
        let mut sources = Vec::new();
        for entry in fs::read_dir(config_dir)
            .with_context(|| format!("Failed to read {}", config_dir.display()))?
        {
            let path = entry?.path();
            if path.file_name().is_some_and(|n| policy.sends(n)) && !is_excluded(&path, &excluded) {
                sources.extend(worker_run_source(
                    &path, content, policy, &excluded, temp_root,
                )?);
            }
        }
        for source in &sources {
            copy(&source.path)?;
        }
        return Ok(OverrideOutcome::Applied);
    }

    let mut override_outcome = missing_unless_sent(config_override);
    for entry in fs::read_dir(config_dir)
        .with_context(|| format!("Failed to read {}", config_dir.display()))?
    {
        let entry = entry?;
        let path = entry.path();
        if !path.file_name().is_some_and(|n| policy.sends(n)) {
            continue;
        }
        let (source, outcome) = copy_source(&path, config_override, temp_root);
        if !matches!(outcome, OverrideOutcome::NotRequested) {
            override_outcome = outcome;
        }
        copy(&source.path)?;
    }
    Ok(override_outcome)
}

/// What a worker run gets for the config-dir entry `path`: `content` staged as
/// config.yaml, a staged copy of a dir (the agents dir without session history), a
/// staged copy of a plain file under `LocalWorkerRun`, or nothing for a symlink or any
/// other entry. A staged dir leaves out the files at the resolved `excluded` paths.
fn worker_run_source(
    path: &Path,
    content: &str,
    policy: CopyPolicy,
    excluded: &[PathBuf],
    temp_root: &Path,
) -> Result<Option<CopySource>> {
    let Some(name) = path.file_name() else {
        bail!("No file name in {}", path.display());
    };
    let file_type = fs::symlink_metadata(path)
        .with_context(|| format!("Failed to inspect {}", path.display()))?
        .file_type();
    let staged = if name == CONFIG_FILE_NAME {
        stage_config(content, temp_root)
            .context("Failed to stage the worker run config.yaml; nothing was copied")?
    } else if file_type.is_dir() {
        stage_dir(path, name == AGENTS_DIR_NAME, excluded, temp_root)?
    } else if file_type.is_file() && policy == CopyPolicy::LocalWorkerRun {
        stage_file(path, temp_root)?
    } else {
        debug!("Not copying {} into a worker run sandbox", path.display());
        return Ok(None);
    };
    Ok(Some(CopySource {
        path: staged.0.join(name),
        _staged: Some(staged),
    }))
}

/// Copies the plain file `path` into a fresh dir under `temp_root`, under the same name.
fn stage_file(path: &Path, temp_root: &Path) -> Result<StagedDir> {
    let Some(name) = path.file_name() else {
        bail!("No file name in {}", path.display());
    };
    let staged = create_staging_dir(temp_root)?;
    fs::copy(path, staged.0.join(name))
        .with_context(|| format!("Failed to stage {}", path.display()))?;
    Ok(staged)
}

/// The outcome before any config.yaml has been sent with `config_override`.
fn missing_unless_sent(config_override: Option<&str>) -> OverrideOutcome {
    match config_override {
        Some(_) => OverrideOutcome::Missing,
        None => OverrideOutcome::NotRequested,
    }
}

fn copy_host_files(
    name: &str,
    config_override: Option<&str>,
    policy: CopyPolicy,
) -> Result<CopyOutcome> {
    copy_host_files_with(
        SBX_BINARY,
        setup_stdin_mode(io::stdin().is_terminal()),
        name,
        config_override,
        policy,
    )
}

fn copy_host_files_with(
    program: &str,
    stdin: StdinMode,
    name: &str,
    config_override: Option<&str>,
    policy: CopyPolicy,
) -> Result<CopyOutcome> {
    let config_dir = paths::config_dir();
    let mut config_override_outcome = missing_unless_sent(config_override);

    if config_dir.exists() {
        let sandbox_config_dir = "/home/agent/.config/coyote";
        ensure_sandbox_dir(program, stdin, name, sandbox_config_dir)?;
        let dest = format!("{name}:{sandbox_config_dir}/");
        config_override_outcome = copy_config_entries(
            &config_dir,
            config_override,
            policy,
            &env::temp_dir(),
            |path| sbx_cp(program, stdin, &path.display().to_string(), &dest),
        )?;
        chown_agent_recursive(program, stdin, name, sandbox_config_dir)?;
    } else {
        debug!(
            "Skipping config copy: {} does not exist",
            config_dir.display()
        );
    }

    let oauth_tokens_dir = paths::oauth_tokens_dir();
    if !policy.copies_oauth_tokens() {
        debug!("Skipping OAuth token copy for a worker run sandbox");
    } else if oauth_tokens_dir.exists() {
        let sandbox_cache_dir = "/home/agent/.cache";
        let sandbox_oauth_dir = "/home/agent/.cache/coyote/oauth";
        ensure_sandbox_dir(program, stdin, name, sandbox_oauth_dir)?;
        let dest = format!("{name}:{sandbox_oauth_dir}/");
        for entry in fs::read_dir(&oauth_tokens_dir)
            .with_context(|| format!("Failed to read {}", oauth_tokens_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if !is_copied_oauth_file(&path) {
                continue;
            }
            sbx_cp(program, stdin, &path.display().to_string(), &dest)?;
        }
        chown_agent_recursive(program, stdin, name, sandbox_cache_dir)?;
    } else {
        debug!(
            "Skipping OAuth token copy: {} does not exist",
            oauth_tokens_dir.display()
        );
    }

    Ok(CopyOutcome {
        config_override: config_override_outcome,
    })
}

/// MCP OAuth files stay on the host: the sandbox gets those tokens only
/// through the sbx credential proxy. Provider token files are still copied.
fn is_copied_oauth_file(path: &Path) -> bool {
    !path
        .file_name()
        .and_then(OsStr::to_str)
        .is_some_and(oauth::is_mcp_oauth_file)
}

fn ensure_sandbox_dir(program: &str, stdin: StdinMode, sandbox: &str, dir: &str) -> Result<()> {
    let dir_q = shell_words::quote(dir);
    let cmd = format!("sudo mkdir -p {dir_q} && sudo chown agent:agent {dir_q}");

    debug!("sbx exec {sandbox}: {cmd}");

    let status = setup_command_for(program, stdin, ["exec", sandbox, "sh", "-c", &cmd])
        .status()
        .context("Failed to spawn `sbx exec` to prepare destination directory")?;

    if !status.success() {
        bail!("Preparing sandbox directory '{dir}' failed: sbx exec exited with {status}");
    }

    Ok(())
}

fn sbx_cp(program: &str, stdin: StdinMode, src: &str, dest: &str) -> Result<()> {
    debug!("sbx cp {src} {dest}");
    let status = setup_command_for(program, stdin, ["cp", src, dest])
        .status()
        .context("Failed to spawn `sbx cp`")?;

    if !status.success() {
        bail!("`sbx cp {src} {dest}` exited with {status}");
    }

    Ok(())
}

fn exec_coyote(name: &str, forwarded: &[OsString]) -> Result<i32> {
    let stdin_is_tty = io::stdin().is_terminal();
    let interactive = is_interactive(stdin_is_tty, io::stdout().is_terminal(), forwarded);
    let (subcommand, args, stdin) = if interactive {
        (
            "run",
            forwarding_run_args(name, forwarded),
            Stdio::inherit(),
        )
    } else {
        let cwd = env::current_dir().context("Failed to determine current directory")?;
        let cwd = logical_cwd(env::var_os("PWD").as_deref(), &cwd);
        let args = exec_args(name, &cwd, stdin_is_tty, forwarded);
        ("exec", args, exec_stdin_mode(stdin_is_tty).into())
    };
    debug!("{}", launch_log_line(subcommand, name, forwarded.len()));
    let mut child = Command::new(SBX_BINARY)
        .args(&args)
        .stdin(stdin)
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("Failed to spawn `sbx {subcommand}`"))?;
    let _ignore_signals = SignalIgnoreGuard::new();
    let status = child
        .wait()
        .with_context(|| format!("Failed to wait for `sbx {subcommand}`"))?;

    Ok(exit_code(status))
}

/// Forwarded arguments can carry the user's prompt, so only their count is
/// logged.
fn launch_log_line(subcommand: &str, name: &str, forwarded_count: usize) -> String {
    format!("sbx {subcommand} in sandbox '{name}' with {forwarded_count} forwarded argument(s)")
}

/// The terminal sends Ctrl-C to the whole foreground process group, so the
/// host must survive it to propagate the child's exit code. Install it only
/// after spawning: an ignored disposition is inherited across exec and would
/// make the child ignore Ctrl-C too.
#[cfg(unix)]
struct SignalIgnoreGuard {
    saved: Vec<(libc::c_int, libc::sigaction)>,
}

#[cfg(unix)]
impl SignalIgnoreGuard {
    fn new() -> Self {
        let saved = [libc::SIGINT, libc::SIGQUIT]
            .into_iter()
            .filter_map(|signal| {
                // SAFETY: an all-zero sigaction is a valid value (empty mask, no flags).
                let mut ignore: libc::sigaction = unsafe { std::mem::zeroed() };
                ignore.sa_sigaction = libc::SIG_IGN;
                // SAFETY: as above; sigaction overwrites it on success.
                let mut previous: libc::sigaction = unsafe { std::mem::zeroed() };
                // SAFETY: both pointers refer to live, initialised sigaction values.
                let rc = unsafe { libc::sigaction(signal, &ignore, &mut previous) };
                (rc == 0).then_some((signal, previous))
            })
            .collect();
        Self { saved }
    }
}

#[cfg(unix)]
impl Drop for SignalIgnoreGuard {
    fn drop(&mut self) {
        for (signal, previous) in &self.saved {
            // SAFETY: `previous` is the disposition sigaction returned for this signal.
            unsafe { libc::sigaction(*signal, previous, std::ptr::null_mut()) };
        }
    }
}

#[cfg(not(unix))]
struct SignalIgnoreGuard;

#[cfg(not(unix))]
impl SignalIgnoreGuard {
    fn new() -> Self {
        Self
    }
}

/// sbx records the workspace under the path the user typed, so a cwd reached
/// through a symlink must be named by `$PWD` rather than its resolved target.
fn logical_cwd(pwd: Option<&OsStr>, current: &Path) -> PathBuf {
    let same_dir = |pwd: &Path| match (fs::canonicalize(pwd), fs::canonicalize(current)) {
        (Ok(pwd), Ok(current)) => pwd == current,
        _ => false,
    };
    pwd.map(Path::new)
        .filter(|pwd| pwd.is_absolute() && same_dir(pwd))
        .unwrap_or(current)
        .to_path_buf()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StdinMode {
    Inherit,
    Null,
}

impl From<StdinMode> for Stdio {
    fn from(mode: StdinMode) -> Self {
        match mode {
            StdinMode::Inherit => Stdio::inherit(),
            StdinMode::Null => Stdio::null(),
        }
    }
}

/// Setup children must not swallow piped stdin meant for the inner Coyote,
/// but keep a terminal so sbx can still prompt.
fn setup_stdin_mode(stdin_is_tty: bool) -> StdinMode {
    if stdin_is_tty {
        StdinMode::Inherit
    } else {
        StdinMode::Null
    }
}

/// The inner Coyote reads stdin whenever it is not a terminal, so forwarding
/// the user's terminal through `sbx exec -i` would block it until Ctrl-D. It
/// gets EOF instead; only piped input is passed through.
fn exec_stdin_mode(stdin_is_tty: bool) -> StdinMode {
    if stdin_is_tty {
        StdinMode::Null
    } else {
        StdinMode::Inherit
    }
}

/// Only the inner Coyote may write to stdout, so a setup child's stdout is
/// sent to stderr.
fn setup_command<I, S>(args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    setup_command_for(
        SBX_BINARY,
        setup_stdin_mode(io::stdin().is_terminal()),
        args,
    )
}

fn setup_command_for<I, S>(program: &str, stdin: StdinMode, args: I) -> Command
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(stdin)
        .stdout(Stdio::from(io::stderr()))
        .stderr(Stdio::inherit());
    command
}

fn exit_code(status: ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return 128 + signal;
        }
    }

    1
}

/// `sbx run` allocates a pty and writes terminal queries to stdout, which
/// corrupts piped output, so it is only used when a human is attached and
/// the inner Coyote is not asked to run headless.
fn is_interactive(stdin_tty: bool, stdout_tty: bool, forwarded: &[OsString]) -> bool {
    stdin_tty
        && stdout_tty
        && !forwarded
            .iter()
            .take_while(|arg| *arg != "--")
            .any(|arg| arg == "--headless" || arg == "--acp-server")
}

/// Kits are bound at create time; sbx rejects `--kit` on a `run` against an
/// existing sandbox.
fn run_args(name: &str) -> Vec<String> {
    vec!["run".to_string(), "--name".to_string(), name.to_string()]
}

fn forwarding_run_args(name: &str, forwarded: &[OsString]) -> Vec<OsString> {
    let mut args: Vec<OsString> = run_args(name).into_iter().map(OsString::from).collect();
    if !forwarded.is_empty() {
        args.push("--".into());
        args.extend_from_slice(forwarded);
    }

    args
}

/// The sandbox mounts the workspace at the same absolute path as the host,
/// so the host working directory is valid inside it.
fn exec_args(name: &str, cwd: &Path, stdin_is_tty: bool, forwarded: &[OsString]) -> Vec<OsString> {
    let mut args: Vec<OsString> = vec!["exec".into()];
    if !stdin_is_tty {
        args.push("-i".into());
    }
    args.extend(["-w".into(), cwd.into(), name.into(), "coyote".into()]);
    args.extend_from_slice(forwarded);

    args
}

fn chown_agent_recursive(program: &str, stdin: StdinMode, sandbox: &str, path: &str) -> Result<()> {
    let path_q = shell_words::quote(path);
    let cmd = format!("sudo chown -R agent:agent {path_q}");

    debug!("sbx exec {sandbox}: {cmd}");

    let status = setup_command_for(program, stdin, ["exec", sandbox, "sh", "-c", &cmd])
        .status()
        .context("Failed to spawn `sbx exec` to chown copied files")?;

    if !status.success() {
        bail!("Chowning '{path}' in sandbox failed: sbx exec exited with {status}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::kit::KitSummary;
    use crate::testing::{
        CacheDirGuard, ScratchDirGuard, TempLocalVault, TestConfigDirGuard, install_log_collector,
        warn_snapshot,
    };
    use serial_test::serial;

    fn rag_with(driver_config: &[(&str, &str)]) -> RagData {
        let mut data = RagData::new("m".into(), 1024, 50, None, 5, None, Default::default());
        data.driver = "qdrant".to_string();
        data.attached = true;
        for (k, v) in driver_config {
            data.driver_config.insert(k.to_string(), v.to_string());
        }
        data
    }

    #[test]
    fn secret_names_are_found_whatever_the_field_is_called() {
        let data = rag_with(&[
            ("host", "qdrant.example.com:6333"),
            ("collection", "docs"),
            ("token", "{{SOME_TOKEN}}"),
        ]);

        assert_eq!(driver_config_secret_names(&data), vec!["SOME_TOKEN"]);
    }

    #[test]
    fn a_literal_credential_is_not_treated_as_a_secret_name() {
        let data = rag_with(&[("api_key", "sk-a-real-looking-key")]);

        assert!(driver_config_secret_names(&data).is_empty());
    }

    #[test]
    fn plain_values_are_never_mistaken_for_secrets() {
        let data = rag_with(&[("host", "localhost:6333"), ("collection", "docs")]);

        assert!(driver_config_secret_names(&data).is_empty());
    }

    #[test]
    fn a_partial_placeholder_is_not_a_credential() {
        let data = rag_with(&[("api_key", "Bearer {{KEY}}")]);

        assert!(driver_config_secret_names(&data).is_empty());
    }

    #[test]
    fn several_secrets_are_all_found_and_deduped() {
        let data = rag_with(&[
            ("api_key", "{{QDRANT_KEY}}"),
            ("host", "localhost:6333"),
            ("token", "{{ OTHER_TOKEN }}"),
            ("fallback_key", "{{QDRANT_KEY}}"),
        ]);

        assert_eq!(
            driver_config_secret_names(&data),
            vec!["QDRANT_KEY", "OTHER_TOKEN"],
            "order follows driver_config, and a repeat is not registered twice"
        );
    }

    /// Pinned to the `sbx secret ls` output shape of sbx v0.38.0.
    const SECRET_LS_SAMPLE: &str = "\
SCOPE      TYPE      NAME               SECRET
(global)   service   github             (stored)
(global)   service   kong-prod-pat      (stored)
(global)   service   anthropic          (oauth configured)

CUSTOM SECRETS
SCOPE      TARGETS          ENV              PLACEHOLDER               SECRET
(global)   api.stripe.com   STRIPE_API_KEY   sbx-cs-97BPiO11AS93Tlo5   rk_liv******...******JT6n
";

    #[test]
    fn parse_sbx_secret_ls_reads_both_sections() {
        let secrets = parse_sbx_secret_ls(SECRET_LS_SAMPLE);

        assert_eq!(
            secrets.services,
            HashSet::from([
                "github".to_string(),
                "kong-prod-pat".to_string(),
                "anthropic".to_string()
            ])
        );
        let custom = secrets.custom.get("STRIPE_API_KEY").unwrap();
        assert_eq!(
            custom.targets,
            BTreeSet::from(["api.stripe.com".to_string()])
        );
        assert_eq!(custom.placeholder, "sbx-cs-97BPiO11AS93Tlo5");
    }

    #[test]
    fn parse_sbx_secret_ls_splits_comma_separated_targets() {
        // Pinned to a live capture: multiple --host targets render as one
        // comma+space-separated TARGETS field, columns padded to 2+ spaces.
        let output = "\
SCOPE      TYPE      NAME     SECRET
(global)   service   github   (stored)

CUSTOM SECRETS
SCOPE      TARGETS                                                                             ENV                 PLACEHOLDER               SECRET
(global)   probe.invalid, other.probe.invalid, a-quite-long-hostname.subdomain.probe.invalid   COYOTE_TEST_PROBE   sbx-cs-TdaC76ZA3MYAfNAt   probe-*******
";

        let secrets = parse_sbx_secret_ls(output);

        let custom = secrets.custom.get("COYOTE_TEST_PROBE").unwrap();
        assert_eq!(
            custom.targets,
            BTreeSet::from([
                "probe.invalid".to_string(),
                "other.probe.invalid".to_string(),
                "a-quite-long-hostname.subdomain.probe.invalid".to_string()
            ])
        );
        assert_eq!(custom.placeholder, "sbx-cs-TdaC76ZA3MYAfNAt");
    }

    #[test]
    fn parse_sbx_secret_ls_without_custom_section() {
        let output = "\
SCOPE      TYPE      NAME     SECRET
(global)   service   github   (stored)
";

        let secrets = parse_sbx_secret_ls(output);

        assert_eq!(secrets.services, HashSet::from(["github".to_string()]));
        assert!(secrets.custom.is_empty());
    }

    #[test]
    fn parse_sbx_secret_ls_ignores_non_global_rows() {
        let output = "\
SCOPE      TYPE      NAME     SECRET
my-box     service   github   (stored)

CUSTOM SECRETS
SCOPE    TARGETS          ENV       PLACEHOLDER    SECRET
my-box   api.stripe.com   API_KEY   sbx-cs-abc12   sk-***
";

        let secrets = parse_sbx_secret_ls(output);

        assert!(secrets.services.is_empty());
        assert!(secrets.custom.is_empty());
    }

    #[test]
    fn parse_sbx_secret_ls_handles_empty_output() {
        let secrets = parse_sbx_secret_ls("");

        assert!(secrets.services.is_empty());
        assert!(secrets.custom.is_empty());
    }

    fn plan_for(secret_name: &str, hosts: &[&str]) -> CustomSecretPlan {
        CustomSecretPlan {
            value: CustomSecretValue::Vault {
                secret_name: secret_name.to_string(),
                strict: true,
            },
            hosts: hosts.iter().map(|h| h.to_string()).collect(),
            sources: BTreeSet::from(["test".to_string()]),
        }
    }

    fn strs(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn custom_secret_targets_falls_back_to_wildcard() {
        assert_eq!(
            custom_secret_targets(&plan_for("KEY", &[])),
            Some(vec!["**".to_string()])
        );
        assert_eq!(
            custom_secret_targets(&plan_for("KEY", &["api.example.com"])),
            Some(vec!["api.example.com".to_string()])
        );
    }

    #[test]
    fn custom_secret_targets_skip_an_oauth_token_without_hosts_instead_of_the_wildcard() {
        let plan = CustomSecretPlan {
            value: CustomSecretValue::Command("token-command".to_string()),
            hosts: BTreeSet::new(),
            sources: BTreeSet::from(["MCP server(s) 'notion'".to_string()]),
        };

        assert_eq!(custom_secret_targets(&plan), None);
    }

    #[test]
    fn plan_action_registers_when_no_secret_exists() {
        assert_eq!(
            plan_custom_secret_action(None, &strs(&["api.example.com"])),
            CustomSecretAction::Register {
                targets: strs(&["api.example.com"])
            }
        );
    }

    #[test]
    fn plan_action_skips_a_covering_registration() {
        let existing = CustomSecret {
            targets: BTreeSet::from(["a.example.com".to_string(), "b.example.com".to_string()]),
            placeholder: "sbx-cs-x".to_string(),
        };

        assert_eq!(
            plan_custom_secret_action(Some(&existing), &strs(&["a.example.com"])),
            CustomSecretAction::Covered
        );
        assert_eq!(
            plan_custom_secret_action(Some(&existing), &strs(&["a.example.com", "b.example.com"])),
            CustomSecretAction::Covered
        );
    }

    #[test]
    fn plan_action_treats_wildcard_as_covering_everything() {
        let existing = CustomSecret {
            targets: BTreeSet::from(["**".to_string()]),
            placeholder: "sbx-cs-x".to_string(),
        };

        assert_eq!(
            plan_custom_secret_action(Some(&existing), &strs(&["any.example.com"])),
            CustomSecretAction::Covered,
            "a wildcard registration is never narrowed, only noted"
        );
    }

    #[test]
    fn plan_action_replaces_on_target_drift_with_the_union() {
        let existing = CustomSecret {
            targets: BTreeSet::from(["a.example.com".to_string()]),
            placeholder: "sbx-cs-x".to_string(),
        };

        assert_eq!(
            plan_custom_secret_action(Some(&existing), &strs(&["b.example.com"])),
            CustomSecretAction::Replace {
                placeholder: "sbx-cs-x".to_string(),
                targets: strs(&["a.example.com", "b.example.com"]),
            },
            "drift removes the old registration (by placeholder) and re-registers \
             with the union so scope widened outside Coyote is never narrowed"
        );
    }

    #[test]
    fn shared_rag_and_mcp_secret_accumulates_one_plan_with_unioned_hosts() {
        let mut plans: BTreeMap<String, CustomSecretPlan> = BTreeMap::new();
        let vault_value = |strict| CustomSecretValue::Vault {
            secret_name: "OPENAI_KEY".to_string(),
            strict,
        };

        add_custom_secret_plan(
            &mut plans,
            "COYOTE_SECRET_OPENAI_KEY",
            vault_value(false),
            strs(&["qdrant.example.com"]),
            "RAG 'docs'".to_string(),
        )
        .unwrap();
        add_custom_secret_plan(
            &mut plans,
            "COYOTE_SECRET_OPENAI_KEY",
            vault_value(true),
            strs(&["api.openai.com"]),
            "MCP server(s) 'assistant'".to_string(),
        )
        .unwrap();

        assert_eq!(plans.len(), 1, "one env var must yield one registration");
        let plan = &plans["COYOTE_SECRET_OPENAI_KEY"];
        assert_eq!(
            plan.hosts,
            BTreeSet::from([
                "api.openai.com".to_string(),
                "qdrant.example.com".to_string()
            ]),
            "targets from every source are unioned, not last-writer-wins"
        );
        assert_eq!(
            plan.sources,
            BTreeSet::from([
                "MCP server(s) 'assistant'".to_string(),
                "RAG 'docs'".to_string()
            ])
        );
        assert_eq!(
            plan.value,
            vault_value(true),
            "any strict source upgrades the whole plan to a hard error on a missing secret"
        );
    }

    #[test]
    fn one_env_var_with_two_different_value_sources_is_an_error() {
        let mut plans: BTreeMap<String, CustomSecretPlan> = BTreeMap::new();
        add_custom_secret_plan(
            &mut plans,
            "COYOTE_MCP_OAUTH_A_B",
            CustomSecretValue::Command("token-command a-b".to_string()),
            strs(&["a.example.com"]),
            "MCP server(s) 'a-b'".to_string(),
        )
        .unwrap();

        for value in [
            CustomSecretValue::Command("token-command a_b".to_string()),
            CustomSecretValue::Vault {
                secret_name: "a_b".to_string(),
                strict: true,
            },
        ] {
            let err = add_custom_secret_plan(
                &mut plans,
                "COYOTE_MCP_OAUTH_A_B",
                value,
                strs(&["b.example.com"]),
                "MCP server(s) 'a_b'".to_string(),
            )
            .unwrap_err()
            .to_string();

            assert!(err.contains("COYOTE_MCP_OAUTH_A_B"), "{err}");
            assert!(err.contains("two different values"), "{err}");
        }
        assert_eq!(
            plans["COYOTE_MCP_OAUTH_A_B"].hosts,
            BTreeSet::from(["a.example.com".to_string()]),
            "a refused source leaves the plan untouched"
        );
    }

    #[test]
    fn secret_set_args_register_a_command_with_force_and_the_refresh_interval() {
        let refresh = oauth::sbx_mcp_oauth_refresh_arg();

        assert_eq!(
            secret_set_args(
                "coyote-mcp-oauth-notion",
                &SbxSecretValue::Command("token-cmd")
            ),
            strs(&[
                "secret",
                "set",
                "coyote-mcp-oauth-notion",
                "--force",
                "--refresh",
                &refresh,
                "--command",
                "token-cmd",
            ])
        );
    }

    #[test]
    fn secret_set_args_keep_a_stdin_value_off_argv() {
        assert_eq!(
            secret_set_args("github", &SbxSecretValue::Stdin("s3cret-value")),
            strs(&["secret", "set", "github"])
        );
    }

    #[test]
    fn secret_set_custom_args_register_a_command_on_every_target_host() {
        let refresh = oauth::sbx_mcp_oauth_refresh_arg();
        let targets = strs(&["a.example.com", "b.example.com"]);

        assert_eq!(
            secret_set_custom_args(
                "COYOTE_MCP_OAUTH_NOTION",
                &targets,
                &SbxSecretValue::Command("token-cmd")
            ),
            strs(&[
                "secret",
                "set-custom",
                "--env",
                "COYOTE_MCP_OAUTH_NOTION",
                "--host",
                "a.example.com",
                "--host",
                "b.example.com",
                "--command",
                "token-cmd",
                "--refresh",
                &refresh,
            ])
        );
    }

    #[test]
    fn secret_set_custom_args_keep_a_stdin_value_off_argv() {
        let args = secret_set_custom_args(
            "COYOTE_SECRET_KEY",
            &strs(&["api.example.com"]),
            &SbxSecretValue::Stdin("s3cret-value"),
        );

        assert_eq!(
            args,
            strs(&[
                "secret",
                "set-custom",
                "--env",
                "COYOTE_SECRET_KEY",
                "--host",
                "api.example.com",
            ])
        );
    }

    #[test]
    fn failure_hints_for_a_command_print_the_command_and_refresh_form() {
        let refresh = oauth::sbx_mcp_oauth_refresh_arg();
        let value = SbxSecretValue::Command("env A=b /bin/coyote --mcp-oauth-token notion");
        let quoted = "'env A=b /bin/coyote --mcp-oauth-token notion'";

        let hint = secret_set_hint("coyote-mcp-oauth-notion", &value);
        assert_eq!(
            hint,
            format!(
                "sbx secret set coyote-mcp-oauth-notion --force --refresh {refresh} \
                 --command {quoted}"
            )
        );

        let hint = secret_set_custom_hint(
            "COYOTE_MCP_OAUTH_NOTION",
            &strs(&["mcp.notion.com"]),
            &value,
        );
        assert_eq!(
            hint,
            format!(
                "sbx secret set-custom --env COYOTE_MCP_OAUTH_NOTION --host mcp.notion.com \
                 --command {quoted} --refresh {refresh}"
            )
        );
    }

    #[test]
    fn failure_hints_for_a_stdin_value_point_at_the_prompt_without_the_value() {
        let value = SbxSecretValue::Stdin("s3cret-value");

        assert_eq!(
            secret_set_hint("github", &value),
            "sbx secret set github (the value is read from the prompt)"
        );
        assert_eq!(
            secret_set_custom_hint("COYOTE_SECRET_KEY", &strs(&["api.example.com"]), &value),
            "sbx secret set-custom --env COYOTE_SECRET_KEY --host 'api.example.com' \
             (the value is read from the prompt)"
        );
    }

    #[test]
    fn token_command_line_quotes_every_piece_for_the_shell() {
        let cache = Path::new("/tmp/coyote cache");
        let exe = Path::new("/Applications/My Tools/coyote");

        for server in ["my server", "it's"] {
            let line = token_command_line(cache, exe, server).unwrap();

            assert_eq!(
                shell_words::split(&line).unwrap(),
                vec![
                    "env".to_string(),
                    format!("{}=/tmp/coyote cache", get_env_name("cache_dir")),
                    "/Applications/My Tools/coyote".to_string(),
                    oauth::MCP_OAUTH_TOKEN_FLAG.to_string(),
                    server.to_string(),
                ],
                "{line}"
            );
        }
    }

    #[test]
    #[serial]
    fn mcp_oauth_token_command_pins_the_host_cache_dir_and_current_exe() {
        let cache = CacheDirGuard::new("token-command");

        let line = mcp_oauth_token_command("notion").unwrap();

        let exe = env::current_exe().unwrap();
        assert_eq!(
            shell_words::split(&line).unwrap(),
            vec![
                "env".to_string(),
                format!("{}={}", get_env_name("cache_dir"), cache.root.display()),
                exe.display().to_string(),
                oauth::MCP_OAUTH_TOKEN_FLAG.to_string(),
                "notion".to_string(),
            ]
        );
    }

    fn write_mcp_oauth_token(server: &str) {
        fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
        fs::write(
            paths::token_file(&format!("mcp_{server}")),
            r#"{"access_token":"tok","expires_at":0}"#,
        )
        .unwrap();
    }

    #[test]
    #[serial]
    fn mcp_oauth_servers_are_the_remote_servers_with_a_stored_token() {
        let _cache = CacheDirGuard::new("oauth-servers");
        for server in ["notion", "local", "broken"] {
            write_mcp_oauth_token(server);
        }
        let config = serde_json::json!({
            "notion": { "type": "http", "url": "https://mcp.notion.com/mcp" },
            "linear": { "type": "sse", "url": "https://mcp.linear.app/sse" },
            "local": { "type": "stdio", "command": "local-mcp" },
            "broken": { "type": "http", "url": "https://x.example", "unknown": true }
        });

        let servers = mcp_oauth_servers(config.as_object().unwrap());

        assert_eq!(servers, BTreeSet::from(["notion".to_string()]));
    }

    #[test]
    #[serial]
    fn mcp_oauth_servers_skip_a_name_that_could_escape_the_token_dir() {
        let _cache = CacheDirGuard::new("oauth-unsafe-names");
        for server in ["notion", "a..b"] {
            write_mcp_oauth_token(server);
        }
        let config = serde_json::json!({
            "notion": { "type": "http", "url": "https://mcp.notion.com/mcp" },
            "a..b": { "type": "http", "url": "https://a.example/mcp" },
            "x/y": { "type": "http", "url": "https://x.example/mcp" }
        });

        let servers = mcp_oauth_servers(config.as_object().unwrap());

        assert!(paths::token_file("mcp_a..b").exists());
        assert_eq!(servers, BTreeSet::from(["notion".to_string()]));
    }

    #[test]
    #[serial]
    fn plan_generated_mixin_provisions_a_signed_in_remote_server_without_a_vault_secret_name() {
        let _config = TestConfigDirGuard::new("mcp-plan-oauth");
        write_mcp_oauth_token("notion");
        fs::write(
            paths::mcp_config_file(),
            r#"{"mcpServers": {"notion": {"type": "http", "url": "https://mcp.notion.com/mcp"}}}"#,
        )
        .unwrap();

        let plan = plan_generated_mixin(None).unwrap().unwrap();

        assert_eq!(plan.credentials.len(), 1);
        assert_eq!(
            plan.credentials[0].source,
            CredentialSource::McpOAuth {
                server: "notion".to_string()
            }
        );
        assert!(plan.credentials[0].proxy_managed);
        assert!(plan.secret_names.is_empty());
    }

    #[test]
    fn only_vault_secrets_keep_an_existing_proxy_registration() {
        let registered = parse_sbx_secret_ls(
            "\
SCOPE      TYPE      NAME                      SECRET
(global)   service   my-token                  (stored)
(global)   service   coyote-mcp-oauth-notion   (stored)
",
        );
        let oauth_source = CredentialSource::McpOAuth {
            server: "notion".to_string(),
        };
        let vault_source = CredentialSource::VaultSecret("my_token".to_string());

        assert!(!keeps_existing_registration(
            &oauth_source,
            "coyote-mcp-oauth-notion",
            &registered
        ));
        assert!(keeps_existing_registration(
            &vault_source,
            "my-token",
            &registered
        ));
        assert!(!keeps_existing_registration(
            &vault_source,
            "other-token",
            &registered
        ));
    }

    #[test]
    #[serial]
    fn a_demoted_oauth_credential_becomes_a_command_plan_scoped_to_its_host() {
        let store = TempLocalVault::new("demoted-oauth");
        let config = serde_json::json!({
            "kong-prod": { "type": "http", "url": "https://us.mcp.konghq.com/" },
            "kong-staging": { "type": "http", "url": "https://us.mcp.konghq.com/" }
        });
        let oauth_servers = BTreeSet::from(["kong-prod".to_string(), "kong-staging".to_string()]);
        let credentials =
            mcp_credentials::collect_credentials(config.as_object().unwrap(), &oauth_servers)
                .unwrap();
        let mut plans = BTreeMap::new();

        provision_mcp_secrets(
            &store.vault,
            &SbxSecrets::default(),
            &credentials,
            &mut plans,
        )
        .unwrap();

        assert_eq!(
            plans.keys().cloned().collect::<Vec<_>>(),
            strs(&[
                "COYOTE_MCP_OAUTH_KONG_PROD",
                "COYOTE_MCP_OAUTH_KONG_STAGING"
            ])
        );
        for (env_var, server) in [
            ("COYOTE_MCP_OAUTH_KONG_PROD", "kong-prod"),
            ("COYOTE_MCP_OAUTH_KONG_STAGING", "kong-staging"),
        ] {
            let plan = &plans[env_var];
            assert_eq!(
                plan.value,
                CustomSecretValue::Command(mcp_oauth_token_command(server).unwrap())
            );
            assert_eq!(
                custom_secret_targets(plan),
                Some(strs(&["us.mcp.konghq.com"]))
            );
        }
        assert!(!store.has_secrets_file(), "the vault is never touched");
    }

    #[test]
    fn mcp_oauth_files_are_not_copied_but_provider_token_files_are() {
        let dir = Path::new("/home/me/.cache/coyote/oauth");

        assert!(is_copied_oauth_file(&dir.join("claude_oauth_tokens.json")));
        assert!(is_copied_oauth_file(
            &dir.join("my-openai_oauth_tokens.json")
        ));
        assert!(!is_copied_oauth_file(
            &dir.join("mcp_notion_oauth_tokens.json")
        ));
        assert!(!is_copied_oauth_file(
            &dir.join("mcp_notion_registration.json")
        ));
    }

    fn listing(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    const HOST_CONFIG: &str = "mesh:\n  enabled: true\n";

    /// A host config dir holding config.yaml and a second file, plus an empty temp root.
    fn copy_fixture(label: &str) -> (ScratchDirGuard, PathBuf, PathBuf) {
        let scratch = ScratchDirGuard::new(label);
        let host_dir = scratch.path.join("host");
        let temp_root = scratch.path.join("tmp");
        fs::create_dir(&host_dir).unwrap();
        fs::create_dir(&temp_root).unwrap();
        fs::write(host_dir.join(CONFIG_FILE_NAME), HOST_CONFIG).unwrap();
        fs::write(host_dir.join("mcp.json"), "{}").unwrap();
        (scratch, host_dir, temp_root)
    }

    #[test]
    fn an_override_sends_a_private_staged_config_yaml() {
        let (_scratch, host_dir, temp_root) = copy_fixture("copy-override");
        let host_config = host_dir.join(CONFIG_FILE_NAME);
        let content = "mesh:\n  enabled: true\n  rnsd:\n    port: 4242\n";

        let (source, outcome) = copy_source(&host_config, Some(content), &temp_root);

        assert!(matches!(outcome, OverrideOutcome::Applied), "{outcome:?}");
        assert_ne!(source.path, host_config);
        assert!(source.path.starts_with(&temp_root));
        assert_eq!(source.path.file_name().unwrap(), CONFIG_FILE_NAME);
        assert_eq!(fs::read_to_string(&source.path).unwrap(), content);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&source.path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let staging_dir = source.path.parent().unwrap();
            let dir_mode = fs::metadata(staging_dir).unwrap().permissions().mode();
            assert_eq!(dir_mode & 0o777, 0o700);
        }
        drop(source);
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
        assert_eq!(
            fs::read_to_string(&host_config).unwrap(),
            "mesh:\n  enabled: true\n"
        );
    }

    #[test]
    fn an_override_that_cannot_be_staged_sends_the_host_file() {
        let (scratch, host_dir, _temp_root) = copy_fixture("copy-override-fails");
        let host_config = host_dir.join(CONFIG_FILE_NAME);
        let not_a_dir = scratch.path.join("not-a-dir");
        fs::write(&not_a_dir, "").unwrap();

        let (source, outcome) = copy_source(&host_config, Some("mesh: {}\n"), &not_a_dir);

        let OverrideOutcome::Failed(err) = outcome else {
            panic!("expected a staging failure, got {outcome:?}");
        };
        assert!(format!("{err:#}").contains("Failed to create"), "{err:#}");
        assert_eq!(source.path, host_config);
        drop(source);
        assert_eq!(fs::read(&not_a_dir).unwrap(), b"");
        assert_eq!(
            fs::read_to_string(&host_config).unwrap(),
            "mesh:\n  enabled: true\n"
        );
    }

    #[test]
    fn without_an_override_the_host_config_is_sent() {
        let (_scratch, host_dir, temp_root) = copy_fixture("copy-no-override");
        let host_config = host_dir.join(CONFIG_FILE_NAME);

        let (source, outcome) = copy_source(&host_config, None, &temp_root);

        assert!(
            matches!(outcome, OverrideOutcome::NotRequested),
            "{outcome:?}"
        );
        assert_eq!(source.path, host_config);
        assert!(listing(&temp_root).is_empty());
    }

    #[test]
    fn an_override_leaves_other_entries_alone() {
        let (_scratch, host_dir, temp_root) = copy_fixture("copy-other-entry");
        let other = host_dir.join("mcp.json");

        let (source, outcome) = copy_source(&other, Some("mesh: {}\n"), &temp_root);

        assert!(
            matches!(outcome, OverrideOutcome::NotRequested),
            "{outcome:?}"
        );
        assert_eq!(source.path, other);
        assert!(listing(&temp_root).is_empty());
        assert_eq!(fs::read_to_string(&other).unwrap(), "{}");
    }

    #[test]
    fn an_override_for_a_missing_config_yaml_is_not_requested() {
        let (_scratch, host_dir, temp_root) = copy_fixture("copy-missing-config");
        let host_config = host_dir.join(CONFIG_FILE_NAME);
        fs::remove_file(&host_config).unwrap();

        let (source, outcome) = copy_source(&host_config, Some("mesh: {}\n"), &temp_root);

        assert!(
            matches!(outcome, OverrideOutcome::NotRequested),
            "{outcome:?}"
        );
        assert_eq!(source.path, host_config);
        assert!(listing(&temp_root).is_empty());
    }

    /// `copy_fixture` plus a vault data file, which the copy loop must never send.
    fn config_dir_fixture(label: &str) -> (ScratchDirGuard, PathBuf, PathBuf) {
        let (scratch, host_dir, temp_root) = copy_fixture(label);
        fs::write(host_dir.join(VAULT_DATA_FILE_NAME), "secret: x\n").unwrap();
        (scratch, host_dir, temp_root)
    }

    fn assert_host_unchanged(host_dir: &Path) {
        assert_eq!(
            fs::read_to_string(host_dir.join(CONFIG_FILE_NAME)).unwrap(),
            HOST_CONFIG
        );
        assert_eq!(fs::read_to_string(host_dir.join("mcp.json")).unwrap(), "{}");
        assert_eq!(
            fs::read_to_string(host_dir.join(VAULT_DATA_FILE_NAME)).unwrap(),
            "secret: x\n"
        );
    }

    #[test]
    fn copy_config_entries_sends_a_staged_override_and_the_other_entries() {
        let (_scratch, host_dir, temp_root) = config_dir_fixture("copy-loop-applied");
        fs::write(host_dir.join("a-before.json"), "{}").unwrap();
        fs::write(host_dir.join("z-after.json"), "{}").unwrap();
        let content = "mesh:\n  enabled: true\n  rnsd:\n    port: 4242\n";
        let mut sent = Vec::new();

        let outcome = copy_config_entries(
            &host_dir,
            Some(content),
            CopyPolicy::Full,
            &temp_root,
            |path| {
                if path.starts_with(&temp_root) {
                    assert_eq!(path.file_name().unwrap(), CONFIG_FILE_NAME);
                    assert_eq!(fs::read_to_string(path).unwrap(), content);
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let mode = fs::metadata(path).unwrap().permissions().mode();
                        assert_eq!(mode & 0o777, 0o600);
                    }
                    sent.push(PathBuf::from("<staged>"));
                } else {
                    sent.push(path.to_path_buf());
                }
                Ok(())
            },
        )
        .unwrap();

        assert!(matches!(outcome, OverrideOutcome::Applied), "{outcome:?}");
        sent.sort();
        let mut expected = vec![
            PathBuf::from("<staged>"),
            host_dir.join("a-before.json"),
            host_dir.join("mcp.json"),
            host_dir.join("z-after.json"),
        ];
        expected.sort();
        assert_eq!(sent, expected);
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
        assert_host_unchanged(&host_dir);
    }

    #[test]
    fn copy_config_entries_sends_the_host_config_when_staging_fails() {
        let (scratch, host_dir, _temp_root) = config_dir_fixture("copy-loop-failed");
        let not_a_dir = scratch.path.join("not-a-dir");
        fs::write(&not_a_dir, "").unwrap();
        let mut sent = Vec::new();

        let outcome = copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::Full,
            &not_a_dir,
            |path| {
                sent.push(path.to_path_buf());
                Ok(())
            },
        )
        .unwrap();

        let OverrideOutcome::Failed(err) = outcome else {
            panic!("expected a staging failure, got {outcome:?}");
        };
        assert!(format!("{err:#}").contains("Failed to create"), "{err:#}");
        sent.sort();
        let mut expected = vec![host_dir.join(CONFIG_FILE_NAME), host_dir.join("mcp.json")];
        expected.sort();
        assert_eq!(sent, expected);
        assert_eq!(fs::read(&not_a_dir).unwrap(), b"");
        assert_host_unchanged(&host_dir);
    }

    #[test]
    fn copy_config_entries_propagates_a_copy_error_and_cleans_up() {
        let (_scratch, host_dir, temp_root) = config_dir_fixture("copy-loop-copy-error");

        let result = copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::Full,
            &temp_root,
            |path| {
                if path.starts_with(&temp_root) {
                    bail!("sbx cp failed");
                }
                Ok(())
            },
        );

        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("sbx cp failed"), "{err:#}");
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
        assert_host_unchanged(&host_dir);
    }

    #[test]
    fn copy_config_entries_without_a_config_yaml_reports_the_override_missing() {
        let (_scratch, host_dir, temp_root) = config_dir_fixture("copy-loop-no-config");
        fs::remove_file(host_dir.join(CONFIG_FILE_NAME)).unwrap();
        let mut sent = Vec::new();

        let outcome = copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::Full,
            &temp_root,
            |path| {
                sent.push(path.to_path_buf());
                Ok(())
            },
        )
        .unwrap();

        assert!(matches!(outcome, OverrideOutcome::Missing), "{outcome:?}");
        assert_eq!(sent, vec![host_dir.join("mcp.json")]);
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
    }

    #[test]
    fn copy_config_entries_without_an_override_is_not_requested() {
        let (_scratch, host_dir, temp_root) = config_dir_fixture("copy-loop-no-override");
        fs::remove_file(host_dir.join(CONFIG_FILE_NAME)).unwrap();
        let mut sent = Vec::new();

        let outcome = copy_config_entries(&host_dir, None, CopyPolicy::Full, &temp_root, |path| {
            sent.push(path.to_path_buf());
            Ok(())
        })
        .unwrap();

        assert!(
            matches!(outcome, OverrideOutcome::NotRequested),
            "{outcome:?}"
        );
        assert_eq!(sent, vec![host_dir.join("mcp.json")]);
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
    }

    #[test]
    fn an_override_counts_as_missing_until_a_config_yaml_is_sent() {
        let requested = missing_unless_sent(Some("mesh: {}\n"));
        assert!(
            matches!(requested, OverrideOutcome::Missing),
            "{requested:?}"
        );

        let not_requested = missing_unless_sent(None);
        assert!(
            matches!(not_requested, OverrideOutcome::NotRequested),
            "{not_requested:?}"
        );
    }

    #[test]
    fn copy_config_entries_does_not_apply_the_override_over_a_config_yaml_dir() {
        let (_scratch, host_dir, temp_root) = config_dir_fixture("copy-loop-config-dir");
        let host_config = host_dir.join(CONFIG_FILE_NAME);
        fs::remove_file(&host_config).unwrap();
        fs::create_dir(&host_config).unwrap();
        let mut sent = Vec::new();

        let outcome = copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::Full,
            &temp_root,
            |path| {
                sent.push(path.to_path_buf());
                Ok(())
            },
        )
        .unwrap();

        assert!(matches!(outcome, OverrideOutcome::Missing), "{outcome:?}");
        sent.sort();
        let mut expected = vec![host_config, host_dir.join("mcp.json")];
        expected.sort();
        assert_eq!(sent, expected);
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
    }

    /// `config_dir_fixture` plus mesh state and the dirs a worker run box gets, with
    /// two agents, one of them holding session history.
    fn worker_run_fixture(label: &str) -> (ScratchDirGuard, PathBuf, PathBuf) {
        let (scratch, host_dir, temp_root) = config_dir_fixture(label);
        fs::create_dir(host_dir.join("mesh")).unwrap();
        fs::write(host_dir.join("mesh").join("identity"), "key").unwrap();
        for dir in WORKER_RUN_DIRS {
            fs::create_dir(host_dir.join(dir)).unwrap();
        }
        let agents = host_dir.join(AGENTS_DIR_NAME);
        fs::create_dir_all(agents.join("a").join("sessions")).unwrap();
        fs::create_dir_all(agents.join("a").join("notes")).unwrap();
        fs::create_dir(agents.join("b")).unwrap();
        fs::write(agents.join("a").join("sessions").join("s.yaml"), "chat").unwrap();
        fs::write(agents.join("a").join(CONFIG_FILE_NAME), "model: x\n").unwrap();
        fs::write(agents.join("a").join("kb.yaml"), "rag").unwrap();
        fs::write(agents.join("a").join("notes").join("extra.txt"), "note").unwrap();
        fs::write(agents.join("b").join("tools.sh"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            host_dir.join(VAULT_DATA_FILE_NAME),
            agents.join("b").join("vault-link"),
        )
        .unwrap();
        (scratch, host_dir, temp_root)
    }

    /// Every path under `dir`, relative to it, without following symlinks.
    fn tree(dir: &Path) -> Vec<String> {
        fn walk(root: &Path, dir: &Path, out: &mut Vec<String>) {
            for entry in fs::read_dir(dir).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                out.push(
                    path.strip_prefix(root)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/"),
                );
                if entry.file_type().unwrap().is_dir() {
                    walk(root, &path, out);
                }
            }
        }
        let mut out = Vec::new();
        walk(dir, dir, &mut out);
        out.sort();
        out
    }

    const PRUNED_AGENTS: [&str; 7] = [
        "a",
        "a/config.yaml",
        "a/kb.yaml",
        "a/notes",
        "a/notes/extra.txt",
        "b",
        "b/tools.sh",
    ];

    #[test]
    fn copy_config_entries_for_a_worker_run_sends_only_the_allowlist() {
        let (_scratch, host_dir, temp_root) = worker_run_fixture("copy-loop-worker-run");
        let host_agents = tree(&host_dir.join(AGENTS_DIR_NAME));
        let content = "mesh:\n  enabled: false\n";
        let mut sent = Vec::new();

        let outcome = copy_config_entries(
            &host_dir,
            Some(content),
            CopyPolicy::WorkerRun,
            &temp_root,
            |path| {
                assert!(path.starts_with(&temp_root), "{}", path.display());
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                if name == AGENTS_DIR_NAME {
                    assert_eq!(tree(path), PRUNED_AGENTS);
                    assert_eq!(
                        fs::read_to_string(path.join("b").join("tools.sh")).unwrap(),
                        "#!/bin/sh\n"
                    );
                } else if name == CONFIG_FILE_NAME {
                    assert_eq!(fs::read_to_string(path).unwrap(), content);
                } else {
                    assert!(tree(path).is_empty(), "{:?}", tree(path));
                }
                sent.push(name);
                Ok(())
            },
        )
        .unwrap();

        assert!(matches!(outcome, OverrideOutcome::Applied), "{outcome:?}");
        sent.sort();
        let mut expected: Vec<String> = WORKER_RUN_DIRS.iter().map(|d| d.to_string()).collect();
        expected.push(CONFIG_FILE_NAME.to_string());
        expected.sort();
        assert_eq!(sent, expected);
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
        assert_host_unchanged(&host_dir);
        assert_eq!(tree(&host_dir.join(AGENTS_DIR_NAME)), host_agents);
        assert!(host_agents.contains(&"a/sessions/s.yaml".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn copy_config_entries_for_a_worker_run_stages_functions_without_symlinks_or_pruning() {
        let (_scratch, host_dir, temp_root) = worker_run_fixture("copy-loop-worker-run-functions");
        let functions = host_dir.join("functions");
        fs::create_dir_all(functions.join("sessions")).unwrap();
        fs::create_dir_all(functions.join("f").join("sessions")).unwrap();
        fs::write(functions.join("sessions").join("x"), "kept").unwrap();
        fs::write(functions.join("f").join("sessions").join("x"), "kept").unwrap();
        std::os::unix::fs::symlink(
            host_dir.join(VAULT_DATA_FILE_NAME),
            functions.join("vault-link"),
        )
        .unwrap();
        let mut staged_functions = None;

        copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::WorkerRun,
            &temp_root,
            |path| {
                if path.file_name().unwrap() == "functions" {
                    assert!(path.starts_with(&temp_root), "{}", path.display());
                    staged_functions = Some(tree(path));
                }
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(
            staged_functions.unwrap(),
            ["f", "f/sessions", "f/sessions/x", "sessions", "sessions/x"]
        );
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
    }

    #[cfg(unix)]
    #[test]
    fn copy_config_entries_for_a_worker_run_does_not_send_a_symlinked_dir() {
        let (scratch, host_dir, temp_root) = worker_run_fixture("copy-loop-worker-run-skills-link");
        let elsewhere = scratch.path.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::write(elsewhere.join("secret"), "x").unwrap();
        fs::remove_dir(host_dir.join("skills")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, host_dir.join("skills")).unwrap();
        let mut sent = Vec::new();

        copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::WorkerRun,
            &temp_root,
            |path| {
                sent.push(path.file_name().unwrap().to_string_lossy().into_owned());
                Ok(())
            },
        )
        .unwrap();

        sent.sort();
        assert_eq!(
            sent,
            [AGENTS_DIR_NAME, CONFIG_FILE_NAME, "functions", "roles"]
        );
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
    }

    #[test]
    fn copy_config_entries_for_a_worker_run_without_an_override_sends_nothing() {
        let (_scratch, host_dir, temp_root) = worker_run_fixture("copy-loop-worker-run-host");
        let mut sent = Vec::new();

        let result =
            copy_config_entries(&host_dir, None, CopyPolicy::WorkerRun, &temp_root, |path| {
                sent.push(path.to_path_buf());
                Ok(())
            });

        let err = result.unwrap_err();
        assert!(
            format!("{err:#}").contains("needs its rewritten config.yaml"),
            "{err:#}"
        );
        assert!(sent.is_empty(), "{sent:?}");
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
    }

    #[test]
    fn copy_config_entries_for_a_worker_run_never_sends_the_host_config_when_staging_fails() {
        let (scratch, host_dir, _temp_root) = worker_run_fixture("copy-loop-worker-run-fails");
        let not_a_dir = scratch.path.join("not-a-dir");
        fs::write(&not_a_dir, "").unwrap();
        let mut sent = Vec::new();

        let result = copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::WorkerRun,
            &not_a_dir,
            |path| {
                sent.push(path.to_path_buf());
                Ok(())
            },
        );

        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("Failed to create"), "{err:#}");
        assert!(!sent.contains(&host_dir.join(CONFIG_FILE_NAME)), "{sent:?}");
        assert!(sent.is_empty(), "{sent:?}");
        assert_eq!(fs::read(&not_a_dir).unwrap(), b"");
        assert_host_unchanged(&host_dir);
    }

    #[test]
    fn copy_config_entries_for_a_worker_run_without_a_config_yaml_sends_nothing() {
        let (_scratch, host_dir, temp_root) = worker_run_fixture("copy-loop-worker-run-missing");
        fs::remove_file(host_dir.join(CONFIG_FILE_NAME)).unwrap();
        let mut sent = Vec::new();

        let result = copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::WorkerRun,
            &temp_root,
            |path| {
                sent.push(path.to_path_buf());
                Ok(())
            },
        );

        let err = result.unwrap_err();
        assert!(format!("{err:#}").contains("to replace"), "{err:#}");
        assert!(sent.is_empty(), "{sent:?}");
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
    }

    #[test]
    fn copy_config_entries_sends_the_whole_host_agents_dir_by_default() {
        let (_scratch, host_dir, temp_root) = worker_run_fixture("copy-loop-full-agents");
        let mut sent = Vec::new();

        copy_config_entries(
            &host_dir,
            Some("mesh: {}\n"),
            CopyPolicy::Full,
            &temp_root,
            |path| {
                sent.push(path.to_path_buf());
                Ok(())
            },
        )
        .unwrap();

        assert!(sent.contains(&host_dir.join(AGENTS_DIR_NAME)), "{sent:?}");
    }

    #[test]
    fn only_a_full_copy_sends_the_oauth_tokens() {
        assert!(CopyPolicy::Full.copies_oauth_tokens());
        assert!(!CopyPolicy::WorkerRun.copies_oauth_tokens());
    }

    #[test]
    fn a_failed_config_write_removes_the_staging_dir() {
        let (_scratch, _host_dir, temp_root) = copy_fixture("stage-write-fails");
        let dir = temp_root.join("staging");
        fs::create_dir(&dir).unwrap();
        fs::create_dir(dir.join(CONFIG_FILE_NAME)).unwrap();

        let result = stage_config_in(StagedDir(dir), "mesh: {}\n");

        let err = result.err().expect("writing over a directory should fail");
        assert!(format!("{err:#}").contains("Failed to write"), "{err:#}");
        assert!(listing(&temp_root).is_empty(), "{:?}", listing(&temp_root));
    }

    #[test]
    #[serial]
    fn plan_generated_mixin_maps_a_header_placeholder_to_a_proxy_managed_service() {
        let _config = TestConfigDirGuard::new("mcp-plan");
        fs::write(
            paths::mcp_config_file(),
            r#"{"mcpServers": {"notes": {"url": "https://mcp.example.com/sse",
                "headers": {"Authorization": "Bearer {{my_token}}"}}}}"#,
        )
        .unwrap();

        let plan = plan_generated_mixin(None).unwrap().unwrap();

        let service = mcp_credentials::secret_service_id("my_token");
        assert_eq!(service, "my-token");
        assert_eq!(plan.credentials.len(), 1);
        assert!(plan.credentials[0].proxy_managed);
        assert_eq!(plan.credentials[0].service_id, service);
        assert!(
            plan.yaml.contains(&format!("service: {service}")),
            "{}",
            plan.yaml
        );
        assert_eq!(
            plan.secret_names,
            BTreeMap::from([(service, "my_token".to_string())])
        );
    }

    #[test]
    #[serial]
    fn plan_generated_mixin_is_none_without_an_mcp_config() {
        let _config = TestConfigDirGuard::new("mcp-plan-none");
        assert!(plan_generated_mixin(None).unwrap().is_none());
    }

    #[test]
    #[serial]
    fn plan_generated_mixin_is_none_for_an_mcp_config_without_servers() {
        let _config = TestConfigDirGuard::new("mcp-plan-no-servers");
        fs::write(paths::mcp_config_file(), r#"{"mcpServers": {}}"#).unwrap();

        assert!(plan_generated_mixin(None).unwrap().is_none());
    }

    #[test]
    #[serial]
    fn plan_generated_mixin_renders_a_forward_alone_without_mcp_servers() {
        let _config = TestConfigDirGuard::new("mcp-plan-forward-only");
        let forward = MeshForward { port: 4242 };
        let expected =
            mcp_credentials::render_mixin_yaml(&[], &[], &forward.mixin_extras()).unwrap();

        let without_config = plan_generated_mixin(Some(forward)).unwrap().unwrap();
        assert_eq!(without_config.yaml, expected);
        assert!(without_config.credentials.is_empty());
        assert!(without_config.secret_names.is_empty());

        fs::write(paths::mcp_config_file(), r#"{"mcpServers": {}}"#).unwrap();
        let without_servers = plan_generated_mixin(Some(forward)).unwrap().unwrap();
        assert_eq!(without_servers.yaml, expected);
    }

    const HEADER_MCP_CONFIG: &str = r#"{"mcpServers": {"notes": {"url": "https://mcp.example.com/sse",
        "headers": {"Authorization": "Bearer {{my_token}}"}}}}"#;

    #[test]
    #[serial]
    fn plan_generated_mixin_without_a_forward_renders_only_the_mcp_parts() {
        let _config = TestConfigDirGuard::new("mcp-plan-mesh-off");
        fs::write(paths::mcp_config_file(), HEADER_MCP_CONFIG).unwrap();
        let mcp: Value = serde_json::from_str(HEADER_MCP_CONFIG).unwrap();
        let servers = mcp["mcpServers"].as_object().unwrap();
        let credentials = mcp_credentials::collect_credentials(servers, &BTreeSet::new()).unwrap();
        let allow_entries = mcp_credentials::collect_server_allow_entries(servers);
        let expected = mcp_credentials::render_mixin_yaml(
            &credentials,
            &allow_entries,
            &mcp_credentials::MixinExtras::default(),
        )
        .unwrap();

        let off = plan_generated_mixin(MeshSandboxPlan::Off.forward())
            .unwrap()
            .unwrap();

        assert_eq!(off.yaml, expected);
    }

    #[test]
    #[serial]
    fn plan_generated_mixin_adds_the_forward_to_the_mcp_parts() {
        let _config = TestConfigDirGuard::new("mcp-plan-mesh-join");
        fs::write(paths::mcp_config_file(), HEADER_MCP_CONFIG).unwrap();

        let off = plan_generated_mixin(None).unwrap().unwrap();
        let join = plan_generated_mixin(Some(MeshForward { port: 4242 }))
            .unwrap()
            .unwrap();

        assert!(join.yaml.contains("localhost:4242"), "{}", join.yaml);
        assert!(!off.yaml.contains("localhost:4242"), "{}", off.yaml);
        assert_eq!(join.credentials.len(), off.credentials.len());
        assert_eq!(join.secret_names, off.secret_names);
    }

    fn mesh_config(enabled: bool, port: Option<u16>) -> crate::config::MeshConfig {
        crate::config::MeshConfig {
            enabled,
            rnsd: crate::config::mesh_config::MeshRnsd {
                instance: None,
                port,
            },
            ..Default::default()
        }
    }

    fn hash_for(config: &crate::config::MeshConfig) -> String {
        let plan = plan_generated_mixin(mesh::plan(config, false).forward()).unwrap();
        generated_mixin_hash(plan.as_ref().map(|plan| plan.yaml.as_str()))
    }

    #[test]
    #[serial]
    fn the_generated_hash_follows_the_mesh_port_and_switch() {
        let _config = TestConfigDirGuard::new("mixin-hash-mesh");
        fs::write(paths::mcp_config_file(), HEADER_MCP_CONFIG).unwrap();

        let off = hash_for(&mesh_config(false, Some(4242)));
        let on = hash_for(&mesh_config(true, Some(4242)));
        let other_port = hash_for(&mesh_config(true, Some(4243)));

        assert_ne!(off, on);
        assert_ne!(on, other_port);
        assert_eq!(on, hash_for(&mesh_config(true, Some(4242))));
        assert_eq!(off, hash_for(&mesh_config(false, Some(4243))));
    }

    #[test]
    #[serial]
    fn the_generated_hash_without_mcp_config_changes_when_the_mesh_turns_on() {
        let _config = TestConfigDirGuard::new("mixin-hash-mesh-only");

        assert_eq!(
            hash_for(&mesh_config(false, None)),
            generated_mixin_hash(None)
        );
        assert_ne!(
            hash_for(&mesh_config(true, None)),
            generated_mixin_hash(None)
        );
    }

    #[test]
    #[serial]
    fn fresh_and_a_disabled_mesh_launch_like_mcp_only() {
        let _config = TestConfigDirGuard::new("mixin-mesh-off-launch");
        fs::write(paths::mcp_config_file(), HEADER_MCP_CONFIG).unwrap();
        let mcp_only = plan_generated_mixin(None).unwrap().unwrap();
        let enabled = mesh_config(true, Some(4242));

        for plan in [
            launch_mesh_plan(true, || {
                panic!("planned the mesh for {enabled:?} under --fresh")
            }),
            launch_mesh_plan(false, || mesh::plan(&mesh_config(false, Some(4242)), false)),
        ] {
            assert_eq!(plan, MeshSandboxPlan::Off);
            assert_eq!(plan.forward(), None);
            let warnings = mesh::launch_warnings(&plan, "box", false, |_| {
                panic!("probed the host for a mesh that is off")
            });
            assert!(warnings.is_empty(), "{warnings:?}");
            let selected = select_config_override(
                &plan,
                "box",
                Path::new(CONFIG_DIR),
                Path::new("/elsewhere/config.yaml"),
                |_| panic!("read config.yaml for a mesh that is off"),
            );
            assert_eq!(selected, ConfigOverride::Keep);

            let generated = plan_generated_mixin(plan.forward()).unwrap().unwrap();
            assert_eq!(generated.yaml, mcp_only.yaml);
            assert_eq!(
                generated_mixin_hash(Some(&generated.yaml)),
                generated_mixin_hash(Some(&mcp_only.yaml))
            );
        }

        assert_eq!(
            launch_mesh_plan(false, || mesh::plan(&enabled, false)),
            join_plan(4242)
        );
    }

    const CONFIG_DIR: &str = "/home/me/.config/coyote";

    fn select(plan: &MeshSandboxPlan, config_file: &Path, host: Result<&str>) -> ConfigOverride {
        let config_dir = Path::new(CONFIG_DIR);
        let read = |path: &Path| {
            assert_eq!(path, config_dir.join(CONFIG_FILE_NAME));
            host.map(str::to_string)
        };
        select_config_override(plan, "box", config_dir, config_file, read)
    }

    fn in_config_dir() -> PathBuf {
        Path::new(CONFIG_DIR).join(CONFIG_FILE_NAME)
    }

    fn join_plan(port: u16) -> MeshSandboxPlan {
        MeshSandboxPlan::Join(MeshForward { port })
    }

    fn skip_plan() -> MeshSandboxPlan {
        MeshSandboxPlan::Skip {
            reason: mesh::SkipReason::PortZero,
        }
    }

    #[test]
    fn an_off_plan_keeps_the_host_config_without_reading_it() {
        let selected = select_config_override(
            &MeshSandboxPlan::Off,
            "box",
            Path::new(CONFIG_DIR),
            Path::new("/elsewhere/config.yaml"),
            |_| panic!("an Off plan must not read config.yaml"),
        );

        assert_eq!(selected, ConfigOverride::Keep);
        assert_eq!(selected.content(), None);
    }

    #[test]
    fn join_and_skip_rewrite_the_config_dir_copy() {
        let host = "model: openai:gpt-4o\nmesh:\n  enabled: true\n";
        for plan in [join_plan(4242), skip_plan()] {
            let expected = plan.box_config(host).unwrap().unwrap();

            let selected = select(&plan, &in_config_dir(), Ok(host));

            assert_eq!(selected, ConfigOverride::Replace(expected.clone()));
            assert_eq!(selected.content(), Some(expected.as_str()));
        }
    }

    #[test]
    fn a_config_that_already_fits_is_kept() {
        let host = "mesh:\n  enabled: true\n  rnsd:\n    port: 4242\n";

        assert_eq!(
            select(&join_plan(4242), &in_config_dir(), Ok(host)),
            ConfigOverride::Keep
        );
    }

    #[test]
    fn a_config_file_elsewhere_gets_no_override_and_a_warning() {
        let elsewhere = Path::new("/elsewhere/config.yaml");
        for plan in [join_plan(4242), skip_plan()] {
            let selected =
                select_config_override(&plan, "box", Path::new(CONFIG_DIR), elsewhere, |_| {
                    panic!("the config dir copy is not rewritten for a config file elsewhere")
                });

            assert_eq!(
                selected,
                ConfigOverride::Unavailable(mesh::config_file_elsewhere_warning(
                    "box",
                    Path::new(CONFIG_DIR),
                    &plan
                ))
            );
            assert_eq!(selected.content(), None);
        }
    }

    #[test]
    fn an_unparseable_config_gets_no_override_and_the_fallback_warning() {
        let selected = select(&join_plan(4242), &in_config_dir(), Ok("mesh: [unclosed\n"));

        let ConfigOverride::Unavailable(warning) = &selected else {
            panic!("expected a fallback warning, got {selected:?}");
        };
        assert!(
            warning.starts_with("Warning: could not write the mesh port"),
            "{warning}"
        );
        assert!(warning.contains("Failed to parse config.yaml"), "{warning}");
        assert_eq!(selected.content(), None);
    }

    #[test]
    fn an_unreadable_config_gets_no_override_and_the_fallback_warning() {
        let selected = select(
            &skip_plan(),
            &in_config_dir(),
            Err(anyhow!("permission denied")),
        );

        let ConfigOverride::Unavailable(warning) = &selected else {
            panic!("expected a fallback warning, got {selected:?}");
        };
        assert!(warning.contains("(permission denied)"), "{warning}");
        assert!(warning.contains("mesh.enabled: false"), "{warning}");
    }

    #[test]
    fn post_copy_warns_when_the_override_could_not_be_staged() {
        let plan = join_plan(4242);
        let outcome = OverrideOutcome::Failed(anyhow!("disk full"));

        let warning = post_copy_warning("box", Path::new(CONFIG_DIR), &plan, &outcome);

        let expected = mesh::override_failed_warning("box", &plan, &anyhow!("disk full"));
        assert_eq!(warning, Some(expected));
    }

    #[test]
    fn post_copy_warns_when_a_requested_override_found_no_config_yaml() {
        let plan = skip_plan();

        let warning = post_copy_warning(
            "box",
            Path::new(CONFIG_DIR),
            &plan,
            &OverrideOutcome::Missing,
        );

        assert_eq!(
            warning,
            Some(mesh::no_config_yaml_warning(
                "box",
                Path::new(CONFIG_DIR),
                &plan
            ))
        );
    }

    #[test]
    fn post_copy_is_silent_when_the_override_applied_or_none_was_requested() {
        let config_dir = Path::new(CONFIG_DIR);
        let plan = join_plan(4242);

        assert_eq!(
            post_copy_warning("box", config_dir, &plan, &OverrideOutcome::Applied),
            None
        );
        for plan in [MeshSandboxPlan::Off, plan] {
            assert_eq!(
                post_copy_warning("box", config_dir, &plan, &OverrideOutcome::NotRequested),
                None
            );
        }
    }

    #[test]
    fn rag_driver_hosts_strips_port_from_bare_host() {
        let data = rag_with(&[("host", "qdrant.example.com:6333"), ("collection", "docs")]);

        assert_eq!(rag_driver_hosts(&data), vec!["qdrant.example.com"]);
    }

    #[test]
    fn rag_driver_hosts_scrapes_urls_and_bare_url_key() {
        let data = rag_with(&[
            ("url", "https://qdrant.example.com:6333"),
            ("proxy", "endpoint http://edge.example.com/v1"),
        ]);

        assert_eq!(
            rag_driver_hosts(&data),
            vec!["edge.example.com", "qdrant.example.com"]
        );
    }

    #[test]
    fn rag_driver_hosts_ignores_placeholders_and_non_host_values() {
        let data = rag_with(&[
            ("host", "{{QDRANT_HOST}}"),
            ("api_key", "{{QDRANT_KEY}}"),
            ("collection", "docs"),
        ]);

        assert!(rag_driver_hosts(&data).is_empty());
    }

    #[test]
    fn bare_host_accepts_host_and_host_port_only() {
        assert_eq!(
            bare_host("qdrant.example.com"),
            Some("qdrant.example.com".to_string())
        );
        assert_eq!(bare_host("localhost:6333"), Some("localhost".to_string()));
        assert_eq!(bare_host("127.0.0.1:6333"), Some("127.0.0.1".to_string()));
        assert_eq!(bare_host("https://a.example.com"), None);
        assert_eq!(bare_host("{{HOST}}"), None);
        assert_eq!(bare_host("host/path"), None);
        assert_eq!(bare_host("two words"), None);
        assert_eq!(bare_host("::1"), None);
        assert_eq!(bare_host("[::1]:6333"), None);
        assert_eq!(bare_host(""), None);
    }

    #[test]
    fn generated_mixin_hash_distinguishes_content_and_absence() {
        assert_eq!(
            generated_mixin_hash(Some("kind: mixin\n")),
            generated_mixin_hash(Some("kind: mixin\n"))
        );
        assert_eq!(generated_mixin_hash(None), generated_mixin_hash(Some("")));
        assert_ne!(
            generated_mixin_hash(None),
            generated_mixin_hash(Some("kind: mixin\n"))
        );
    }

    #[test]
    fn sanitize_name_lowercases() {
        assert_eq!(sanitize_name("Foo"), "foo");
    }

    #[test]
    fn sanitize_name_replaces_non_alphanumeric() {
        assert_eq!(sanitize_name("hello world!"), "hello-world");
    }

    #[test]
    fn sanitize_name_collapses_dash_runs() {
        assert_eq!(sanitize_name("a___b"), "a-b");
    }

    #[test]
    fn sanitize_name_trims_dashes() {
        assert_eq!(sanitize_name("---hi---"), "hi");
    }

    #[test]
    fn sanitize_name_handles_mixed_input() {
        assert_eq!(sanitize_name("My Project (v2)"), "my-project-v2");
    }

    #[test]
    fn sanitize_name_all_invalid_yields_empty() {
        assert_eq!(sanitize_name("///"), "");
    }

    #[test]
    fn resolve_name_uses_explicit_arg() {
        let n = resolve_name(Some("explicit-name".to_string())).unwrap();
        assert_eq!(n, "explicit-name");
    }

    #[test]
    fn resolve_name_sanitizes_explicit_arg() {
        let n = resolve_name(Some("My Sandbox!".to_string())).unwrap();
        assert_eq!(n, "my-sandbox");
    }

    #[test]
    fn resolve_name_rejects_empty_after_sanitize() {
        let err = resolve_name(Some("///".to_string()));
        assert!(err.is_err());
    }

    #[test]
    fn resolve_name_falls_back_to_cwd_when_none() {
        let n = resolve_name(None).unwrap();
        assert!(!n.is_empty());
        assert!(n.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'));
    }

    #[test]
    fn resolve_name_refuses_an_explicit_name_that_sanitizes_to_nothing() {
        let err = resolve_name(Some("___".to_string())).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Sandbox name '___' sanitizes to an empty string"
        );
    }

    #[test]
    fn compute_kit_hash_is_deterministic() {
        let h1 = compute_kit_hash().unwrap();
        let h2 = compute_kit_hash().unwrap();

        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 64);
    }

    #[test]
    fn every_embedded_kit_entry_lives_under_the_base_kit_dir() {
        let prefix = format!("{}/", crate::config::BASE_KIT_HANDLE);
        let entries: Vec<String> = EmbeddedKit::iter().map(|e| e.to_string()).collect();
        assert!(!entries.is_empty());
        for entry in &entries {
            assert!(
                entry.starts_with(&prefix),
                "{entry} would be extracted outside the dir a hash change clears"
            );
        }
    }

    fn embedded(entry: &str) -> Vec<u8> {
        EmbeddedKit::get(entry).unwrap().data.into_owned()
    }

    #[test]
    #[serial]
    fn extract_embedded_kit_writes_base_kit_under_sbx_kits() {
        let cache = CacheDirGuard::new("extract");
        let kit_dir = extract_embedded_kit().unwrap();

        assert_eq!(kit_dir, paths::base_kit_dir());
        assert_eq!(kit_dir, cache.root.join("sbx-kits").join("coyote"));
        assert_eq!(
            fs::read(kit_dir.join("coyote.yaml")).unwrap(),
            embedded("coyote/coyote.yaml")
        );
        assert_eq!(
            fs::read(kit_dir.join("coyote.dockerfile")).unwrap(),
            embedded("coyote/coyote.dockerfile")
        );
        let hash_file = cache.root.join("sbx-kits").join("coyote.sha256");
        assert_eq!(hash_file, paths::base_kit_hash_file());
        assert_eq!(
            fs::read_to_string(hash_file).unwrap(),
            compute_kit_hash().unwrap()
        );
    }

    #[test]
    #[serial]
    fn extract_embedded_kit_skips_rewrite_on_hash_match() {
        let _cache = CacheDirGuard::new("hash-match");
        let kit_dir = extract_embedded_kit().unwrap();
        let dockerfile = kit_dir.join("coyote.dockerfile");
        fs::write(&dockerfile, "FROM scratch\n").unwrap();

        assert_eq!(extract_embedded_kit().unwrap(), kit_dir);
        assert_eq!(fs::read_to_string(&dockerfile).unwrap(), "FROM scratch\n");
    }

    #[test]
    #[serial]
    fn extract_embedded_kit_rewrites_when_kit_dir_is_missing_despite_hash_match() {
        let _cache = CacheDirGuard::new("missing-dir");
        let kit_dir = extract_embedded_kit().unwrap();
        fs::remove_dir_all(&kit_dir).unwrap();
        assert_eq!(
            fs::read_to_string(paths::base_kit_hash_file()).unwrap(),
            compute_kit_hash().unwrap()
        );

        assert_eq!(extract_embedded_kit().unwrap(), kit_dir);
        assert_eq!(
            fs::read(kit_dir.join("coyote.dockerfile")).unwrap(),
            embedded("coyote/coyote.dockerfile")
        );
    }

    #[test]
    #[serial]
    fn extract_embedded_kit_replaces_only_base_kit_dir_on_hash_mismatch() {
        let cache = CacheDirGuard::new("hash-mismatch");
        let kit_dir = extract_embedded_kit().unwrap();
        let root = cache.root.join("sbx-kits");
        let dockerfile = kit_dir.join("coyote.dockerfile");
        let junk = kit_dir.join("junk");
        let other = root.join("other").join("x");
        let created = root.join("created").join("m");

        fs::write(&dockerfile, "FROM scratch\n").unwrap();
        fs::write(&junk, b"stale").unwrap();
        fs::write(paths::base_kit_hash_file(), "stale").unwrap();
        for (path, bytes) in [(&other, b"other".as_slice()), (&created, b"created")] {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }

        assert_eq!(extract_embedded_kit().unwrap(), kit_dir);
        assert_eq!(
            fs::read(&dockerfile).unwrap(),
            embedded("coyote/coyote.dockerfile")
        );
        assert_eq!(
            fs::read(kit_dir.join("coyote.yaml")).unwrap(),
            embedded("coyote/coyote.yaml")
        );
        assert_eq!(
            fs::read_to_string(paths::base_kit_hash_file()).unwrap(),
            compute_kit_hash().unwrap()
        );
        assert!(!junk.exists());
        assert_eq!(fs::read(&other).unwrap(), b"other");
        assert_eq!(fs::read(&created).unwrap(), b"created");
    }

    #[test]
    #[serial]
    fn extract_embedded_kit_replaces_a_corrupted_yaml_despite_hash_match() {
        let _cache = CacheDirGuard::new("corrupt-yaml");
        let kit_dir = extract_embedded_kit().unwrap();
        let yaml = kit_dir.join("coyote.yaml");
        let dockerfile = kit_dir.join("coyote.dockerfile");
        fs::write(&yaml, b"not: [a kit").unwrap();
        fs::write(&dockerfile, "FROM scratch\n").unwrap();
        assert_eq!(
            fs::read_to_string(paths::base_kit_hash_file()).unwrap(),
            compute_kit_hash().unwrap()
        );

        assert_eq!(extract_embedded_kit().unwrap(), kit_dir);
        assert_eq!(fs::read(&yaml).unwrap(), embedded("coyote/coyote.yaml"));
        assert_eq!(
            fs::read(&dockerfile).unwrap(),
            embedded("coyote/coyote.dockerfile")
        );
    }

    #[test]
    #[serial]
    fn extract_embedded_kit_restores_a_deleted_dockerfile_despite_hash_match() {
        let _cache = CacheDirGuard::new("deleted-dockerfile");
        let kit_dir = extract_embedded_kit().unwrap();
        let dockerfile = kit_dir.join("coyote.dockerfile");
        fs::remove_file(&dockerfile).unwrap();
        assert_eq!(
            fs::read_to_string(paths::base_kit_hash_file()).unwrap(),
            compute_kit_hash().unwrap()
        );

        assert_eq!(extract_embedded_kit().unwrap(), kit_dir);
        assert_eq!(
            fs::read(&dockerfile).unwrap(),
            embedded("coyote/coyote.dockerfile")
        );
    }

    #[test]
    #[serial]
    fn extract_embedded_kit_replaces_a_regular_file_at_the_kit_dir_path() {
        let _cache = CacheDirGuard::new("file-at-kit-dir");
        let kit_dir = paths::base_kit_dir();
        fs::create_dir_all(kit_dir.parent().unwrap()).unwrap();
        fs::write(&kit_dir, b"in the way").unwrap();
        assert!(kit_dir.is_file());

        assert_eq!(extract_embedded_kit().unwrap(), kit_dir);
        assert!(kit_dir.is_dir());
        assert_eq!(
            fs::read(kit_dir.join("coyote.yaml")).unwrap(),
            embedded("coyote/coyote.yaml")
        );
        assert_eq!(
            fs::read(kit_dir.join("coyote.dockerfile")).unwrap(),
            embedded("coyote/coyote.dockerfile")
        );
    }

    #[test]
    fn embedded_kit_carries_no_dotfiles() {
        let dotfiles: Vec<String> = EmbeddedKit::iter()
            .map(|entry| entry.to_string())
            .filter(|entry| {
                Path::new(entry)
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with('.'))
            })
            .collect();
        assert!(dotfiles.is_empty(), "{dotfiles:?}");
    }

    fn discovered(dir: &Path, handle: &str, label: &str) -> DiscoveredKit {
        DiscoveredKit {
            dir: dir.to_path_buf(),
            handle: handle.to_string(),
            label: label.to_string(),
            summary: KitSummary::default(),
            doc: serde_yaml::Value::Mapping(serde_yaml::Mapping::new()),
        }
    }

    #[test]
    #[serial]
    fn build_create_args_emits_base_kit_positionally_before_mixins() {
        let _cache = CacheDirGuard::new("args-order");
        let base = paths::base_kit_dir();
        let dir_a = env::temp_dir().join("coyote-kit-a");
        let dir_b = env::temp_dir().join("coyote-kit-b");
        let kits = vec![
            discovered(&dir_a, "user", "config"),
            discovered(&dir_b, "sql", "functions"),
        ];

        let args = build_create_args("my-box", &base, &kits, None, Path::new(".")).unwrap();

        assert_eq!(
            args,
            vec![
                "create".to_string(),
                "--name".to_string(),
                "my-box".to_string(),
                base.display().to_string(),
                "--kit".to_string(),
                dir_a.display().to_string(),
                "--kit".to_string(),
                dir_b.display().to_string(),
                ".".to_string(),
            ]
        );
        assert!(!args.iter().any(|a| a == crate::config::BASE_KIT_HANDLE));
    }

    #[test]
    #[serial]
    fn build_create_args_with_no_mixins_omits_mixin_kits() {
        let _cache = CacheDirGuard::new("args-none");
        let base = paths::base_kit_dir();

        let args = build_create_args("box", &base, &[], None, Path::new(".")).unwrap();

        assert_eq!(
            args,
            vec![
                "create".to_string(),
                "--name".to_string(),
                "box".to_string(),
                base.display().to_string(),
                ".".to_string(),
            ]
        );
        assert!(!args.iter().any(|a| a == "--kit"));
    }

    #[test]
    #[serial]
    fn build_create_args_appends_credentials_kit_after_mixins() {
        let _cache = CacheDirGuard::new("args-credentials");
        let base = paths::base_kit_dir();
        let credentials_kit = paths::generated_kit_dir(MCP_MIXIN_NAME);

        let args =
            build_create_args("box", &base, &[], Some(&credentials_kit), Path::new(".")).unwrap();

        assert_eq!(
            args,
            vec![
                "create".to_string(),
                "--name".to_string(),
                "box".to_string(),
                base.display().to_string(),
                "--kit".to_string(),
                credentials_kit.display().to_string(),
                ".".to_string(),
            ]
        );
    }

    #[test]
    #[serial]
    fn build_create_args_orders_base_kit_then_mixins_then_credentials_kit() {
        let _cache = CacheDirGuard::new("args-full");
        let base = paths::base_kit_dir();
        let credentials_kit = paths::generated_kit_dir(MCP_MIXIN_NAME);
        let dir = env::temp_dir().join("coyote-kit-user");
        let kits = vec![discovered(&dir, "user", "config")];

        let args =
            build_create_args("box", &base, &kits, Some(&credentials_kit), Path::new(".")).unwrap();

        assert_eq!(
            args,
            vec![
                "create".to_string(),
                "--name".to_string(),
                "box".to_string(),
                base.display().to_string(),
                "--kit".to_string(),
                dir.display().to_string(),
                "--kit".to_string(),
                credentials_kit.display().to_string(),
                ".".to_string(),
            ]
        );
        assert!(!args.iter().any(|a| a == crate::config::BASE_KIT_HANDLE));
    }

    #[test]
    fn build_create_args_ends_with_the_workspace() {
        let base = env::temp_dir().join("coyote-kit-base");
        let workspace = env::temp_dir().join("coyote-workspace");

        let args = build_create_args("box", &base, &[], None, &workspace).unwrap();

        assert_eq!(args.last(), Some(&workspace.display().to_string()));
        assert!(!args.iter().any(|a| a == "."), "{args:?}");
    }

    #[test]
    fn run_args_names_the_sandbox_and_nothing_else() {
        assert_eq!(run_args("n"), vec!["run", "--name", "n"]);
    }

    fn os_args(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    fn split(args: &[&str]) -> Result<Option<SandboxInvocation>> {
        split_sandbox_args(&os_args(args))
    }

    #[test]
    fn split_sandbox_args_is_none_without_the_sandbox_flag() {
        assert_eq!(split(&[]).unwrap(), None);
        assert_eq!(split(&["--agent", "x", "hello"]).unwrap(), None);
        assert_eq!(split(&["--sandbox-name", "box"]).unwrap(), None);
        assert_eq!(split(&["--mcp-add", "s", "--", "--sandbox"]).unwrap(), None);
    }

    #[test]
    fn split_sandbox_args_bare_flag_forwards_nothing() {
        assert_eq!(
            split(&["--sandbox"]).unwrap(),
            Some(SandboxInvocation {
                name: None,
                fresh: false,
                forwarded: Vec::new(),
            })
        );
    }

    #[test]
    fn split_sandbox_args_reads_the_name_in_both_forms() {
        let separate = split(&["--sandbox", "--sandbox-name", "box"])
            .unwrap()
            .unwrap();
        assert_eq!(separate.name.as_deref(), Some("box"));
        assert!(separate.forwarded.is_empty());

        let joined = split(&["--sandbox-name=box", "--sandbox"])
            .unwrap()
            .unwrap();
        assert_eq!(joined.name.as_deref(), Some("box"));
        assert!(joined.forwarded.is_empty());
    }

    #[test]
    fn split_sandbox_args_refuses_a_missing_name_value() {
        let err = split(&["--sandbox", "--sandbox-name"]).unwrap_err();
        assert_eq!(err.to_string(), "--sandbox-name requires a value");
        assert!(split(&["--sandbox", "--sandbox-name", "--", "x"]).is_err());
    }

    #[test]
    fn split_sandbox_args_refuses_an_empty_or_flag_like_name_value() {
        for args in [
            &["--sandbox", "--sandbox-name="][..],
            &["--sandbox", "--sandbox-name", ""],
            &["--sandbox", "--sandbox-name", "  "],
            &["--sandbox", "--sandbox-name=\t"],
        ] {
            let err = split(args).unwrap_err();
            assert_eq!(
                err.to_string(),
                "--sandbox-name requires a value",
                "{args:?}"
            );
        }
        for (args, got) in [
            (
                &["--sandbox", "--sandbox-name", "--headless", "hi"][..],
                "--headless",
            ),
            (&["--sandbox", "--sandbox-name", "-m"], "-m"),
            (&["--sandbox", "--sandbox-name=--headless"], "--headless"),
            (&["--sandbox", "--sandbox-name=-m"], "-m"),
        ] {
            let err = split(args).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("--sandbox-name requires a value (got '{got}', which looks like a flag)"),
                "{args:?}"
            );
        }
    }

    #[test]
    fn split_sandbox_args_refuses_a_repeated_name() {
        for args in [
            &["--sandbox", "--sandbox-name", "a", "--sandbox-name", "b"][..],
            &["--sandbox", "--sandbox-name=a", "--sandbox-name=a"],
        ] {
            let err = split(args).unwrap_err();
            assert_eq!(
                err.to_string(),
                "--sandbox-name given more than once",
                "{args:?}"
            );
        }
    }

    #[test]
    fn split_sandbox_args_refuses_a_value_on_the_fresh_flag() {
        for args in [
            &["--sandbox", "--fresh="][..],
            &["--sandbox", "--fresh=yes"],
        ] {
            let err = split(args).unwrap_err();
            assert_eq!(err.to_string(), "--fresh takes no value", "{args:?}");
        }
        let after_separator = split(&["--sandbox", "--", "--fresh=yes"]).unwrap().unwrap();
        assert_eq!(after_separator.forwarded, os_args(&["--", "--fresh=yes"]));
    }

    #[test]
    fn split_sandbox_args_refuses_a_value_on_the_sandbox_flag() {
        let err = split(&["--sandbox", "--sandbox=box"]).unwrap_err();
        assert!(err.to_string().contains("--sandbox-name <NAME>"), "{err}");

        let err = split(&["--sandbox=box", "--info"]).unwrap_err();
        assert!(err.to_string().contains("--sandbox-name <NAME>"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn split_sandbox_args_matches_host_tokens_with_non_utf8_values() {
        use std::os::unix::ffi::OsStringExt;
        let with_bytes = |prefix: &str| {
            let mut bytes = prefix.as_bytes().to_vec();
            bytes.push(0xff);
            OsString::from_vec(bytes)
        };

        let err = split_sandbox_args(&[with_bytes("--sandbox=")]).unwrap_err();
        assert!(err.to_string().contains("--sandbox-name <NAME>"), "{err}");

        let err =
            split_sandbox_args(&["--sandbox".into(), with_bytes("--sandbox-name=")]).unwrap_err();
        assert_eq!(err.to_string(), "--sandbox-name must be valid UTF-8");
    }

    #[test]
    fn split_sandbox_args_forwards_memory_migrate() {
        let invocation = split(&["--sandbox", "--memory-migrate", "all"])
            .unwrap()
            .unwrap();
        assert_eq!(invocation.forwarded, os_args(&["--memory-migrate", "all"]));
    }

    #[test]
    fn split_sandbox_args_consumes_fresh() {
        let invocation = split(&["--fresh", "--sandbox", "-a", "x"])
            .unwrap()
            .unwrap();
        assert!(invocation.fresh);
        assert_eq!(invocation.forwarded, os_args(&["-a", "x"]));
    }

    #[test]
    fn split_sandbox_args_forwards_everything_else_in_order() {
        let invocation = split(&[
            "--agent",
            "sisyphus",
            "--sandbox",
            "--info",
            "--sandbox-name",
            "box",
            "--install",
            "x/y",
            "do x",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(invocation.name.as_deref(), Some("box"));
        assert_eq!(
            invocation.forwarded,
            os_args(&["--agent", "sisyphus", "--info", "--install", "x/y", "do x"])
        );
    }

    #[test]
    fn split_sandbox_args_leaves_everything_after_the_separator_untouched() {
        let invocation = split(&[
            "--sandbox",
            "--mcp-add",
            "s",
            "--",
            "--sandbox",
            "--fresh",
            "--sandbox-name=n",
            "--",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(invocation.name, None);
        assert!(!invocation.fresh);
        assert_eq!(
            invocation.forwarded,
            os_args(&[
                "--mcp-add",
                "s",
                "--",
                "--sandbox",
                "--fresh",
                "--sandbox-name=n",
                "--"
            ])
        );
    }

    #[test]
    fn is_interactive_needs_both_terminals_and_no_headless_flag() {
        let prompt = os_args(&["--agent", "x", "hi"]);
        assert!(is_interactive(true, true, &[]));
        assert!(is_interactive(true, true, &prompt));
        assert!(!is_interactive(false, true, &prompt));
        assert!(!is_interactive(true, false, &prompt));
        assert!(!is_interactive(true, true, &os_args(&["--headless", "hi"])));
        assert!(!is_interactive(true, true, &os_args(&["--acp-server"])));
        assert!(is_interactive(
            true,
            true,
            &os_args(&["--mcp-add", "s", "--", "srv", "--headless"])
        ));
    }

    #[test]
    fn forwarding_run_args_appends_forwarded_args_after_a_separator() {
        assert_eq!(forwarding_run_args("n", &[]), vec!["run", "--name", "n"]);
        assert_eq!(
            forwarding_run_args("box", &os_args(&["--agent", "sisyphus", "do x"])),
            vec!["run", "--name", "box", "--", "--agent", "sisyphus", "do x"]
        );
    }

    #[test]
    fn setup_children_keep_a_terminal_but_never_take_piped_stdin() {
        assert_eq!(setup_stdin_mode(true), StdinMode::Inherit);
        assert_eq!(setup_stdin_mode(false), StdinMode::Null);
    }

    #[test]
    fn the_inner_exec_takes_piped_stdin_but_never_the_terminal() {
        assert_eq!(exec_stdin_mode(true), StdinMode::Null);
        assert_eq!(exec_stdin_mode(false), StdinMode::Inherit);
    }

    #[test]
    fn launch_log_line_counts_forwarded_args_without_their_contents() {
        let forwarded = os_args(&["--agent", "x", "SENTINEL-PROMPT-TOKEN"]);
        let line = launch_log_line("exec", "box", forwarded.len());
        assert_eq!(
            line,
            "sbx exec in sandbox 'box' with 3 forwarded argument(s)"
        );
        assert!(!line.contains("SENTINEL-PROMPT-TOKEN"));
    }

    #[cfg(unix)]
    fn current_handler(signal: libc::c_int) -> libc::sighandler_t {
        // SAFETY: an all-zero sigaction is a valid value.
        let mut current: libc::sigaction = unsafe { std::mem::zeroed() };
        // SAFETY: a null new action only reads the disposition into `current`.
        let rc = unsafe { libc::sigaction(signal, std::ptr::null(), &mut current) };
        assert_eq!(rc, 0);
        current.sa_sigaction
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn signal_ignore_guard_ignores_and_then_restores_sigint_and_sigquit() {
        let signals = [libc::SIGINT, libc::SIGQUIT];
        let before = signals.map(current_handler);
        let guard = SignalIgnoreGuard::new();
        assert_eq!(signals.map(current_handler), [libc::SIG_IGN; 2]);
        drop(guard);
        assert_eq!(signals.map(current_handler), before);
    }

    #[test]
    fn exec_args_attaches_piped_stdin_and_runs_coyote_in_the_working_directory() {
        let cwd = Path::new("/work/project");
        assert_eq!(
            exec_args("n", cwd, false, &[]),
            vec!["exec", "-i", "-w", "/work/project", "n", "coyote"]
        );
        assert_eq!(
            exec_args("n", cwd, false, &os_args(&["--headless", "say hi"])),
            vec![
                "exec",
                "-i",
                "-w",
                "/work/project",
                "n",
                "coyote",
                "--headless",
                "say hi"
            ]
        );
    }

    #[test]
    fn exec_args_leaves_stdin_detached_when_it_is_a_terminal() {
        assert_eq!(
            exec_args(
                "n",
                Path::new("/work/project"),
                true,
                &os_args(&["--headless", "say hi"])
            ),
            vec![
                "exec",
                "-w",
                "/work/project",
                "n",
                "coyote",
                "--headless",
                "say hi"
            ]
        );
    }

    #[test]
    fn setup_command_runs_sbx_with_the_given_args() {
        let command = setup_command(["cp", "src", "box:/dest/"]);

        assert_eq!(command.get_program(), SBX_BINARY);
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            vec!["cp", "src", "box:/dest/"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn logical_cwd_keeps_a_pwd_that_reaches_the_cwd_through_a_symlink() {
        let root = env::temp_dir().join(format!("coyote-logical-cwd-{}", std::process::id()));
        let real = root.join("real");
        let link = root.join("link");
        fs::create_dir_all(&real).unwrap();
        let _ = fs::remove_file(&link);
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let current = real.canonicalize().unwrap();

        assert_eq!(logical_cwd(Some(link.as_os_str()), &current), link);
        assert_eq!(logical_cwd(Some(root.as_os_str()), &current), current);

        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn logical_cwd_ignores_a_missing_relative_or_stale_pwd() {
        let current = env::current_dir().unwrap();
        assert_eq!(logical_cwd(None, &current), current);
        assert_eq!(logical_cwd(Some(OsStr::new(".")), &current), current);
        let stale = current.join("coyote-no-such-dir");
        assert_eq!(logical_cwd(Some(stale.as_os_str()), &current), current);
    }

    #[cfg(unix)]
    #[test]
    fn exit_code_passes_codes_through_and_maps_signals_to_128_plus_n() {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(exit_code(ExitStatus::from_raw(7 << 8)), 7);
        assert_eq!(exit_code(ExitStatus::from_raw(9)), 137);
    }

    #[test]
    fn name_from_basename_sanitizes_the_directory_name() {
        assert_eq!(
            name_from_basename("My Project_v2").unwrap(),
            "my-project-v2"
        );
    }

    #[test]
    fn name_from_basename_points_at_the_name_flag_when_nothing_survives() {
        let err = name_from_basename("___").unwrap_err();
        assert!(err.to_string().contains("--sandbox-name <NAME>"), "{err}");
    }

    #[test]
    fn parse_sbx_version_reads_both_output_shapes() {
        assert_eq!(
            parse_sbx_version("sbx version: v0.46.0 991967d"),
            Some((0, 46, 0))
        );
        assert_eq!(
            parse_sbx_version("sbx version v0.49.1 c5b19951af121b439800029695f88bf1139a0b0b"),
            Some((0, 49, 1))
        );
        assert_eq!(parse_sbx_version("sbx version: v0.48.0"), Some((0, 48, 0)));
    }

    #[test]
    fn parse_sbx_version_rejects_text_without_a_version_token() {
        assert_eq!(parse_sbx_version("garbage"), None);
        assert_eq!(parse_sbx_version(""), None);
        assert_eq!(parse_sbx_version("v1.2"), None);
        assert_eq!(parse_sbx_version("v1.2.3.4"), None);
        assert_eq!(parse_sbx_version("sbx version v1.0.0-rc1 abc"), None);
    }

    #[test]
    fn check_sbx_version_refuses_an_old_release_with_the_upgrade_hint() {
        let err = check_sbx_version(Some((0, 44, 9))).unwrap_err();
        assert_eq!(
            err.to_string(),
            "sbx v0.44.9 is too old: Coyote's sandbox kits use the v3 kit format, which needs \
             sbx v0.45.0 or newer (https://docs.docker.com/ai/sandboxes/get-started/)"
        );
    }

    #[test]
    fn check_sbx_version_accepts_the_minimum_and_newer() {
        check_sbx_version(Some(MIN_SBX_VERSION)).unwrap();
        check_sbx_version(Some((1, 0, 0))).unwrap();
    }

    #[test]
    fn check_sbx_version_warns_and_proceeds_when_the_version_is_unknown() {
        install_log_collector();

        check_sbx_version(None).unwrap();

        let messages = warn_snapshot();
        assert!(
            messages
                .iter()
                .any(|msg| msg == "Could not determine the sbx version; proceeding"),
            "missing version warning in: {messages:?}"
        );
    }

    #[test]
    fn provider_to_sbx_service_maps_gemini_family_to_gemini() {
        assert_eq!(provider_to_sbx_service("gemini", None), "gemini");
        assert_eq!(provider_to_sbx_service("vertexai", None), "gemini");
    }

    #[test]
    fn provider_to_sbx_service_maps_known_providers() {
        assert_eq!(provider_to_sbx_service("claude", None), "anthropic");
        assert_eq!(provider_to_sbx_service("openai", None), "openai");
    }
}
