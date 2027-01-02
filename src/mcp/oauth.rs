use crate::client::oauth::{
    OAuthProvider, OAuthTokens, TokenRequestFormat, load_oauth_tokens, refresh_oauth_token,
    run_oauth_flow, token_response_keys,
};
use crate::config::paths;
use crate::events::Origin;
use crate::mcp::McpOAuthConfig;
use crate::prompt::{
    NO_HUMAN_FOR_OAUTH, PromptAction, PromptAnswer, PromptRequest, Prompter, Reach, ask,
    require_human,
};
use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::sandbox::mcp_credentials::mcp_oauth_env_var;
use crate::utils::AbortSignal;
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use log::{debug, warn};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::env;
use std::fmt;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};
use tokio::sync;
use url::Url;

const REFRESH_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const REFRESH_FAILURE_BACKOFF: Duration = Duration::from_secs(60);

/// The CLI flag sbx's credential command invokes on the host, as spelled in
/// the sandbox token command. It must match the clap field's flag name; the
/// cli parse test pins the two together.
pub(crate) const MCP_OAUTH_TOKEN_FLAG: &str = "--mcp-oauth-token";

/// How long the host token command keeps a token valid beyond the moment it
/// prints it. Must stay above `SBX_MCP_OAUTH_REFRESH`, or sbx could serve a
/// cached token that has already expired.
const MCP_OAUTH_MIN_VALIDITY: Duration = Duration::from_secs(600);

/// How long sbx caches the token command's output (its `--refresh` option).
const SBX_MCP_OAUTH_REFRESH: Duration = Duration::from_secs(300);

/// `SBX_MCP_OAUTH_REFRESH` in sbx's duration syntax, for argv and hints.
pub(crate) fn sbx_mcp_oauth_refresh_arg() -> String {
    let secs = SBX_MCP_OAUTH_REFRESH.as_secs();
    if secs.is_multiple_of(60) {
        format!("{}m", secs / 60)
    } else {
        format!("{secs}s")
    }
}

#[derive(Debug, Deserialize)]
struct ProtectedResourceMetadata {
    #[serde(default)]
    resource: Option<String>,
    #[serde(default)]
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct OAuthServerMetadata {
    authorization_endpoint: String,
    token_endpoint: String,
    #[serde(default)]
    scopes_supported: Vec<String>,
    registration_endpoint: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct McpRegistration {
    client_id: String,
    #[serde(default)]
    redirect_uri: Option<String>,
    #[serde(default)]
    token_url: Option<String>,
    #[serde(default)]
    resource: Option<String>,
}

struct DiscoveredOAuth {
    metadata: OAuthServerMetadata,
    resource: Option<String>,
}

struct McpOAuthProvider {
    client_id: String,
    authorize_url: String,
    token_url: String,
    scopes: String,
    fixed_redirect: String,
    resource: String,
}

impl OAuthProvider for McpOAuthProvider {
    fn provider_name(&self) -> &str {
        "MCP"
    }

    fn client_id(&self) -> &str {
        &self.client_id
    }

    fn authorize_url(&self) -> &str {
        &self.authorize_url
    }

    fn token_url(&self) -> &str {
        &self.token_url
    }

    fn redirect_uri(&self) -> &str {
        ""
    }

    fn scopes(&self) -> String {
        self.scopes.clone()
    }

    fn token_request_format(&self) -> TokenRequestFormat {
        TokenRequestFormat::FormUrlEncoded
    }

    fn uses_localhost_redirect(&self) -> bool {
        false
    }

    fn fixed_redirect_uri(&self) -> Option<String> {
        Some(self.fixed_redirect.clone())
    }

    fn extra_authorize_params(&self) -> Vec<(&str, &str)> {
        vec![("resource", self.resource.as_str())]
    }

    fn extra_token_params(&self) -> Vec<(&str, &str)> {
        vec![("resource", self.resource.as_str())]
    }
}

pub(crate) fn host_sign_in_hint(server: &str) -> String {
    format!(
        "Run `coyote --auth-mcp {server}` on your host; running sandboxes pick up the new token automatically."
    )
}

pub(crate) fn sandbox_not_signed_in_hint(server: &str) -> String {
    format!(
        "No OAuth token for MCP server '{server}' in this sandbox. Sign in on your host with `coyote --auth-mcp {server}`, then re-create this sandbox (`sbx rm <name>` and relaunch)."
    )
}

pub(crate) fn mcp_sign_in_disabled_in_sandbox(server: &str) -> String {
    format!(
        "MCP sign-in is disabled in sandbox mode. {}",
        host_sign_in_hint(server)
    )
}

pub async fn run_mcp_oauth_flow(
    server_name: &str,
    server_url: &str,
    oauth: Option<&McpOAuthConfig>,
    prompter: &dyn Prompter,
    origin: &Origin,
    abort: &AbortSignal,
) -> Result<()> {
    // sbx serves sandboxes the host's token, so a token minted in here would
    // never reach them.
    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        bail!("{}", mcp_sign_in_disabled_in_sandbox(server_name));
    }
    // Checked before discovery so a headless run never reaches the point
    // where a prompter's placeholder answer could be persisted as a client_id.
    // This is a deliberate gate ahead of the prompter rather than a routed
    // refusal: the bail is the contract the flow's callers pin, and no
    // request is ever made (see
    // `run_mcp_oauth_flow_bails_without_a_human_before_discovery_or_the_prompter`).
    // A run with a human but no terminal for the client-id question gets
    // the shared non-interactive refusal, also before any network.
    if prompter.reach() == Reach::Headless {
        bail!("{NO_HUMAN_FOR_OAUTH}");
    }
    require_human(
        prompter,
        format_args!("sign in to '{server_name}' with OAuth"),
        ".",
    )?;
    let token_key =
        mcp_token_key(server_name).ok_or_else(|| invalid_mcp_server_name(server_name))?;
    let discovered = discover_oauth_metadata(server_url).await?;
    let metadata = discovered.metadata;
    let resource = resolve_resource(discovered.resource, server_url)?;

    let configured_client_id = oauth.and_then(|o| o.client_id.as_deref());
    let callback_port = oauth.and_then(|o| o.callback_port);
    let host = oauth
        .and_then(|o| o.redirect_host.as_deref())
        .unwrap_or("127.0.0.1");

    // Reuse a cached dynamic registration together with the exact redirect
    // URI it was registered with (AWS et al. match redirect URIs exactly).
    // Only when no client_id is configured explicitly.
    let cached_reuse: Option<(String, String)> = if configured_client_id.is_none() {
        load_registration(server_name).and_then(|reg| {
            let redirect = reg.redirect_uri?;
            let port = cached_redirect_port(&redirect, host, callback_port)?;
            // The registered port must still be free for our callback listener.
            TcpListener::bind(format!("127.0.0.1:{port}")).ok()?;
            Some((reg.client_id, redirect))
        })
    } else {
        None
    };

    let (client_id, redirect_uri) = if let Some((client_id, redirect_uri)) = cached_reuse {
        // Re-save so registrations cached before token_url/resource were
        // persisted gain them, enabling token refresh next time.
        if let Err(e) = save_registration(
            server_name,
            &client_id,
            &redirect_uri,
            &metadata.token_endpoint,
            &resource,
        ) {
            debug!("Failed to update cached MCP registration for '{server_name}': {e}");
        }
        (client_id, redirect_uri)
    } else {
        let bind_addr = format!("127.0.0.1:{}", callback_port.unwrap_or(0));
        let listener = TcpListener::bind(&bind_addr)?;
        let port = listener.local_addr()?.port();
        drop(listener);
        let redirect_uri = format!("http://{host}:{port}/callback");

        let client_id = if let Some(id) = configured_client_id {
            id.to_string()
        } else if let Some(reg_endpoint) = &metadata.registration_endpoint {
            match register_client(reg_endpoint, &redirect_uri).await {
                Ok(id) => id,
                Err(e) => {
                    warn!("Dynamic client registration failed: {e}. Falling back to manual entry.");
                    ask_client_id(prompter, server_name, origin)?
                }
            }
        } else {
            ask_client_id(prompter, server_name, origin)?
        };
        // Persist regardless of how the client_id was obtained (DCR, config,
        // or manual entry) so refresh_mcp_token can run the refresh_token
        // grant later without interactive re-auth.
        if let Err(e) = save_registration(
            server_name,
            &client_id,
            &redirect_uri,
            &metadata.token_endpoint,
            &resource,
        ) {
            debug!("Failed to cache MCP registration for '{server_name}': {e}");
        }
        (client_id, redirect_uri)
    };

    let provider = McpOAuthProvider {
        client_id,
        authorize_url: metadata.authorization_endpoint,
        token_url: metadata.token_endpoint,
        scopes: metadata.scopes_supported.join(" "),
        fixed_redirect: redirect_uri,
        resource,
    };

    run_oauth_flow(&provider, &token_key, prompter, origin, abort).await
}

fn ask_client_id(prompter: &dyn Prompter, server_name: &str, origin: &Origin) -> Result<String> {
    // Refused before any widget exists, with the flow's own message rather
    // than the prompter's typed refusal, so a headless run reads the same
    // error whichever step it stops at; `ask_client_id_bails_without_a_human_before_asking`
    // pins that no request reaches the prompter. A run with a human but no
    // terminal to answer on gets the shared non-interactive refusal.
    if prompter.reach() == Reach::Headless {
        bail!("{NO_HUMAN_FOR_OAUTH}");
    }
    require_human(
        prompter,
        format_args!("sign in to '{server_name}' with OAuth"),
        ".",
    )?;
    let req = PromptRequest {
        sensitive: true,
        ..PromptRequest::new(
            PromptAction::Input,
            "Enter the OAuth client ID for this MCP server:",
            origin.clone(),
        )
    };
    ask(prompter, req)
        .and_then(PromptAnswer::into_text)
        .context("Failed to read client ID")
}

#[derive(PartialEq, Eq)]
pub enum McpTokenStatus {
    Token(String),
    NotAuthenticated,
    RefreshFailed,
}

impl fmt::Debug for McpTokenStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Token(_) => f.write_str("Token(<redacted>)"),
            Self::NotAuthenticated => f.write_str("NotAuthenticated"),
            Self::RefreshFailed => f.write_str("RefreshFailed"),
        }
    }
}

impl McpTokenStatus {
    pub fn into_token(self) -> Option<String> {
        match self {
            Self::Token(token) => Some(token),
            Self::NotAuthenticated | Self::RefreshFailed => None,
        }
    }
}

pub async fn load_or_refresh_mcp_token(server_name: &str) -> McpTokenStatus {
    load_or_refresh_inner(server_name, None, 0).await.0
}

fn duration_secs(duration: Duration) -> i64 {
    i64::try_from(duration.as_secs()).unwrap_or(i64::MAX)
}

#[derive(PartialEq, Eq)]
pub(crate) enum ProxyTokenStatus {
    Fresh(String),
    /// The refresh failed, but the stored token outlives sbx's cache window.
    Stale(String),
    Unavailable(McpTokenStatus),
}

impl fmt::Debug for ProxyTokenStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Fresh(_) => f.write_str("Fresh(<redacted>)"),
            Self::Stale(_) => f.write_str("Stale(<redacted>)"),
            Self::Unavailable(status) => write!(f, "Unavailable({status:?})"),
        }
    }
}

/// The token the host token command prints for sbx, which caches it for
/// `SBX_MCP_OAUTH_REFRESH`. Refreshes at most once.
pub(crate) async fn mcp_token_for_proxy(server_name: &str) -> ProxyTokenStatus {
    let (status, unrefreshed) =
        load_or_refresh_inner(server_name, None, duration_secs(MCP_OAUTH_MIN_VALIDITY)).await;
    match status {
        McpTokenStatus::Token(token) => ProxyTokenStatus::Fresh(token),
        McpTokenStatus::RefreshFailed => unrefreshed
            .filter(|tokens| valid_for(tokens, duration_secs(SBX_MCP_OAUTH_REFRESH)))
            .map_or(
                ProxyTokenStatus::Unavailable(McpTokenStatus::RefreshFailed),
                |tokens| ProxyTokenStatus::Stale(tokens.access_token),
            ),
        status @ McpTokenStatus::NotAuthenticated => ProxyTokenStatus::Unavailable(status),
    }
}

/// Re-acquires a token after the server rejected the current one mid-session
/// (HTTP 401). The rejection proves the stored token is bad regardless of its
/// expiry timestamp, so the unexpired fast-paths only short-circuit when the
/// stored token DIFFERS from `rejected_token` (a concurrent caller genuinely
/// refreshed while we waited); an unexpired copy of the rejected token is
/// refreshed anyway. The failure backoff and per-server single-flight lock
/// still apply.
pub async fn force_refresh_mcp_token(server_name: &str, rejected_token: &str) -> Option<String> {
    load_or_refresh_inner(server_name, Some(rejected_token), 0)
        .await
        .0
        .into_token()
}

/// A stored token with less than `min_validity_secs` left is refreshed first.
/// When the refresh fails, the stored tokens it was attempted on come back
/// too, so a caller can judge that same copy without re-reading the file.
async fn load_or_refresh_inner(
    server_name: &str,
    rejected_token: Option<&str>,
    min_validity_secs: i64,
) -> (McpTokenStatus, Option<OAuthTokens>) {
    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        return (sandbox_mcp_token(server_name, rejected_token), None);
    }
    let Some(key) = mcp_token_key(server_name) else {
        return (McpTokenStatus::NotAuthenticated, None);
    };
    let Some(tokens) = load_oauth_tokens(&key) else {
        return (McpTokenStatus::NotAuthenticated, None);
    };
    if rejected_token.is_none() && valid_for(&tokens, min_validity_secs) {
        return (McpTokenStatus::Token(tokens.access_token), None);
    }

    if in_refresh_failure_backoff(server_name) {
        debug!("Skipping token refresh for MCP server '{server_name}': recent attempt failed");
        return (McpTokenStatus::RefreshFailed, Some(tokens));
    }

    let lock = refresh_lock(server_name);
    let _guard = lock.lock().await;

    // A concurrent caller may have refreshed while we waited for the lock. An
    // unexpired token is only trusted if it differs from the rejected one:
    // the server already proved that exact token bad.
    let Some(tokens) = load_oauth_tokens(&key) else {
        return (McpTokenStatus::NotAuthenticated, None);
    };
    if valid_for(&tokens, min_validity_secs)
        && rejected_token.is_none_or(|rejected| rejected != tokens.access_token)
    {
        return (McpTokenStatus::Token(tokens.access_token), None);
    }

    if in_refresh_failure_backoff(server_name) {
        debug!("Skipping token refresh for MCP server '{server_name}': recent attempt failed");
        return (McpTokenStatus::RefreshFailed, Some(tokens));
    }

    match refresh_mcp_token(server_name, &key, &tokens).await {
        Ok(access_token) => (McpTokenStatus::Token(access_token), None),
        Err(e) => {
            note_refresh_failure(server_name);
            warn!(
                "Failed to refresh OAuth token for MCP server '{server_name}'. \
                 Run `.mcp auth {server_name}` to re-authenticate."
            );
            debug!(
                "Token refresh error for MCP server '{server_name}': {}",
                redact_refresh_error(&e)
            );
            (McpTokenStatus::RefreshFailed, Some(tokens))
        }
    }
}

/// In-box tokens arrive through the environment and are refreshed on the
/// host, so a rejected token cannot be replaced from here.
fn sandbox_mcp_token(server: &str, rejected: Option<&str>) -> McpTokenStatus {
    if rejected.is_some() {
        return McpTokenStatus::RefreshFailed;
    }
    match env::var(mcp_oauth_env_var(server)) {
        Ok(token) if !token.is_empty() => McpTokenStatus::Token(token),
        _ => McpTokenStatus::NotAuthenticated,
    }
}

fn valid_for(tokens: &OAuthTokens, min_validity_secs: i64) -> bool {
    Utc::now().timestamp().saturating_add(min_validity_secs) < tokens.expires_at
}

async fn refresh_mcp_token(server_name: &str, key: &str, tokens: &OAuthTokens) -> Result<String> {
    if tokens.refresh_token.is_none() {
        return Err(anyhow!("no refresh token stored"));
    }

    let reg =
        load_registration(server_name).ok_or_else(|| anyhow!("no cached client registration"))?;
    let token_url = reg.token_url.ok_or_else(|| {
        anyhow!("cached registration has no token URL (saved by an older version)")
    })?;
    let resource = reg.resource.ok_or_else(|| {
        anyhow!("cached registration has no resource (saved by an older version)")
    })?;

    let provider = McpOAuthProvider {
        client_id: reg.client_id,
        authorize_url: String::new(),
        token_url,
        scopes: String::new(),
        fixed_redirect: String::new(),
        resource,
    };

    let client = Client::builder().timeout(REFRESH_HTTP_TIMEOUT).build()?;
    let refreshed = refresh_oauth_token(&client, &provider, key, tokens).await?;
    Ok(refreshed.access_token)
}

fn refresh_lock(server_name: &str) -> Arc<sync::Mutex<()>> {
    static LOCKS: OnceLock<parking_lot::Mutex<HashMap<String, Arc<sync::Mutex<()>>>>> =
        OnceLock::new();
    LOCKS
        .get_or_init(Default::default)
        .lock()
        .entry(server_name.to_string())
        .or_default()
        .clone()
}

fn refresh_failures() -> &'static parking_lot::Mutex<HashMap<String, Instant>> {
    static FAILURES: OnceLock<parking_lot::Mutex<HashMap<String, Instant>>> = OnceLock::new();
    FAILURES.get_or_init(Default::default)
}

fn note_refresh_failure(server_name: &str) {
    refresh_failures()
        .lock()
        .insert(server_name.to_string(), Instant::now());
}

fn in_refresh_failure_backoff(server_name: &str) -> bool {
    refresh_failures()
        .lock()
        .get(server_name)
        .is_some_and(|failed_at| failed_at.elapsed() < REFRESH_FAILURE_BACKOFF)
}

/// Refresh errors may embed the token endpoint's JSON response, which can
/// contain live tokens; strip everything from the first `{` before logging.
fn redact_refresh_error(e: &anyhow::Error) -> String {
    let msg = e.to_string();
    match msg.find('{') {
        Some(idx) => format!("{}<response body redacted>", &msg[..idx]),
        None => msg,
    }
}

fn mcp_token_key(server_name: &str) -> Option<String> {
    is_safe_mcp_server_name(server_name).then(|| format!("mcp_{server_name}"))
}

/// The name becomes part of a token file path, so it must not escape the
/// token directory.
pub(crate) fn is_safe_mcp_server_name(name: &str) -> bool {
    !name.contains(['/', '\\']) && !name.contains("..")
}

fn mcp_registration_file(server_name: &str) -> Option<PathBuf> {
    is_safe_mcp_server_name(server_name)
        .then(|| paths::oauth_tokens_dir().join(format!("mcp_{server_name}_registration.json")))
}

fn invalid_mcp_server_name(name: &str) -> anyhow::Error {
    anyhow!("Invalid MCP server name '{name}': it must not contain '/', '\\' or '..'")
}

/// True for every file this module writes into `paths::oauth_tokens_dir()`:
/// the token file (`paths::token_file` of `mcp_token_key`) and the
/// registration file.
pub(crate) fn is_mcp_oauth_file(file_name: &str) -> bool {
    file_name.starts_with("mcp_")
        && (file_name.ends_with("_oauth_tokens.json") || file_name.ends_with("_registration.json"))
}

/// True when a parseable token file exists for `server_name`, whatever its expiry.
pub(crate) fn has_stored_mcp_token(server_name: &str) -> bool {
    mcp_token_key(server_name)
        .and_then(|key| load_oauth_tokens(&key))
        .is_some()
}

/// The token saved for `server_name`, read from disk as is: never
/// refreshed, so reading it never reaches the network.
pub(crate) fn saved_mcp_token(server_name: &str) -> Option<OAuthTokens> {
    mcp_token_key(server_name).and_then(|key| load_oauth_tokens(&key))
}

fn load_registration(server_name: &str) -> Option<McpRegistration> {
    let content = fs::read_to_string(mcp_registration_file(server_name)?).ok()?;
    serde_json::from_str(&content).ok()
}

fn save_registration(
    server_name: &str,
    client_id: &str,
    redirect_uri: &str,
    token_url: &str,
    resource: &str,
) -> Result<()> {
    let path =
        mcp_registration_file(server_name).ok_or_else(|| invalid_mcp_server_name(server_name))?;
    fs::create_dir_all(paths::oauth_tokens_dir())?;

    let reg = McpRegistration {
        client_id: client_id.to_string(),
        redirect_uri: Some(redirect_uri.to_string()),
        token_url: Some(token_url.to_string()),
        resource: Some(resource.to_string()),
    };

    fs::write(path, serde_json::to_string_pretty(&reg)?)?;

    Ok(())
}

/// Returns the port of a cached registered redirect URI if it is still
/// compatible with the current configuration: same redirect host, and, when
/// a callback port is pinned in config, the same port. Servers like AWS
/// match redirect URIs exactly, so a cached registration is only reusable
/// with the identical redirect URI it was registered with.
fn cached_redirect_port(
    cached_redirect: &str,
    host: &str,
    pinned_port: Option<u16>,
) -> Option<u16> {
    let url = Url::parse(cached_redirect).ok()?;
    if url.host_str() != Some(host) {
        return None;
    }
    let port = url.port()?;
    if pinned_port.is_some_and(|p| p != port) {
        return None;
    }
    Some(port)
}

async fn register_client(endpoint: &str, redirect_uri: &str) -> Result<String> {
    let body = serde_json::json!({
        "client_name": "Coyote",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none"
    });

    let response: serde_json::Value = Client::new()
        .post(endpoint)
        .json(&body)
        .send()
        .await
        .context("Failed to reach registration endpoint")?
        .json()
        .await
        .context("Failed to parse registration response")?;

    response["client_id"]
        .as_str()
        .ok_or_else(|| {
            anyhow!(
                "Missing client_id in registration response (keys: {})",
                token_response_keys(&response)
            )
        })
        .map(|s| s.to_string())
}

/// Derives the canonical resource URI for an MCP server per RFC 8707 @ 2 and
/// the MCP spec: the configured server URL with query and fragment stripped.
fn canonical_resource(server_url: &str) -> Result<String> {
    let mut url =
        Url::parse(server_url).with_context(|| format!("Invalid MCP server URL: {server_url}"))?;
    url.set_query(None);
    url.set_fragment(None);

    let s = url.to_string();
    Ok(match url.path() {
        "/" => s.trim_end_matches('/').to_string(),
        _ => s,
    })
}

/// Resolves the RFC 8707 resource indicator: prefers the value advertised in
/// the protected resource metadata, but only after validating it identifies
/// the server we are connecting to (RFC 9728 @ 3.3); same scheme/host/port
/// as the configured server URL. Falls back to the canonical server URL on
/// mismatch, empty value, or absence.
fn resolve_resource(advertised: Option<String>, server_url: &str) -> Result<String> {
    let canonical = canonical_resource(server_url)?;
    let Some(advertised) = advertised.filter(|r| !r.is_empty()) else {
        return Ok(canonical);
    };
    match (Url::parse(&advertised), Url::parse(server_url)) {
        (Ok(a), Ok(s)) if a.origin() == s.origin() => Ok(advertised),
        _ => {
            warn!(
                "Ignoring protected resource metadata resource '{advertised}': \
                 it does not match the MCP server origin. Using '{canonical}' instead."
            );
            Ok(canonical)
        }
    }
}

async fn discover_oauth_metadata(server_url: &str) -> Result<DiscoveredOAuth> {
    let client = Client::new();
    let mut tried: Vec<String> = Vec::new();

    // RFC 9728 @ 5.1: an unauthenticated request should yield a 401 whose
    // WWW-Authenticate challenge advertises the protected resource metadata URL.
    let mut pr_urls = Vec::new();
    if let Some(url) = probe_resource_metadata_url(&client, server_url).await {
        pr_urls.push(url);
    }

    // RFC 9728 @ 3.1: path-aware well-known URL, then root as legacy fallback.
    pr_urls.extend(well_known_urls(server_url, "oauth-protected-resource")?);
    pr_urls.dedup();

    for pr_url in &pr_urls {
        tried.push(pr_url.clone());
        let Ok(resp) = client.get(pr_url).send().await else {
            continue;
        };
        if !resp.status().is_success() {
            continue;
        }
        let Ok(pr) = resp.json::<ProtectedResourceMetadata>().await else {
            continue;
        };
        let Some(issuer) = pr.authorization_servers.first() else {
            continue;
        };
        // RFC 8414 @ 3.1: for issuers with a path component the well-known
        // segment is inserted BEFORE the path (with the legacy appended form
        // and root as fallbacks).
        for as_url in well_known_urls(issuer, "oauth-authorization-server")? {
            tried.push(as_url.clone());
            if let Ok(resp) = client.get(&as_url).send().await
                && resp.status().is_success()
                && let Ok(mut meta) = resp.json::<OAuthServerMetadata>().await
            {
                // Some auth servers (e.g. GitHub) omit scopes_supported from
                // their metadata; fall back to the resource's advertised scopes.
                if meta.scopes_supported.is_empty() {
                    meta.scopes_supported = pr.scopes_supported.clone();
                }
                return Ok(DiscoveredOAuth {
                    metadata: meta,
                    resource: pr.resource.clone(),
                });
            }
        }
    }

    // Last resort: the MCP server itself may host authorization server metadata.
    for as_url in well_known_urls(server_url, "oauth-authorization-server")? {
        tried.push(as_url.clone());
        if let Ok(resp) = client.get(&as_url).send().await
            && resp.status().is_success()
        {
            return resp
                .json::<OAuthServerMetadata>()
                .await
                .with_context(|| format!("Failed to parse OAuth metadata from {as_url}"))
                .map(|metadata| DiscoveredOAuth {
                    metadata,
                    resource: None,
                });
        }
    }

    Err(anyhow!(
        "Could not discover OAuth metadata for '{server_url}'.\n\
         Tried:\n  {}\n\
         Ensure the server supports MCP OAuth discovery, or consult its documentation.",
        tried.join("\n  ")
    ))
}

/// Probes the MCP server with an unauthenticated request and extracts the
/// `resource_metadata` URL from the 401 `WWW-Authenticate` challenge (RFC 9728 @ 5.1).
async fn probe_resource_metadata_url(client: &Client, server_url: &str) -> Option<String> {
    let resp = client.get(server_url).send().await.ok()?;
    let header = resp.headers().get(reqwest::header::WWW_AUTHENTICATE)?;

    parse_resource_metadata(header.to_str().ok()?)
}

/// Extracts the `resource_metadata` parameter value from a `WWW-Authenticate`
/// challenge, e.g. `Bearer error="...", resource_metadata="https://..."`.
fn parse_resource_metadata(challenge: &str) -> Option<String> {
    let (_, rest) = challenge.split_once("resource_metadata=")?;
    let rest = rest.trim_start();
    let value = if let Some(stripped) = rest.strip_prefix('"') {
        stripped.split('"').next()?
    } else {
        rest.split([',', ' ']).next()?
    };

    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

/// Builds candidate well-known metadata URLs for `url`, ordered by spec preference:
/// 1. Path-aware (RFC 8414 @ 3.1 / RFC 9728 @ 3.1): `{origin}/.well-known/{suffix}{path}`
/// 2. Legacy appended form: `{url}/.well-known/{suffix}`
/// 3. Root: `{origin}/.well-known/{suffix}`
///
/// URLs without a path component yield only the root form.
fn well_known_urls(url: &str, suffix: &str) -> Result<Vec<String>> {
    let parsed = Url::parse(url).with_context(|| format!("Invalid URL: {url}"))?;
    let origin = extract_base_url(url)?;
    let path = parsed.path().trim_end_matches('/');

    let mut urls = Vec::new();
    if !path.is_empty() && path != "/" {
        urls.push(format!("{origin}/.well-known/{suffix}{path}"));
        urls.push(format!("{origin}{path}/.well-known/{suffix}"));
    }
    urls.push(format!("{origin}/.well-known/{suffix}"));

    Ok(urls)
}

fn extract_base_url(url: &str) -> Result<String> {
    let parsed = Url::parse(url).with_context(|| format!("Invalid URL: {url}"))?;
    let scheme = parsed.scheme();
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("No host in URL: {url}"))?;
    let port = parsed.port().map(|p| format!(":{p}")).unwrap_or_default();

    Ok(format!("{scheme}://{host}{port}"))
}

#[cfg(test)]
pub(crate) mod test_support {
    use crate::utils::get_env_name;
    use std::{env, ffi::OsString, fs, path::PathBuf};

    pub(crate) fn with_temp_cache<F: FnOnce()>(f: F) {
        struct Restore {
            key: String,
            prev: Option<OsString>,
            root: PathBuf,
        }
        impl Drop for Restore {
            fn drop(&mut self) {
                unsafe {
                    match self.prev.take() {
                        Some(v) => env::set_var(&self.key, v),
                        None => env::remove_var(&self.key),
                    }
                }
                let _ = fs::remove_dir_all(&self.root);
            }
        }

        let unique = crate::testing::unique_dir_suffix();
        let root = env::temp_dir().join(format!("coyote-mcp-oauth-test-{unique}"));
        fs::create_dir_all(&root).unwrap();
        let env_key = get_env_name("cache_dir");
        let prev = env::var_os(&env_key);
        unsafe {
            env::set_var(&env_key, &root);
        }
        let _restore = Restore {
            key: env_key,
            prev,
            root,
        };
        f();
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::with_temp_cache;
    use super::*;
    use crate::config::conflict::prompt_script;
    use crate::events::{Event, RecordingSink};
    use crate::prompt::{ScriptedPrompter, prompt_events};
    use crate::testing::{AtomicFlagGuard, EnvVarGuard};
    use crate::utils::{HEADLESS, create_abort_signal};
    use serial_test::serial;
    use std::fs;

    #[test]
    fn extract_base_url_strips_path_and_query() {
        let result = extract_base_url("https://mcp.notion.com/mcp?foo=bar").unwrap();

        assert_eq!(result, "https://mcp.notion.com");
    }

    #[test]
    #[serial]
    fn ask_client_id_round_trips_an_input_prompt() {
        let _tty = prompt_script::install(&[]);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Text("cid-7q".to_string())]);
        let origin = Origin {
            agent_id: Some("client-id-origin-x7x".to_string()),
            depth: 1,
            node: None,
        };

        let client_id = ask_client_id(&prompter, "srv-7q", &origin).unwrap();

        assert_eq!(client_id, "cid-7q");
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, PromptAction::Input);
        assert_eq!(requests[0].origin, origin);
        assert_eq!(
            requests[0].question,
            "Enter the OAuth client ID for this MCP server:"
        );
    }

    #[test]
    #[serial]
    fn ask_client_id_never_publishes_the_client_id() {
        let _tty = prompt_script::install(&[]);
        let sink = RecordingSink::install();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Text("cid-6w3z".to_string())]);

        let client_id = ask_client_id(&prompter, "srv-6w3z", &Origin::detached()).unwrap();

        assert_eq!(client_id, "cid-6w3z");
        let events = sink.drain();
        let (requested, answered) = prompt_events(
            events.clone(),
            "Enter the OAuth client ID for this MCP server:",
        );
        assert_eq!(requested.len(), 1, "{requested:?}");
        assert!(
            matches!(answered.as_slice(), [Event::PromptAnswered { answer, .. }] if answer == "<redacted>"),
            "{answered:?}"
        );
        let published = format!("{events:?}");
        assert!(!published.contains("cid-6w3z"), "{published}");
    }

    #[test]
    #[serial]
    fn ask_client_id_wraps_a_cancel_in_its_context() {
        let _tty = prompt_script::install(&[]);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);

        let err = ask_client_id(&prompter, "srv-7q", &Origin::detached()).unwrap_err();

        assert_eq!(err.to_string(), "Failed to read client ID");
        assert_eq!(
            err.root_cause().to_string(),
            "Operation was canceled by the user"
        );
    }

    #[test]
    #[serial]
    fn ask_client_id_bails_without_a_human_before_asking() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, true);
        let prompter = ScriptedPrompter::refusing();

        let err = ask_client_id(&prompter, "srv-7q", &Origin::detached()).unwrap_err();

        assert_eq!(err.to_string(), NO_HUMAN_FOR_OAUTH);
        assert!(prompter.requests().is_empty());
    }

    #[test]
    #[serial]
    fn ask_client_id_refuses_without_a_terminal_before_asking() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _no_tty = prompt_script::install_non_interactive();
        let prompter = ScriptedPrompter::refusing();

        let err = ask_client_id(&prompter, "srv-7q", &Origin::detached()).unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to sign in to 'srv-7q' with OAuth non-interactively. Re-run in a terminal."
        );
        assert!(prompter.requests().is_empty());
    }

    /// The bogus server URL would surface as a connection error if the
    /// gate ran after discovery.
    #[tokio::test]
    #[serial]
    async fn run_mcp_oauth_flow_bails_without_a_human_before_discovery_or_the_prompter() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let _headless = AtomicFlagGuard::set(&HEADLESS, true);
        let prompter = ScriptedPrompter::refusing();

        let err = run_mcp_oauth_flow(
            "srv-hl-4k",
            "http://127.0.0.1:9",
            None,
            &prompter,
            &Origin::detached(),
            &create_abort_signal(),
        )
        .await
        .unwrap_err();

        assert_eq!(err.to_string(), NO_HUMAN_FOR_OAUTH);
        assert!(prompter.requests().is_empty());
    }

    /// A human with no terminal is refused before discovery as well: the
    /// bogus server URL would surface as a connection error otherwise.
    #[tokio::test]
    #[serial]
    async fn run_mcp_oauth_flow_refuses_without_a_terminal_before_discovery_or_the_prompter() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _no_tty = crate::config::conflict::prompt_script::install_non_interactive();
        let prompter = ScriptedPrompter::refusing();

        let err = run_mcp_oauth_flow(
            "srv-tty-6m",
            "http://127.0.0.1:9",
            None,
            &prompter,
            &Origin::detached(),
            &create_abort_signal(),
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to sign in to 'srv-tty-6m' with OAuth non-interactively. Re-run in a terminal."
        );
        assert!(prompter.requests().is_empty());
    }

    /// Headless is set too, so the sandbox text proves the refusal runs ahead
    /// of the headless gate; the refusing prompter panics if it is reached.
    #[tokio::test]
    #[serial]
    async fn run_mcp_oauth_flow_refuses_inside_a_sandbox_before_the_prompter() {
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let _headless = AtomicFlagGuard::set(&HEADLESS, true);
        let prompter = ScriptedPrompter::refusing();

        let err = run_mcp_oauth_flow(
            "srv-sbx-3p",
            "http://127.0.0.1:9",
            None,
            &prompter,
            &Origin::detached(),
            &create_abort_signal(),
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            mcp_sign_in_disabled_in_sandbox("srv-sbx-3p")
        );
        assert_eq!(
            err.to_string(),
            "MCP sign-in is disabled in sandbox mode. Run `coyote --auth-mcp srv-sbx-3p` on your \
             host; running sandboxes pick up the new token automatically."
        );
        assert!(prompter.requests().is_empty());
    }

    #[test]
    fn sbx_refresh_window_stays_below_the_min_validity_and_renders_in_minutes() {
        assert!(MCP_OAUTH_MIN_VALIDITY > SBX_MCP_OAUTH_REFRESH);
        assert_eq!(sbx_mcp_oauth_refresh_arg(), "5m");
    }

    #[test]
    fn is_mcp_oauth_file_matches_only_mcp_token_and_registration_files() {
        assert!(is_mcp_oauth_file("mcp_x_oauth_tokens.json"));
        assert!(is_mcp_oauth_file("mcp_x_registration.json"));
        assert!(!is_mcp_oauth_file("claude_oauth_tokens.json"));
        assert!(!is_mcp_oauth_file("openai_oauth_tokens.json.bak"));
    }

    #[test]
    #[serial]
    fn is_mcp_oauth_file_matches_the_names_this_module_writes() {
        with_temp_cache(|| {
            let token = paths::token_file(&mcp_token_key("srv-names").unwrap());
            let registration = mcp_registration_file("srv-names").unwrap();

            for path in [token, registration] {
                let name = path.file_name().unwrap().to_str().unwrap();
                assert!(is_mcp_oauth_file(name), "{name}");
            }
        });
    }

    #[test]
    fn mcp_server_names_that_could_escape_the_token_dir_are_unsafe() {
        for name in ["notion", "kong-prod", "a.b", "srv_1"] {
            assert!(is_safe_mcp_server_name(name), "{name}");
        }
        for name in ["a..b", "..", "x/y", "/abs", "x\\y"] {
            assert!(!is_safe_mcp_server_name(name), "{name}");
        }
    }

    #[test]
    #[serial]
    fn unsafe_mcp_server_names_have_no_token_or_registration_path() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            for name in ["a..b", "x/y", "a\\b"] {
                assert_eq!(mcp_token_key(name), None, "{name}");
                assert_eq!(mcp_registration_file(name), None, "{name}");
                assert!(!has_stored_mcp_token(name), "{name}");
                assert!(load_registration(name).is_none(), "{name}");
                assert!(
                    save_registration(name, "c", "r", "t", "res").is_err(),
                    "{name}"
                );
                assert_eq!(
                    rt.block_on(load_or_refresh_mcp_token(name)),
                    McpTokenStatus::NotAuthenticated,
                    "{name}"
                );
            }
        });
    }

    #[test]
    #[serial]
    fn has_stored_mcp_token_needs_a_parseable_token_file() {
        with_temp_cache(|| {
            assert!(!has_stored_mcp_token("stored-tok"));

            fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
            fs::write(paths::token_file("mcp_stored-tok"), "{not json").unwrap();
            assert!(!has_stored_mcp_token("stored-tok"));

            fs::write(
                paths::token_file("mcp_stored-tok"),
                r#"{"access_token":"tok","expires_at":0}"#,
            )
            .unwrap();
            assert!(has_stored_mcp_token("stored-tok"));
        });
    }

    fn write_token_expiring_in(server_name: &str, secs: i64) {
        fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
        let expires_at = Utc::now().timestamp() + secs;
        fs::write(
            paths::token_file(&mcp_token_key(server_name).unwrap()),
            format!(r#"{{"access_token":"tok-{server_name}","expires_at":{expires_at}}}"#),
        )
        .unwrap();
    }

    /// No refresh token is stored, so any refresh attempt would fail: getting
    /// the token back proves none was made.
    #[test]
    #[serial]
    fn valid_for_returns_a_token_with_enough_time_left_without_refreshing() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            write_token_expiring_in("valid-for-ample", 3600);

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (status, _) = rt.block_on(load_or_refresh_inner("valid-for-ample", None, 600));

            assert_eq!(
                status,
                McpTokenStatus::Token("tok-valid-for-ample".to_string())
            );
        });
    }

    #[test]
    #[serial]
    fn valid_for_refreshes_a_token_expiring_inside_the_window() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            write_token_expiring_in("valid-for-short", 300);

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (status, _) = rt.block_on(load_or_refresh_inner("valid-for-short", None, 600));
            let plain = rt.block_on(load_or_refresh_mcp_token("valid-for-short"));

            assert_eq!(status, McpTokenStatus::RefreshFailed);
            assert_eq!(
                plain,
                McpTokenStatus::Token("tok-valid-for-short".to_string()),
                "without a minimum validity the unexpired token is still served"
            );
        });
    }

    /// The token is written without a refresh token, so any refresh fails.
    fn proxy_token_status(server_name: &str, secs_left: i64) -> ProxyTokenStatus {
        write_token_expiring_in(server_name, secs_left);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(mcp_token_for_proxy(server_name))
    }

    #[test]
    #[serial]
    fn proxy_token_is_fresh_with_enough_time_left() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            assert_eq!(
                proxy_token_status("proxy-fresh", 3600),
                ProxyTokenStatus::Fresh("tok-proxy-fresh".to_string())
            );
        });
    }

    #[test]
    #[serial]
    fn proxy_token_is_stale_when_the_refresh_fails_but_it_outlives_the_sbx_cache() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            assert_eq!(
                proxy_token_status("proxy-stale", 400),
                ProxyTokenStatus::Stale("tok-proxy-stale".to_string())
            );
        });
    }

    #[test]
    #[serial]
    fn proxy_token_stays_stale_when_answered_from_the_refresh_failure_backoff() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            write_token_expiring_in("proxy-stale-backoff", 400);
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let stale = ProxyTokenStatus::Stale("tok-proxy-stale-backoff".to_string());

            assert_eq!(
                rt.block_on(mcp_token_for_proxy("proxy-stale-backoff")),
                stale
            );
            assert!(in_refresh_failure_backoff("proxy-stale-backoff"));
            assert_eq!(
                rt.block_on(mcp_token_for_proxy("proxy-stale-backoff")),
                stale
            );
        });
    }

    #[test]
    #[serial]
    fn proxy_token_is_unavailable_when_the_refresh_fails_inside_the_sbx_cache() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            assert_eq!(
                proxy_token_status("proxy-expiring", 200),
                ProxyTokenStatus::Unavailable(McpTokenStatus::RefreshFailed)
            );
        });
    }

    #[test]
    #[serial]
    fn proxy_token_is_unavailable_without_a_stored_token() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            let status = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(mcp_token_for_proxy("proxy-missing"));

            assert_eq!(
                status,
                ProxyTokenStatus::Unavailable(McpTokenStatus::NotAuthenticated)
            );
        });
    }

    #[test]
    fn extract_base_url_preserves_explicit_port() {
        let result = extract_base_url("http://localhost:8080/mcp").unwrap();

        assert_eq!(result, "http://localhost:8080");
    }

    #[test]
    fn extract_base_url_standard_port_omitted() {
        let result = extract_base_url("https://example.com/mcp/v1").unwrap();

        assert_eq!(result, "https://example.com");
    }

    #[test]
    fn extract_base_url_rejects_invalid_url() {
        assert!(extract_base_url("not-a-url").is_err());
    }

    #[test]
    fn well_known_urls_path_aware_first_for_url_with_path() {
        let urls = well_known_urls(
            "https://api.githubcopilot.com/mcp",
            "oauth-protected-resource",
        )
        .unwrap();

        assert_eq!(
            urls,
            vec![
                "https://api.githubcopilot.com/.well-known/oauth-protected-resource/mcp",
                "https://api.githubcopilot.com/mcp/.well-known/oauth-protected-resource",
                "https://api.githubcopilot.com/.well-known/oauth-protected-resource",
            ]
        );
    }

    #[test]
    fn well_known_urls_inserts_before_issuer_path() {
        let urls = well_known_urls(
            "https://github.com/login/oauth",
            "oauth-authorization-server",
        )
        .unwrap();

        assert_eq!(
            urls[0],
            "https://github.com/.well-known/oauth-authorization-server/login/oauth"
        );
    }

    #[test]
    fn well_known_urls_root_only_for_url_without_path() {
        let urls = well_known_urls("https://mcp.notion.com", "oauth-authorization-server").unwrap();

        assert_eq!(
            urls,
            vec!["https://mcp.notion.com/.well-known/oauth-authorization-server"]
        );
    }

    #[test]
    fn well_known_urls_ignores_trailing_slash() {
        let urls = well_known_urls(
            "https://api.githubcopilot.com/mcp/",
            "oauth-protected-resource",
        )
        .unwrap();

        assert_eq!(
            urls[0],
            "https://api.githubcopilot.com/.well-known/oauth-protected-resource/mcp"
        );
    }

    #[test]
    fn parse_resource_metadata_extracts_quoted_url() {
        let challenge = r#"Bearer error="invalid_request", error_description="No access token was provided in this request", resource_metadata="https://api.githubcopilot.com/.well-known/oauth-protected-resource/mcp""#;

        let url = parse_resource_metadata(challenge);

        assert_eq!(
            url,
            Some(
                "https://api.githubcopilot.com/.well-known/oauth-protected-resource/mcp"
                    .to_string()
            )
        );
    }

    #[test]
    fn parse_resource_metadata_extracts_unquoted_url() {
        let challenge = "Bearer resource_metadata=https://example.com/.well-known/oauth-protected-resource/mcp, error=\"invalid_token\"";

        let url = parse_resource_metadata(challenge);

        assert_eq!(
            url,
            Some("https://example.com/.well-known/oauth-protected-resource/mcp".to_string())
        );
    }

    #[test]
    fn parse_resource_metadata_returns_none_when_absent() {
        assert_eq!(
            parse_resource_metadata(r#"Bearer error="invalid_token""#),
            None
        );
        assert_eq!(
            parse_resource_metadata(r#"Bearer resource_metadata="""#),
            None
        );
    }

    #[test]
    fn canonical_resource_strips_query() {
        let result = canonical_resource("https://aws-mcp.us-east-1.api.aws/mcp?oauth=initialize");

        assert_eq!(result.unwrap(), "https://aws-mcp.us-east-1.api.aws/mcp");
    }

    #[test]
    fn canonical_resource_strips_fragment() {
        let result = canonical_resource("https://example.com/mcp#section");

        assert_eq!(result.unwrap(), "https://example.com/mcp");
    }

    #[test]
    fn canonical_resource_preserves_path_and_port() {
        let result = canonical_resource("http://localhost:8080/mcp/v1?x=1");

        assert_eq!(result.unwrap(), "http://localhost:8080/mcp/v1");
    }

    #[test]
    fn canonical_resource_rejects_invalid_url() {
        assert!(canonical_resource("not-a-url").is_err());
    }

    #[test]
    fn canonical_resource_bare_host_has_no_trailing_slash() {
        let result = canonical_resource("https://mcp.example.com");

        assert_eq!(result.unwrap(), "https://mcp.example.com");
    }

    #[test]
    fn resolve_resource_prefers_matching_advertised() {
        let result = resolve_resource(
            Some("https://aws-mcp.us-east-1.api.aws/mcp".into()),
            "https://aws-mcp.us-east-1.api.aws/mcp?oauth=initialize",
        );

        assert_eq!(result.unwrap(), "https://aws-mcp.us-east-1.api.aws/mcp");
    }

    #[test]
    fn resolve_resource_rejects_cross_origin_advertised() {
        let result = resolve_resource(
            Some("https://evil.example.com/mcp".into()),
            "https://aws-mcp.us-east-1.api.aws/mcp",
        );

        assert_eq!(result.unwrap(), "https://aws-mcp.us-east-1.api.aws/mcp");
    }

    #[test]
    fn resolve_resource_empty_falls_back_to_canonical() {
        let result = resolve_resource(Some(String::new()), "https://example.com/mcp");

        assert_eq!(result.unwrap(), "https://example.com/mcp");
    }

    #[test]
    fn resolve_resource_none_falls_back_to_canonical() {
        let result = resolve_resource(None, "https://example.com/mcp");

        assert_eq!(result.unwrap(), "https://example.com/mcp");
    }

    #[test]
    fn protected_resource_metadata_deserializes_resource_field() {
        let json = r#"{"resource":"https://aws-mcp.us-east-1.api.aws/mcp","authorization_servers":["https://us-east-1.oauth.signin.aws/"]}"#;

        let pr: ProtectedResourceMetadata = serde_json::from_str(json).unwrap();

        assert_eq!(
            pr.resource.as_deref(),
            Some("https://aws-mcp.us-east-1.api.aws/mcp")
        );
        assert_eq!(
            pr.authorization_servers,
            vec!["https://us-east-1.oauth.signin.aws/"]
        );
    }

    #[test]
    fn mcp_provider_sends_resource_in_authorize_and_token_params() {
        let provider = McpOAuthProvider {
            client_id: "client-123".into(),
            authorize_url: "https://as.example/authorize".into(),
            token_url: "https://as.example/token".into(),
            scopes: String::new(),
            fixed_redirect: "http://127.0.0.1:9000/callback".into(),
            resource: "https://aws-mcp.us-east-1.api.aws/mcp".into(),
        };

        assert_eq!(
            provider.extra_authorize_params(),
            vec![("resource", "https://aws-mcp.us-east-1.api.aws/mcp")]
        );
        assert_eq!(
            provider.extra_token_params(),
            vec![("resource", "https://aws-mcp.us-east-1.api.aws/mcp")]
        );
    }

    #[test]
    #[serial]
    fn registered_client_id_roundtrip() {
        with_temp_cache(|| {
            save_registration(
                "notion",
                "client-xyz-123",
                "http://127.0.0.1:49152/callback",
                "https://as.example/token",
                "https://mcp.example/mcp",
            )
            .unwrap();

            let loaded = load_registration("notion").unwrap();

            assert_eq!(loaded.client_id, "client-xyz-123");
            assert_eq!(
                loaded.token_url.as_deref(),
                Some("https://as.example/token")
            );
            assert_eq!(loaded.resource.as_deref(), Some("https://mcp.example/mcp"));
        });
    }

    #[test]
    #[serial]
    fn load_registration_returns_none_for_missing() {
        with_temp_cache(|| {
            let loaded = load_registration("no-such-server");

            assert!(loaded.is_none());
        });
    }

    #[test]
    #[serial]
    fn registration_second_save_overwrites_first() {
        with_temp_cache(|| {
            save_registration(
                "github",
                "first-id",
                "http://127.0.0.1:49152/callback",
                "https://as.example/token",
                "https://mcp.example/mcp",
            )
            .unwrap();
            save_registration(
                "github",
                "second-id",
                "http://127.0.0.1:49153/callback",
                "https://as.example/token",
                "https://mcp.example/mcp",
            )
            .unwrap();

            let loaded = load_registration("github").unwrap();

            assert_eq!(loaded.client_id, "second-id");
            assert_eq!(
                loaded.redirect_uri.as_deref(),
                Some("http://127.0.0.1:49153/callback")
            );
        });
    }

    #[test]
    #[serial]
    fn old_format_registration_still_loads() {
        with_temp_cache(|| {
            let dir = paths::oauth_tokens_dir();
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("mcp_legacy_registration.json"),
                r#"{"client_id":"legacy-id"}"#,
            )
            .unwrap();

            let loaded = load_registration("legacy").unwrap();

            assert_eq!(loaded.client_id, "legacy-id");
            assert_eq!(loaded.redirect_uri, None);
            assert_eq!(loaded.token_url, None);
            assert_eq!(loaded.resource, None);
        });
    }

    #[test]
    #[serial]
    fn save_registration_persists_redirect_uri() {
        with_temp_cache(|| {
            save_registration(
                "aws",
                "client-abc",
                "http://127.0.0.1:49152/callback",
                "https://as.example/token",
                "https://mcp.example/mcp",
            )
            .unwrap();

            let loaded = load_registration("aws").unwrap();

            assert_eq!(loaded.client_id, "client-abc");
            assert_eq!(
                loaded.redirect_uri.as_deref(),
                Some("http://127.0.0.1:49152/callback")
            );
        });
    }

    #[test]
    fn mcp_registration_deserializes_without_new_fields_and_roundtrips() {
        let old: McpRegistration = serde_json::from_str(r#"{"client_id":"legacy-id"}"#).unwrap();

        assert_eq!(old.client_id, "legacy-id");
        assert_eq!(old.token_url, None);
        assert_eq!(old.resource, None);

        let full = McpRegistration {
            client_id: "client-abc".into(),
            redirect_uri: Some("http://127.0.0.1:49152/callback".into()),
            token_url: Some("https://as.example/token".into()),
            resource: Some("https://mcp.example/mcp".into()),
        };
        let json = serde_json::to_string(&full).unwrap();
        let back: McpRegistration = serde_json::from_str(&json).unwrap();

        assert_eq!(back.token_url.as_deref(), Some("https://as.example/token"));
        assert_eq!(back.resource.as_deref(), Some("https://mcp.example/mcp"));
    }

    #[test]
    #[serial]
    fn expired_token_with_old_format_registration_reports_refresh_failed() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            let dir = paths::oauth_tokens_dir();
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                paths::token_file("mcp_legacyref"),
                r#"{"access_token":"stale","refresh_token":"refresh-abc","expires_at":0}"#,
            )
            .unwrap();
            fs::write(
                dir.join("mcp_legacyref_registration.json"),
                r#"{"client_id":"legacy-id"}"#,
            )
            .unwrap();

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let status = rt.block_on(load_or_refresh_mcp_token("legacyref"));

            assert_eq!(status, McpTokenStatus::RefreshFailed);
        });
    }

    #[test]
    #[serial]
    fn missing_token_file_reports_not_authenticated() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let status = rt.block_on(load_or_refresh_mcp_token("never-authed"));

            assert_eq!(status, McpTokenStatus::NotAuthenticated);
        });
    }

    #[test]
    #[serial]
    fn force_refresh_returns_concurrently_refreshed_token() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
            fs::write(
                paths::token_file("mcp_force-fresh"),
                r#"{"access_token":"fresh-tok","refresh_token":"r","expires_at":9999999999}"#,
            )
            .unwrap();

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let token = rt.block_on(force_refresh_mcp_token("force-fresh", "rejected-tok"));

            assert_eq!(token.as_deref(), Some("fresh-tok"));
        });
    }

    #[test]
    #[serial]
    fn force_refresh_unexpired_rejected_token_attempts_real_refresh() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
            fs::write(
                paths::token_file("mcp_force-rejected"),
                r#"{"access_token":"same-tok","refresh_token":"r","expires_at":9999999999}"#,
            )
            .unwrap();

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let token = rt.block_on(force_refresh_mcp_token("force-rejected", "same-tok"));

            assert_eq!(token, None);
        });
    }

    #[test]
    #[serial]
    fn force_refresh_missing_token_file_returns_none() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let token = rt.block_on(force_refresh_mcp_token(
                "force-never-authed",
                "rejected-tok",
            ));

            assert_eq!(token, None);
        });
    }

    #[test]
    #[serial]
    fn force_refresh_failed_refresh_returns_none() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
            fs::write(
                paths::token_file("mcp_force-fail"),
                r#"{"access_token":"stale","refresh_token":"r","expires_at":0}"#,
            )
            .unwrap();

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let token = rt.block_on(force_refresh_mcp_token("force-fail", "stale"));

            assert_eq!(token, None);
        });
    }

    #[test]
    #[serial]
    fn force_refresh_concurrent_callers_complete_without_deadlock() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
            fs::write(
                paths::token_file("mcp_force-concurrent"),
                r#"{"access_token":"same-tok","refresh_token":"r","expires_at":9999999999}"#,
            )
            .unwrap();

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let (a, b) = rt.block_on(async {
                tokio::join!(
                    force_refresh_mcp_token("force-concurrent", "same-tok"),
                    force_refresh_mcp_token("force-concurrent", "same-tok"),
                )
            });

            assert_eq!(a, None);
            assert_eq!(b, None);
        });
    }

    #[test]
    #[serial]
    fn force_refresh_respects_failure_backoff() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        with_temp_cache(|| {
            fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
            fs::write(
                paths::token_file("mcp_force-backoff"),
                r#"{"access_token":"same-tok","refresh_token":"r","expires_at":9999999999}"#,
            )
            .unwrap();
            note_refresh_failure("force-backoff");

            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let token = rt.block_on(force_refresh_mcp_token("force-backoff", "same-tok"));

            assert_eq!(token, None);
        });
    }

    fn sandbox_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    }

    #[test]
    #[serial]
    fn sandbox_load_returns_the_env_token_over_the_token_on_disk() {
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let _token = EnvVarGuard::set(mcp_oauth_env_var("sbx-load"), "sentinel");
        with_temp_cache(|| {
            write_token_expiring_in("sbx-load", 3600);

            let status = sandbox_runtime().block_on(load_or_refresh_mcp_token("sbx-load"));

            assert_eq!(status, McpTokenStatus::Token("sentinel".to_string()));
        });
    }

    #[test]
    #[serial]
    fn sandbox_force_refresh_returns_none_and_leaves_the_token_file_alone() {
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let _token = EnvVarGuard::set(mcp_oauth_env_var("sbx-force"), "sentinel");
        with_temp_cache(|| {
            fs::create_dir_all(paths::oauth_tokens_dir()).unwrap();
            let path = paths::token_file(&mcp_token_key("sbx-force").unwrap());
            let contents = r#"{"access_token":"on-disk","refresh_token":"r","expires_at":0}"#;
            fs::write(&path, contents).unwrap();
            let mtime = fs::metadata(&path).unwrap().modified().unwrap();

            let token =
                sandbox_runtime().block_on(force_refresh_mcp_token("sbx-force", "sentinel"));

            assert_eq!(token, None);
            assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), mtime);
            assert_eq!(fs::read_to_string(&path).unwrap(), contents);
        });
    }

    #[test]
    #[serial]
    fn sandbox_load_without_the_env_token_reports_not_authenticated() {
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let _token = EnvVarGuard::unset(mcp_oauth_env_var("sbx-missing"));
        with_temp_cache(|| {
            write_token_expiring_in("sbx-missing", 3600);

            let status = sandbox_runtime().block_on(load_or_refresh_mcp_token("sbx-missing"));

            assert_eq!(status, McpTokenStatus::NotAuthenticated);
        });
    }

    #[test]
    #[serial]
    fn sandbox_load_with_an_empty_env_token_reports_not_authenticated() {
        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let _token = EnvVarGuard::set(mcp_oauth_env_var("sbx-empty"), "");
        with_temp_cache(|| {
            let status = sandbox_runtime().block_on(load_or_refresh_mcp_token("sbx-empty"));

            assert_eq!(status, McpTokenStatus::NotAuthenticated);
        });
    }

    #[test]
    fn sandbox_not_signed_in_hint_names_the_host_sign_in_and_the_re_create_step() {
        let hint = sandbox_not_signed_in_hint("srv-x");

        assert!(hint.contains("in this sandbox"), "{hint}");
        assert!(hint.contains("`coyote --auth-mcp srv-x`"), "{hint}");
        assert!(hint.contains("sbx rm"), "{hint}");
    }

    #[test]
    fn token_status_debug_redacts_token() {
        assert_eq!(
            format!("{:?}", McpTokenStatus::Token("live-secret".into())),
            "Token(<redacted>)"
        );
        assert_eq!(
            format!("{:?}", McpTokenStatus::NotAuthenticated),
            "NotAuthenticated"
        );
        assert_eq!(
            format!("{:?}", McpTokenStatus::RefreshFailed),
            "RefreshFailed"
        );
    }

    #[test]
    fn token_status_into_token_extracts_only_token_variant() {
        assert_eq!(
            McpTokenStatus::Token("tok".into()).into_token(),
            Some("tok".to_string())
        );
        assert_eq!(McpTokenStatus::NotAuthenticated.into_token(), None);
        assert_eq!(McpTokenStatus::RefreshFailed.into_token(), None);
    }

    #[test]
    fn refresh_failure_backoff_memoizes_per_server() {
        assert!(!in_refresh_failure_backoff("backoff-test-server"));

        note_refresh_failure("backoff-test-server");

        assert!(in_refresh_failure_backoff("backoff-test-server"));
        assert!(!in_refresh_failure_backoff("backoff-other-server"));
    }

    #[test]
    fn redact_refresh_error_strips_response_body() {
        let with_body = anyhow!(
            "Missing access_token in refresh response: {}",
            r#"{"access_token":"live-secret"}"#
        );
        let without_body = anyhow!("no refresh token stored");

        assert_eq!(
            redact_refresh_error(&with_body),
            "Missing access_token in refresh response: <response body redacted>"
        );
        assert_eq!(
            redact_refresh_error(&without_body),
            "no refresh token stored"
        );
    }

    #[test]
    fn cached_redirect_port_matches() {
        let port = cached_redirect_port("http://127.0.0.1:49152/callback", "127.0.0.1", None);

        assert_eq!(port, Some(49152));
    }

    #[test]
    fn cached_redirect_port_rejects_host_mismatch() {
        let port = cached_redirect_port("http://127.0.0.1:49152/callback", "localhost", None);

        assert_eq!(port, None);
    }

    #[test]
    fn cached_redirect_port_respects_pinned_port() {
        assert_eq!(
            cached_redirect_port("http://127.0.0.1:49152/callback", "127.0.0.1", Some(50000)),
            None
        );
        assert_eq!(
            cached_redirect_port("http://127.0.0.1:49152/callback", "127.0.0.1", Some(49152)),
            Some(49152)
        );
    }
}
