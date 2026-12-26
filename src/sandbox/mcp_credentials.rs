use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result, anyhow, bail};
use serde::Serialize;
use serde_json::Value;
use url::Url;

use super::kit::{
    CAP_CREDENTIAL, CAP_NETWORK_POLICY, KIND_MIXIN, PHASE_RUNTIME, SCHEMA_VERSION, SYNTAX_LINE,
};
use crate::vault::SECRET_RE;

pub(crate) const MCP_MIXIN_NAME: &str = "coyote-mcp";

const ENV_VAR_PREFIX: &str = "COYOTE_SECRET_";
const SERVICE_ID_MAX_LEN: usize = 63;
const MCP_OAUTH_SERVICE_PREFIX: &str = "coyote-mcp-oauth-";
const MCP_OAUTH_ENV_PREFIX: &str = "COYOTE_MCP_OAUTH_";

pub(crate) fn secret_service_id(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut last_was_dash = false;
    for ch in name.chars() {
        let lower = ch.to_ascii_lowercase();
        if lower.is_ascii_lowercase() || lower.is_ascii_digit() {
            out.push(lower);
            last_was_dash = false;
        } else if !last_was_dash {
            out.push('-');
            last_was_dash = true;
        }
    }

    let mut id: String = out
        .trim_matches('-')
        .chars()
        .take(SERVICE_ID_MAX_LEN)
        .collect();
    while id.ends_with('-') {
        id.pop();
    }

    id
}

/// sbx service id for an MCP server's OAuth token. The prefix keeps it from
/// ever colliding with a bare built-in sbx service such as `github`.
pub(crate) fn mcp_oauth_service_id(server: &str) -> String {
    secret_service_id(&format!("{MCP_OAUTH_SERVICE_PREFIX}{server}"))
}

pub(crate) fn sandbox_secret_env_var(name: &str) -> String {
    prefixed_env_var(ENV_VAR_PREFIX, name)
}

/// In-box env var carrying an MCP server's OAuth sentinel or placeholder.
pub(crate) fn mcp_oauth_env_var(server: &str) -> String {
    prefixed_env_var(MCP_OAUTH_ENV_PREFIX, server)
}

fn prefixed_env_var(prefix: &str, name: &str) -> String {
    let mut out = String::from(prefix);
    for ch in name.chars() {
        let upper = ch.to_ascii_uppercase();
        if upper.is_ascii_uppercase() || upper.is_ascii_digit() {
            out.push(upper);
        } else {
            out.push('_');
        }
    }

    out
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub(crate) struct InjectRule {
    pub domain: String,
    pub header: String,
    pub format: String,
}

impl InjectRule {
    pub(crate) fn bearer(domain: &str) -> Self {
        InjectRule {
            domain: domain.to_string(),
            header: "Authorization".to_string(),
            format: "Bearer %s".to_string(),
        }
    }

    fn effective_header(&self) -> String {
        self.header.to_ascii_lowercase()
    }
}

/// Where a credential's value comes from: a `{{placeholder}}` naming a vault
/// secret, or the stored OAuth token of a remote MCP server.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum CredentialSource {
    VaultSecret(String),
    McpOAuth { server: String },
}

impl CredentialSource {
    pub(crate) fn service_id(&self) -> String {
        match self {
            Self::VaultSecret(name) => secret_service_id(name),
            Self::McpOAuth { server } => mcp_oauth_service_id(server),
        }
    }

    pub(crate) fn env_var(&self) -> String {
        match self {
            Self::VaultSecret(name) => sandbox_secret_env_var(name),
            Self::McpOAuth { server } => mcp_oauth_env_var(server),
        }
    }

    /// User-facing name for notices. A vault secret renders as `'NAME'`, the
    /// same spelling `quoted_list` gives, so vault-only messages keep their text.
    pub(crate) fn label(&self) -> String {
        match self {
            Self::VaultSecret(name) => format!("'{name}'"),
            Self::McpOAuth { server } => format!("OAuth token of MCP server '{server}'"),
        }
    }
}

/// One credential to register with sbx and declare in the generated mixin.
#[derive(Debug)]
pub(crate) struct CredentialSpec {
    pub source: CredentialSource,
    pub service_id: String,
    pub env_var: String,
    pub proxy_managed: bool,
    pub inject: Vec<InjectRule>,
    pub custom_hosts: Vec<String>,
    pub custom_allow_entries: Vec<String>,
    pub servers: Vec<String>,
}

struct Occurrence {
    source: CredentialSource,
    /// `Some` when the occurrence can be rewritten by the sandbox proxy.
    inject: Option<InjectRule>,
}

struct PlaceholderMatch {
    name: String,
    start: usize,
    end: usize,
}

/// Collects every `{{placeholder}}` across all MCP servers and folds them into
/// one credential per distinct secret name. A secret is proxy-managed only when
/// every occurrence of it (across all servers) is a proxy-injectable header
/// value AND no other secret targets the same (domain, header) injection slot
/// (proxy inject rules are keyed by domain + header, not by server).
///
/// Each server named in `oauth_servers` also contributes its OAuth token as a
/// Bearer credential on its https URL, competing for slots like any secret.
/// Names absent from `servers` are ignored: the caller's token store may
/// still list servers the user has since removed.
pub(crate) fn collect_credentials(
    servers: &serde_json::Map<String, Value>,
    oauth_servers: &BTreeSet<String>,
) -> Result<Vec<CredentialSpec>> {
    collect_credentials_with(servers, oauth_servers, &mut |warning| {
        eprintln!("{warning}")
    })
}

fn collect_credentials_with(
    servers: &serde_json::Map<String, Value>,
    oauth_servers: &BTreeSet<String>,
    warn: &mut dyn FnMut(&str),
) -> Result<Vec<CredentialSpec>> {
    struct Aggregate {
        all_injectable: bool,
        inject: BTreeSet<InjectRule>,
        servers: BTreeSet<String>,
    }

    let mut by_secret: BTreeMap<CredentialSource, Aggregate> = BTreeMap::new();
    let mut hosts_by_server: BTreeMap<String, ServerSecretHosts> = BTreeMap::new();
    let mut oauth_scopes: BTreeMap<CredentialSource, OAuthScope> = BTreeMap::new();
    for (server_name, config) in servers {
        let mut occurrences = collect_server_occurrences(config)?;
        if !occurrences.is_empty() {
            hosts_by_server.insert(server_name.clone(), server_secret_hosts(config));
        }
        if oauth_servers.contains(server_name) {
            match oauth_scope(server_name, config) {
                Ok(scope) => {
                    let source = CredentialSource::McpOAuth {
                        server: server_name.clone(),
                    };
                    occurrences.push(Occurrence {
                        source: source.clone(),
                        inject: Some(InjectRule::bearer(&scope.domain)),
                    });
                    oauth_scopes.insert(source, scope);
                }
                Err(warning) => warn(&warning),
            }
        }
        for occurrence in occurrences {
            let agg = by_secret
                .entry(occurrence.source)
                .or_insert_with(|| Aggregate {
                    all_injectable: true,
                    inject: BTreeSet::new(),
                    servers: BTreeSet::new(),
                });
            agg.servers.insert(server_name.clone());
            match occurrence.inject {
                Some(rule) => {
                    agg.inject.insert(rule);
                }
                None => agg.all_injectable = false,
            }
        }
    }

    // The proxy injects per (domain, header), not per server: the sbx kit
    // spec supports multiple credentials on one domain as long as they write
    // different headers. A conflict exists only when two different
    // secrets target the SAME header on the same domain, then the proxy
    // cannot tell which credential a given request needs, and it could
    // clobber a header Coyote resolved from the environment. Demote
    // every secret involved in such a collision to env-based resolution.
    let mut secrets_by_slot: BTreeMap<(String, String), BTreeSet<CredentialSource>> =
        BTreeMap::new();
    for (source, agg) in &by_secret {
        for rule in &agg.inject {
            secrets_by_slot
                .entry((rule.domain.clone(), rule.effective_header()))
                .or_default()
                .insert(source.clone());
        }
    }

    let mut slot_conflicted: BTreeSet<CredentialSource> = BTreeSet::new();
    for ((domain, header), secrets) in &secrets_by_slot {
        if secrets.len() > 1 {
            warn(&format!(
                "MCP secrets {} all target the '{header}' header for '{domain}'. The \
                 sandbox proxy cannot tell which one a given request needs, so these \
                 secrets will be provisioned as placeholder-based custom secrets \
                 instead: each env var holds a unique placeholder that the proxy \
                 swaps for the real value in outbound request headers.",
                secrets
                    .iter()
                    .map(CredentialSource::label)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
            slot_conflicted.extend(secrets.iter().cloned());
        }
    }

    let mut credentials = Vec::with_capacity(by_secret.len());
    let mut secrets_by_service_id: BTreeMap<String, CredentialSource> = BTreeMap::new();
    let mut secrets_by_env_var: BTreeMap<String, CredentialSource> = BTreeMap::new();
    for (source, agg) in by_secret {
        let service_id = source.service_id();
        if service_id.is_empty() {
            match &source {
                CredentialSource::VaultSecret(secret_name) => bail!(
                    "Secret name '{secret_name}' referenced by MCP server(s) {} sanitizes to an \
                     empty sbx service id",
                    quoted_list(&agg.servers)
                ),
                CredentialSource::McpOAuth { .. } => {
                    bail!("{} sanitizes to an empty sbx service id", source.label())
                }
            }
        }

        if let Some(existing) = secrets_by_service_id.insert(service_id.clone(), source.clone()) {
            return Err(sanitize_collision(
                &existing,
                &source,
                &format!("sbx service id '{service_id}'"),
            ));
        }

        let env_var = source.env_var();
        if let Some(existing) = secrets_by_env_var.insert(env_var.clone(), source.clone()) {
            return Err(sanitize_collision(
                &existing,
                &source,
                &format!("env var '{env_var}'"),
            ));
        }

        let proxy_managed = agg.all_injectable && !slot_conflicted.contains(&source);
        let (custom_hosts, custom_allow_entries) = if proxy_managed {
            (Vec::new(), Vec::new())
        } else if let Some(scope) = oauth_scopes.get(&source) {
            if let CredentialSource::McpOAuth { server } = &source
                && let Some(warning) = scope.demoted_port_warning(server)
            {
                warn(&warning);
            }
            (vec![scope.host.clone()], vec![scope.domain.clone()])
        } else {
            let mut targets: BTreeSet<String> = BTreeSet::new();
            let mut allow: BTreeSet<String> = BTreeSet::new();
            for hosts in agg
                .servers
                .iter()
                .filter_map(|server| hosts_by_server.get(server))
            {
                targets.extend(hosts.targets.iter().cloned());
                allow.extend(hosts.allow_entries.iter().cloned());
            }
            (targets.into_iter().collect(), allow.into_iter().collect())
        };
        credentials.push(CredentialSpec {
            source,
            service_id,
            env_var,
            proxy_managed,
            inject: if proxy_managed {
                agg.inject.into_iter().collect()
            } else {
                Vec::new()
            },
            custom_hosts,
            custom_allow_entries,
            servers: agg.servers.into_iter().collect(),
        });
    }

    credentials.sort_by(|a, b| a.service_id.cmp(&b.service_id));

    Ok(credentials)
}

fn sanitize_collision(
    existing: &CredentialSource,
    current: &CredentialSource,
    target: &str,
) -> anyhow::Error {
    match (existing, current) {
        (CredentialSource::VaultSecret(a), CredentialSource::VaultSecret(b)) => {
            anyhow!("MCP secrets '{a}' and '{b}' both sanitize to {target}; rename one")
        }
        _ => anyhow!(
            "{} and {} both sanitize to {target}; rename one",
            existing.label(),
            current.label()
        ),
    }
}

/// Where an MCP server's OAuth token may be sent, taken from the server's own
/// URL only: `domain` is the inject and allow-list spelling (`host[:port]`),
/// `host` the bare set-custom target used if the credential is demoted.
struct OAuthScope {
    domain: String,
    host: String,
}

impl OAuthScope {
    /// sbx `set-custom --host` rejects `host:port`, so a demoted OAuth
    /// credential is registered for the bare host and the server's port is
    /// dropped.
    fn demoted_port_warning(&self, server: &str) -> Option<String> {
        (self.domain != self.host).then(|| {
            format!(
                "Warning: the OAuth token for MCP server '{server}' ({}) will be sent to {} on any \
                 port, because sbx custom-secret targets cannot carry a port.",
                self.domain, self.host
            )
        })
    }
}

/// The scope of an OAuth server, or the warning explaining why its token is
/// not provisioned. The URL scheme decides, never the server's `type`.
fn oauth_scope(server_name: &str, config: &Value) -> std::result::Result<OAuthScope, String> {
    let Some(domain) = config
        .get("url")
        .and_then(Value::as_str)
        .and_then(parse_https_domain)
    else {
        return Err(format!(
            "MCP server '{server_name}' uses a non-https URL; the sandbox proxy only injects \
             over HTTPS, so its OAuth token is not provisioned"
        ));
    };
    let Some(host) = server_url_host(config) else {
        return Err(format!(
            "MCP server '{server_name}' has no usable host in its URL, so its OAuth token \
             is not provisioned"
        ));
    };

    Ok(OAuthScope { domain, host })
}

/// The bare host of the server's `url`, or None when it is missing, unparseable or unusable.
fn server_url_host(config: &Value) -> Option<String> {
    config
        .get("url")
        .and_then(Value::as_str)
        .and_then(|raw| Url::parse(raw).ok())
        .and_then(|url| url.host_str().map(str::to_string))
        .filter(|host| is_usable_host(host))
}

pub(crate) fn quoted_list<'a, I: IntoIterator<Item = &'a String>>(items: I) -> String {
    items
        .into_iter()
        .map(|s| format!("'{s}'"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn collect_server_occurrences(server: &Value) -> Result<Vec<Occurrence>> {
    let Some(fields) = server.as_object() else {
        return Ok(Vec::new());
    };

    let https_domain = fields
        .get("url")
        .and_then(Value::as_str)
        .and_then(parse_https_domain);

    let mut out = Vec::new();
    for (key, value) in fields {
        if key == "headers"
            && let Some(headers) = value.as_object()
        {
            for (header, header_value) in headers {
                match header_value.as_str() {
                    Some(s) => classify_header_value(header, s, https_domain.as_deref(), &mut out)?,
                    None => collect_env_occurrences(header_value, &mut out)?,
                }
            }
            continue;
        }

        collect_env_occurrences(value, &mut out)?;
    }

    Ok(out)
}

fn collect_env_occurrences(value: &Value, out: &mut Vec<Occurrence>) -> Result<()> {
    match value {
        Value::String(s) => {
            for m in placeholders(s)? {
                out.push(Occurrence {
                    source: CredentialSource::VaultSecret(m.name),
                    inject: None,
                });
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                collect_env_occurrences(v, out)?;
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_env_occurrences(v, out)?;
            }
        }
        _ => {}
    }

    Ok(())
}

/// A header value is proxy-injectable only when the server URL is https with a
/// parseable host, the value holds exactly one placeholder, and the literal
/// remainder contains no `%`.
fn classify_header_value(
    header: &str,
    value: &str,
    https_domain: Option<&str>,
    out: &mut Vec<Occurrence>,
) -> Result<()> {
    let matches = placeholders(value)?;
    if matches.is_empty() {
        return Ok(());
    }

    let rule = match (https_domain, matches.as_slice()) {
        (Some(domain), [only]) => {
            let remainder = format!("{}{}", &value[..only.start], &value[only.end..]);
            if remainder.contains('%') {
                None
            } else {
                Some(build_inject_rule(domain, header, value, only))
            }
        }
        _ => None,
    };

    match rule {
        Some(rule) => {
            let m = matches.into_iter().next().expect("checked non-empty");
            out.push(Occurrence {
                source: CredentialSource::VaultSecret(m.name),
                inject: Some(rule),
            });
        }
        None => {
            for m in matches {
                out.push(Occurrence {
                    source: CredentialSource::VaultSecret(m.name),
                    inject: None,
                });
            }
        }
    }

    Ok(())
}

fn build_inject_rule(domain: &str, header: &str, value: &str, m: &PlaceholderMatch) -> InjectRule {
    let is_bearer = header.eq_ignore_ascii_case("authorization")
        && value[..m.start].eq_ignore_ascii_case("Bearer ")
        && value[m.end..].is_empty();

    if is_bearer {
        InjectRule::bearer(domain)
    } else {
        InjectRule {
            domain: domain.to_string(),
            header: header.to_string(),
            format: format!("{}%s{}", &value[..m.start], &value[m.end..]),
        }
    }
}

/// Returns the inject-rule `domain` for an https URL: the bare host on the
/// default port (443), or `host:port` for any other port. This mirrors the
/// enforced allow-list entry grammar. Bracketed IPv6 hosts and non-https
/// schemes are rejected so their occurrences fall back to env-based
/// resolution.
fn parse_https_domain(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    if url.scheme() != "https" {
        return None;
    }

    let host = url.host_str()?;
    if host.is_empty() || host.starts_with('[') {
        return None;
    }

    match url.port() {
        None => Some(host.to_string()),
        Some(port) => Some(format!("{host}:{port}")),
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct ServerSecretHosts {
    pub targets: BTreeSet<String>,
    pub allow_entries: BTreeSet<String>,
}

pub(crate) fn server_secret_hosts(server: &Value) -> ServerSecretHosts {
    let mut hosts = ServerSecretHosts::default();
    scrape_hosts_value(server, &mut hosts);

    if let Some(host) = server_url_host(server) {
        hosts.targets.insert(host);
    }

    hosts
}

fn scrape_hosts_value(value: &Value, out: &mut ServerSecretHosts) {
    match value {
        Value::String(s) => {
            for url in urls_in_text(s) {
                let Some(host) = url.host_str().filter(|h| is_usable_host(h)) else {
                    continue;
                };
                out.targets.insert(host.to_string());
                if let Some(entry) = allow_entry_for_parsed(&url) {
                    out.allow_entries.insert(entry);
                }
            }
        }
        Value::Object(map) => {
            for v in map.values() {
                scrape_hosts_value(v, out);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                scrape_hosts_value(v, out);
            }
        }
        _ => {}
    }
}

/// A host usable in the sbx target and allow grammars: non-empty, not a
/// bracketed IPv6 literal (no spelling in either grammar), and not an
/// unresolved `{{placeholder}}` fragment (would register garbage targets
/// and could fail kit validation at create).
fn is_usable_host(host: &str) -> bool {
    !host.is_empty() && !host.starts_with('[') && !host.contains('{') && !host.contains('}')
}

/// Every http(s) URL embedded in `text`. Tokens end at whitespace, quotes,
/// or URL-hostile punctuation so comma- or bracket-separated lists don't
/// bleed into one another.
fn urls_in_text(text: &str) -> Vec<Url> {
    const TERMINATORS: &[char] = &['"', '\'', ',', ';', '(', ')', '[', ']', '{', '}', '<', '>'];

    let mut out = Vec::new();
    for (idx, _) in text.match_indices("http") {
        let candidate = &text[idx..];
        if !candidate.starts_with("http://") && !candidate.starts_with("https://") {
            continue;
        }
        let end = candidate
            .find(|c: char| c.is_whitespace() || TERMINATORS.contains(&c))
            .unwrap_or(candidate.len());
        if let Ok(url) = Url::parse(&candidate[..end]) {
            out.push(url);
        }
    }

    out
}

/// Extracts the host of every http(s) URL embedded in `text`, ports stripped.
/// Bracketed IPv6 hosts and placeholder fragments are skipped.
pub(crate) fn hosts_in_text(text: &str) -> BTreeSet<String> {
    urls_in_text(text)
        .iter()
        .filter_map(|url| url.host_str())
        .filter(|host| is_usable_host(host))
        .map(str::to_string)
        .collect()
}

/// Collects a network allow-list entry for every remote MCP server `url`
/// (http/https), so user-configured servers are reachable regardless of how,
/// or whether, their credentials are provisioned. Https on the default port
/// yields a bare host; any other port is spelled `host:port` (both enforced
/// entry formats). Bracketed IPv6 hosts are skipped: the sbx kit allow
/// grammar only covers named hosts.
pub(crate) fn collect_server_allow_entries(
    servers: &serde_json::Map<String, Value>,
) -> Vec<String> {
    let mut out = BTreeSet::new();
    for config in servers.values() {
        let Some(url) = config.get("url").and_then(Value::as_str) else {
            continue;
        };
        if let Some(entry) = allow_entry_for_url(url) {
            out.insert(entry);
        }
    }

    out.into_iter().collect()
}

pub(crate) fn allow_entry_for_url(raw: &str) -> Option<String> {
    let url = Url::parse(raw).ok()?;
    let scheme = url.scheme();
    if scheme != "https" && scheme != "http" {
        return None;
    }

    allow_entry_for_parsed(&url)
}

fn allow_entry_for_parsed(url: &Url) -> Option<String> {
    let host = url.host_str().filter(|h| is_usable_host(h))?;

    match url.port_or_known_default() {
        Some(443) if url.scheme() == "https" => Some(host.to_string()),
        Some(port) => Some(format!("{host}:{port}")),
        None => None,
    }
}

fn placeholders(text: &str) -> Result<Vec<PlaceholderMatch>> {
    let mut out = Vec::new();
    for caps in SECRET_RE.captures_iter(text) {
        let caps = caps.context("Failed to scan for secret placeholders")?;
        let full = caps.get(0).expect("capture group 0 always exists");
        out.push(PlaceholderMatch {
            name: caps[1].trim().to_string(),
            start: full.start(),
            end: full.end(),
        });
    }

    Ok(out)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct KitDocument {
    schema_version: &'static str,
    kind: &'static str,
    description: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    capabilities: Vec<Capability>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum Capability {
    NetworkPolicy {
        r#type: &'static str,
        config: NetworkPolicyConfig,
    },
    Credential {
        r#type: &'static str,
        description: String,
        optional: bool,
        config: CredentialConfig,
    },
}

#[derive(Serialize)]
struct NetworkPolicyConfig {
    runtime: PhaseRules,
}

#[derive(Serialize)]
struct PhaseRules {
    allow: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CredentialConfig {
    service: String,
    phase: &'static str,
    api_key: ApiKey,
}

pub(crate) struct CredentialEntry {
    pub service: String,
    pub description: String,
    pub api_key: ApiKey,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApiKey {
    pub name: String,
    pub proxy_managed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub inject: Vec<InjectRule>,
}

pub(crate) fn render_mixin_document(
    description: &str,
    credentials: Vec<CredentialEntry>,
    extra_allow_entries: &[String],
) -> Result<String> {
    let mut allow: BTreeSet<String> = credentials
        .iter()
        .flat_map(|c| c.api_key.inject.iter().map(|r| r.domain.clone()))
        .collect();
    allow.extend(extra_allow_entries.iter().cloned());

    let mut capabilities = Vec::with_capacity(credentials.len() + 1);
    if !allow.is_empty() {
        capabilities.push(Capability::NetworkPolicy {
            r#type: CAP_NETWORK_POLICY,
            config: NetworkPolicyConfig {
                runtime: PhaseRules {
                    allow: allow.into_iter().collect(),
                },
            },
        });
    }
    capabilities.extend(credentials.into_iter().map(|c| Capability::Credential {
        r#type: CAP_CREDENTIAL,
        description: c.description,
        optional: true,
        config: CredentialConfig {
            service: c.service,
            phase: PHASE_RUNTIME,
            api_key: c.api_key,
        },
    }));

    let document = KitDocument {
        schema_version: SCHEMA_VERSION,
        kind: KIND_MIXIN,
        description: description.to_string(),
        capabilities,
    };
    let yaml =
        serde_yaml::to_string(&document).context("Failed to serialize generated sandbox mixin")?;
    Ok(format!("{SYNTAX_LINE}\n{yaml}"))
}

/// Renders the generated `coyote-mcp` mixin. Only proxy-managed credentials
/// are declared. sbx does not materialize env vars for `proxyManaged: false`
/// mixin credentials, so the rest are provisioned as custom secrets outside
/// the mixin, and only their target hosts join the network allow list here.
pub(crate) fn render_mixin_yaml(
    credentials: &[CredentialSpec],
    server_allow_entries: &[String],
) -> Result<String> {
    let entries = credentials
        .iter()
        .filter(|c| c.proxy_managed)
        .map(|c| CredentialEntry {
            service: c.service_id.clone(),
            description: match &c.source {
                CredentialSource::VaultSecret(secret_name) => format!(
                    "Coyote vault secret '{}', used by MCP server(s) {}",
                    secret_name,
                    quoted_list(&c.servers)
                ),
                CredentialSource::McpOAuth { server } => {
                    format!("Coyote OAuth token of MCP server '{server}'")
                }
            },
            api_key: ApiKey {
                name: c.env_var.clone(),
                proxy_managed: c.proxy_managed,
                inject: c.inject.clone(),
            },
        })
        .collect();

    let mut allow_entries: Vec<String> = server_allow_entries.to_vec();
    for credential in credentials.iter().filter(|c| !c.proxy_managed) {
        allow_entries.extend(credential.custom_allow_entries.iter().cloned());
    }

    render_mixin_document(
        "Auto-generated by Coyote at launch: allows network egress to the user's remote MCP \
         servers and declares their credentials so Docker Sandboxes binds them (bindings are \
         approved on first interactive run). Proxy-injectable values are pre-seeded from \
         Coyote's vault via `sbx secret set`; the remaining secrets are provisioned as \
         placeholder-based custom secrets via `sbx secret set-custom`.",
        entries,
        &allow_entries,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Map, json};

    fn servers(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    fn vault(name: &str) -> CredentialSource {
        CredentialSource::VaultSecret(name.to_string())
    }

    fn oauth(server: &str) -> CredentialSource {
        CredentialSource::McpOAuth {
            server: server.to_string(),
        }
    }

    fn oauth_set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn secret_service_id_lowercases_and_dashes() {
        assert_eq!(secret_service_id("GITHUB_PAT"), "github-pat");
    }

    #[test]
    fn secret_service_id_collapses_and_trims() {
        assert_eq!(secret_service_id("__My..Token__"), "my-token");
    }

    #[test]
    fn secret_service_id_truncates_without_trailing_dash() {
        let long = format!("{}-{}", "a".repeat(62), "b".repeat(10));

        let id = secret_service_id(&long);

        assert_eq!(id.len(), 62, "trailing dash at char 63 must be dropped");
        assert!(!id.ends_with('-'));
    }

    #[test]
    fn secret_service_id_all_invalid_yields_empty() {
        assert_eq!(secret_service_id("..."), "");
    }

    #[test]
    fn sandbox_secret_env_var_uppercases_and_underscores() {
        assert_eq!(
            sandbox_secret_env_var("GITHUB_PAT"),
            "COYOTE_SECRET_GITHUB_PAT"
        );
        assert_eq!(
            sandbox_secret_env_var("notion-token"),
            "COYOTE_SECRET_NOTION_TOKEN"
        );
    }

    #[test]
    fn mcp_oauth_service_id_prefixes_and_normalises_the_server_name() {
        assert_eq!(mcp_oauth_service_id("github"), "coyote-mcp-oauth-github");
        assert_eq!(
            mcp_oauth_service_id("My.Server"),
            "coyote-mcp-oauth-my-server"
        );
    }

    #[test]
    fn mcp_oauth_service_id_truncates_long_server_names_without_trailing_dash() {
        let server = format!("{}-{}", "a".repeat(45), "b".repeat(24));
        assert_eq!(server.len(), 70, "precondition");

        let id = mcp_oauth_service_id(&server);

        assert!(id.len() <= 63, "{id} is {} chars", id.len());
        assert!(!id.ends_with('-'));
        assert!(id.starts_with("coyote-mcp-oauth-"));
    }

    #[test]
    fn mcp_oauth_env_var_uppercases_and_underscores_the_server_name() {
        assert_eq!(mcp_oauth_env_var("my-server"), "COYOTE_MCP_OAUTH_MY_SERVER");
    }

    #[test]
    fn collects_every_placeholder_not_just_the_first() {
        let servers = servers(json!({
            "multi": {
                "command": "run",
                "args": ["--token", "{{TOKEN_A}}"],
                "env": {
                    "FIRST": "{{TOKEN_B}}",
                    "COMBINED": "{{TOKEN_C}}:{{TOKEN_D}}"
                }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        let sources: Vec<&CredentialSource> = creds.iter().map(|c| &c.source).collect();

        assert_eq!(
            sources,
            vec![
                &vault("TOKEN_A"),
                &vault("TOKEN_B"),
                &vault("TOKEN_C"),
                &vault("TOKEN_D")
            ]
        );
        assert!(creds.iter().all(|c| !c.proxy_managed));
    }

    #[test]
    fn bearer_authorization_header_is_proxy_managed_as_header_plus_format() {
        let servers = servers(json!({
            "github": {
                "url": "https://api.githubcopilot.com/mcp/",
                "headers": { "Authorization": "Bearer {{GITHUB_PAT}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        assert_eq!(creds.len(), 1);
        let cred = &creds[0];
        assert_eq!(cred.service_id, "github-pat");
        assert_eq!(cred.env_var, "COYOTE_SECRET_GITHUB_PAT");
        assert!(cred.proxy_managed);
        assert!(
            cred.custom_hosts.is_empty(),
            "proxy-managed credentials are provisioned via `sbx secret set`, \
             not set-custom, so they carry no custom hosts"
        );
        assert_eq!(
            cred.inject,
            vec![InjectRule {
                domain: "api.githubcopilot.com".to_string(),
                header: "Authorization".to_string(),
                format: "Bearer %s".to_string(),
            }]
        );
    }

    #[test]
    fn custom_header_becomes_format_rule() {
        let servers = servers(json!({
            "notion": {
                "url": "https://mcp.notion.com/sse",
                "headers": { "X-Api-Key": "token {{notion-token}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 1);
        assert!(creds[0].proxy_managed);
        assert_eq!(
            creds[0].inject,
            vec![InjectRule {
                domain: "mcp.notion.com".to_string(),
                header: "X-Api-Key".to_string(),
                format: "token %s".to_string(),
            }]
        );
    }

    #[test]
    fn lowercase_bearer_prefix_is_proxy_managed() {
        let servers = servers(json!({
            "svc": {
                "url": "https://api.example.com/mcp",
                "headers": { "authorization": "bearer {{KEY}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 1);
        assert!(creds[0].proxy_managed);
        assert_eq!(creds[0].inject[0].header, "Authorization");
        assert_eq!(creds[0].inject[0].format, "Bearer %s");
    }

    #[test]
    fn non_default_https_port_is_proxy_managed_with_port_in_domain() {
        let servers = servers(json!({
            "svc": {
                "url": "https://api.example.com:8443/mcp",
                "headers": { "Authorization": "Bearer {{KEY}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 1);
        assert!(creds[0].proxy_managed);
        assert_eq!(
            creds[0].inject,
            vec![InjectRule {
                domain: "api.example.com:8443".to_string(),
                header: "Authorization".to_string(),
                format: "Bearer %s".to_string(),
            }]
        );
    }

    #[test]
    fn port_inject_domain_is_included_in_rendered_allow_list() {
        let servers = servers(json!({
            "svc": {
                "url": "https://api.example.com:8443/mcp",
                "headers": { "Authorization": "Bearer {{KEY}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        let allow = collect_server_allow_entries(&servers);
        let yaml = render_mixin_yaml(&creds, &allow).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(
            value["capabilities"][0]["type"].as_str(),
            Some(CAP_NETWORK_POLICY)
        );
        let rendered_allow = value["capabilities"][0]["config"]["runtime"]["allow"]
            .as_sequence()
            .unwrap();

        assert_eq!(
            rendered_allow
                .iter()
                .filter(|v| v.as_str() == Some("api.example.com:8443"))
                .count(),
            1,
            "host:port must appear exactly once (inject domain deduped against server allow entry)"
        );
    }

    #[test]
    fn explicit_default_port_is_omitted_from_domain() {
        let servers = servers(json!({
            "svc": {
                "url": "https://api.example.com:443/mcp",
                "headers": { "Authorization": "Bearer {{KEY}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds[0].inject[0].domain, "api.example.com");
    }

    #[test]
    fn multi_placeholder_header_falls_back_to_env() {
        let servers = servers(json!({
            "svc": {
                "url": "https://api.example.com/mcp",
                "headers": { "Authorization": "Basic {{USER}}:{{PASS}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 2);
        assert!(creds.iter().all(|c| !c.proxy_managed));
        assert!(creds.iter().all(|c| c.inject.is_empty()));
    }

    #[test]
    fn percent_in_header_remainder_falls_back_to_env() {
        let servers = servers(json!({
            "svc": {
                "url": "https://api.example.com/mcp",
                "headers": { "X-Key": "100%-{{KEY}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert!(!creds[0].proxy_managed);
    }

    #[test]
    fn non_https_url_falls_back_to_env() {
        let servers = servers(json!({
            "svc": {
                "url": "http://api.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert!(!creds[0].proxy_managed);
    }

    #[test]
    fn url_placeholder_is_env_based() {
        let servers = servers(json!({
            "svc": { "url": "https://api.example.com/mcp?key={{KEY}}" }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds[0].source, vault("KEY"));
        assert!(!creds[0].proxy_managed);
    }

    #[test]
    fn env_occurrence_in_another_server_demotes_proxy_managed() {
        let servers = servers(json!({
            "remote": {
                "url": "https://api.example.com/mcp",
                "headers": { "Authorization": "Bearer {{SHARED}}" }
            },
            "local": {
                "command": "run",
                "env": { "SHARED": "{{SHARED}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 1);
        assert!(!creds[0].proxy_managed);
        assert!(creds[0].inject.is_empty());
        assert_eq!(creds[0].servers, vec!["local", "remote"]);
    }

    #[test]
    fn identical_inject_rules_across_servers_are_deduped() {
        let servers = servers(json!({
            "a": {
                "url": "https://api.example.com/one",
                "headers": { "Authorization": "Bearer {{KEY}}" }
            },
            "b": {
                "url": "https://api.example.com/two",
                "headers": { "Authorization": "Bearer {{KEY}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 1);
        assert!(creds[0].proxy_managed);
        assert_eq!(creds[0].inject.len(), 1);
    }

    #[test]
    fn same_domain_different_secrets_demotes_both_to_env() {
        let servers = servers(json!({
            "github-personal": {
                "url": "https://api.githubcopilot.com/mcp/",
                "headers": { "Authorization": "Bearer {{GITHUB_PAT_PERSONAL}}" }
            },
            "github-work": {
                "url": "https://api.githubcopilot.com/mcp/",
                "headers": { "Authorization": "Bearer {{GITHUB_PAT_WORK}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 2);
        assert!(
            creds.iter().all(|c| !c.proxy_managed),
            "secrets sharing an inject domain must both fall back to env"
        );
        assert!(creds.iter().all(|c| c.inject.is_empty()));
        assert!(
            creds
                .iter()
                .all(|c| c.custom_hosts == vec!["api.githubcopilot.com".to_string()]),
            "demoted secrets must derive their set-custom targets from the server url"
        );
    }

    #[test]
    fn slot_conflict_demotes_secret_on_all_its_domains() {
        let servers = servers(json!({
            "a-shared": {
                "url": "https://shared.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY_A}}" }
            },
            "a-solo": {
                "url": "https://solo.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY_A}}" }
            },
            "b-shared": {
                "url": "https://shared.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY_B}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 2);
        assert!(
            creds
                .iter()
                .all(|c| !c.proxy_managed && c.inject.is_empty()),
            "a secret demoted by a slot conflict must lose ALL its inject rules, \
             not just the conflicting one"
        );
    }

    #[test]
    fn different_headers_on_same_domain_stay_proxy_managed() {
        let servers = servers(json!({
            "svc": {
                "url": "https://api.example.com/mcp",
                "headers": {
                    "Authorization": "Bearer {{KEY_A}}",
                    "X-Api-Key": "{{KEY_B}}"
                }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        assert_eq!(creds.len(), 2);
        assert!(
            creds.iter().all(|c| c.proxy_managed),
            "the kit spec allows multiple credentials per domain when they target \
             different headers; neither secret may be demoted"
        );
        let a = creds.iter().find(|c| c.source == vault("KEY_A")).unwrap();
        assert_eq!(a.inject[0].header, "Authorization");
        assert_eq!(a.inject[0].format, "Bearer %s");
        let b = creds.iter().find(|c| c.source == vault("KEY_B")).unwrap();
        assert_eq!(b.inject[0].header, "X-Api-Key");
    }

    #[test]
    fn bearer_rewrite_conflicts_with_explicit_authorization_header() {
        let servers = servers(json!({
            "bearer-style": {
                "url": "https://api.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY_A}}" }
            },
            "token-style": {
                "url": "https://api.example.com/mcp",
                "headers": { "authorization": "token {{KEY_B}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();

        assert_eq!(creds.len(), 2);
        assert!(
            creds
                .iter()
                .all(|c| !c.proxy_managed && c.inject.is_empty()),
            "a bearer rewrite writes the Authorization header, so it must \
             conflict with any other (case-insensitive) Authorization rule"
        );
    }

    #[test]
    fn env_based_secret_header_occurrence_demotes_injectable_sharer() {
        let servers = servers(json!({
            "remote": {
                "url": "https://api.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY_A}}" }
            },
            "remote-twin": {
                "url": "https://api.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY_B}}" }
            },
            "local": {
                "command": "run",
                "env": { "KEY_B": "{{KEY_B}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        assert_eq!(creds.len(), 2);
        let a = creds.iter().find(|c| c.source == vault("KEY_A")).unwrap();
        assert!(
            !a.proxy_managed && a.inject.is_empty(),
            "KEY_B is env-based, but its header occurrence on the shared domain \
             must still demote KEY_A — the proxy would rewrite KEY_B's requests too"
        );
    }

    #[test]
    fn unsanitizable_secret_name_is_an_error() {
        let servers = servers(json!({
            "svc": { "env": { "KEY": "{{...}}" } }
        }));

        let err = collect_credentials(&servers, &BTreeSet::new())
            .unwrap_err()
            .to_string();

        assert!(err.contains("empty sbx service id"), "got: {err}");
    }

    #[test]
    fn colliding_sanitized_secret_names_are_an_error() {
        let servers = servers(json!({
            "svc": { "env": { "A": "{{MY_KEY}}", "B": "{{my-key}}" } }
        }));

        let err = collect_credentials(&servers, &BTreeSet::new())
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("'MY_KEY'") && err.contains("'my-key'"),
            "error must name both secrets, got: {err}"
        );
        assert!(
            err.contains("service id 'my-key'"),
            "error must name the colliding service id, got: {err}"
        );
    }

    #[test]
    fn rendered_mixin_declares_proxy_managed_credential_and_network_policy() {
        let servers = servers(json!({
            "github": {
                "url": "https://api.githubcopilot.com/mcp/",
                "headers": { "Authorization": "Bearer {{GITHUB_PAT}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        let yaml = render_mixin_yaml(&creds, &[]).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(yaml.lines().next(), Some(SYNTAX_LINE));
        assert_eq!(value["schemaVersion"].as_str(), Some(SCHEMA_VERSION));
        assert_eq!(value["kind"].as_str(), Some(KIND_MIXIN));
        assert!(
            value.get("name").is_none(),
            "the kit handle comes from the directory name, not the document"
        );
        assert!(!yaml.contains("scheme"), "{yaml}");

        let policy = &value["capabilities"][0];
        assert_eq!(policy["type"].as_str(), Some(CAP_NETWORK_POLICY));
        assert_eq!(
            policy["config"]["runtime"]["allow"][0].as_str(),
            Some("api.githubcopilot.com")
        );

        let cred = &value["capabilities"][1];
        assert_eq!(cred["type"].as_str(), Some(CAP_CREDENTIAL));
        assert_eq!(cred["optional"].as_bool(), Some(true));
        let description = cred["description"].as_str().unwrap();
        assert!(
            description.contains("'GITHUB_PAT'") && description.contains("'github'"),
            "binding-prompt description must name the vault secret and its server(s), got: {description}"
        );
        assert!(
            cred["config"].get("description").is_none(),
            "strict decoding rejects a description inside config"
        );
        assert_eq!(cred["config"]["service"].as_str(), Some("github-pat"));
        assert_eq!(cred["config"]["phase"].as_str(), Some("runtime"));
        let api_key = &cred["config"]["apiKey"];
        assert_eq!(api_key["name"].as_str(), Some("COYOTE_SECRET_GITHUB_PAT"));
        assert_eq!(api_key["proxyManaged"].as_bool(), Some(true));
        let inject = &api_key["inject"][0];
        assert_eq!(inject["domain"].as_str(), Some("api.githubcopilot.com"));
        assert_eq!(inject["header"].as_str(), Some("Authorization"));
        assert_eq!(inject["format"].as_str(), Some("Bearer %s"));
        assert!(inject.get("scheme").is_none());

        assert_eq!(
            value["capabilities"].as_sequence().map(Vec::len),
            Some(2),
            "one network policy plus one credential"
        );
    }

    #[test]
    fn rendered_mixin_drops_env_based_credentials() {
        let servers = servers(json!({
            "local": { "command": "run", "env": { "KEY": "{{NOTION_TOKEN}}" } }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        assert_eq!(creds.len(), 1);
        assert!(!creds[0].proxy_managed, "precondition");
        assert!(
            creds[0].custom_hosts.is_empty(),
            "a stdio server with no URLs anywhere yields no derivable hosts"
        );

        let yaml = render_mixin_yaml(&creds, &[]).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        assert!(
            value.get("capabilities").is_none(),
            "sbx does not materialize env vars for proxyManaged:false mixin \
             credentials; declaring them would be dead config, and with no \
             hosts there is no network policy either"
        );
    }

    #[test]
    fn rendered_mixin_passes_the_v3_mixin_validator() {
        struct TempRoot(std::path::PathBuf);
        impl Drop for TempRoot {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }

        let servers = servers(json!({
            "github": {
                "url": "https://api.githubcopilot.com/mcp/",
                "headers": { "Authorization": "Bearer {{GITHUB_PAT}}" }
            },
            "other": {
                "url": "https://other.example.com:8443/",
                "headers": { "X-Api-Key": "{{OTHER}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        assert_eq!(creds.len(), 2);
        assert!(creds.iter().all(|c| c.proxy_managed), "precondition");
        let allow = collect_server_allow_entries(&servers);
        let yaml = render_mixin_yaml(&creds, &allow).unwrap();

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = TempRoot(
            std::env::temp_dir().join(format!("coyote-mcp-render-{}-{nanos}", std::process::id())),
        );
        let dir = root.0.join(MCP_MIXIN_NAME);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("{MCP_MIXIN_NAME}.yaml")), &yaml).unwrap();

        let kit = crate::sandbox::kit::load(&dir)
            .unwrap_or_else(|err| panic!("rendered mixin failed to load: {err:#}\n{yaml}"));
        assert_eq!(kit.handle, MCP_MIXIN_NAME);
        if let Err(err) = kit.check_mixin() {
            panic!("rendered mixin failed the v3 mixin check: {err:#}\n{yaml}");
        }
    }

    #[test]
    fn hosts_in_text_extracts_hosts_and_strips_ports() {
        assert_eq!(
            hosts_in_text("https://api.example.com:8443/v1"),
            BTreeSet::from(["api.example.com".to_string()])
        );
        assert_eq!(
            hosts_in_text("see http://a.example.com/x and https://b.example.com/y"),
            BTreeSet::from(["a.example.com".to_string(), "b.example.com".to_string()])
        );
        assert_eq!(
            hosts_in_text("https://api.example.com/mcp?key={{KEY}}"),
            BTreeSet::from(["api.example.com".to_string()])
        );
        assert!(hosts_in_text("ws://sock.example.com/mcp").is_empty());
        assert!(hosts_in_text("qdrant.example.com:6333").is_empty());
        assert!(hosts_in_text("https://[::1]:8443/mcp").is_empty());
        assert!(hosts_in_text("httpserver is not a scheme").is_empty());
    }

    #[test]
    fn hosts_in_text_terminates_urls_at_punctuation() {
        assert_eq!(
            hosts_in_text("https://a.example.com,https://b.example.com;https://c.example.com"),
            BTreeSet::from([
                "a.example.com".to_string(),
                "b.example.com".to_string(),
                "c.example.com".to_string()
            ])
        );
        assert_eq!(
            hosts_in_text("(see https://docs.example.com)"),
            BTreeSet::from(["docs.example.com".to_string()])
        );
    }

    #[test]
    fn server_secret_hosts_unions_url_host_and_scraped_urls() {
        let server = json!({
            "command": "run",
            "args": ["--endpoint", "https://api.vendor.example/v2"],
            "env": { "BASE_URL": "http://internal.example.com:8080/api" }
        });

        let hosts = server_secret_hosts(&server);

        assert_eq!(
            hosts.targets,
            BTreeSet::from([
                "api.vendor.example".to_string(),
                "internal.example.com".to_string()
            ]),
            "set-custom targets are port-stripped"
        );
        assert_eq!(
            hosts.allow_entries,
            BTreeSet::from([
                "api.vendor.example".to_string(),
                "internal.example.com:8080".to_string()
            ]),
            "allow entries keep non-default ports so the hosts stay reachable"
        );
    }

    #[test]
    fn server_secret_hosts_includes_non_http_url_host() {
        let server = json!({ "url": "ws://sock.example.com/mcp" });

        let hosts = server_secret_hosts(&server);

        assert_eq!(
            hosts.targets,
            BTreeSet::from(["sock.example.com".to_string()])
        );
        assert!(
            hosts.allow_entries.is_empty(),
            "non-http(s) urls have no spelling in the allow grammar"
        );
    }

    #[test]
    fn server_secret_hosts_skips_placeholder_hosts() {
        let server = json!({
            "url": "https://{{TENANT}}.example.com/mcp",
            "env": { "API_URL": "https://{{REGION}}.api.example.com/v1" }
        });

        let hosts = server_secret_hosts(&server);

        assert!(
            hosts.targets.is_empty() && hosts.allow_entries.is_empty(),
            "a host containing an unresolved placeholder must never reach \
             set-custom argv or the mixin allow list: {hosts:?}"
        );
    }

    #[test]
    fn demoted_credential_hosts_are_unioned_into_allow() {
        let servers = servers(json!({
            "local": {
                "command": "run",
                "env": {
                    "KEY": "{{TOKEN}}",
                    "API_URL": "https://api.internal.example.com:8443/v1"
                }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        assert_eq!(creds.len(), 1);
        assert!(!creds[0].proxy_managed, "precondition");
        assert_eq!(
            creds[0].custom_hosts,
            vec!["api.internal.example.com".to_string()]
        );
        assert_eq!(
            creds[0].custom_allow_entries,
            vec!["api.internal.example.com:8443".to_string()],
            "allow entries keep the port that set-custom targets must strip"
        );

        let yaml = render_mixin_yaml(&creds, &[]).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(value["capabilities"].as_sequence().map(Vec::len), Some(1));
        assert_eq!(
            value["capabilities"][0]["config"]["runtime"]["allow"][0].as_str(),
            Some("api.internal.example.com:8443"),
            "a demoted credential's derived hosts must still be reachable"
        );
    }

    #[test]
    fn rendered_mixin_is_deterministic() {
        let servers = servers(json!({
            "b": {
                "url": "https://b.example.com/mcp",
                "headers": { "Authorization": "Bearer {{ZULU}}" }
            },
            "a": {
                "url": "https://a.example.com/mcp",
                "headers": { "Authorization": "Bearer {{ALPHA}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        let services: Vec<&str> = creds.iter().map(|c| c.service_id.as_str()).collect();

        assert_eq!(services, vec!["alpha", "zulu"]);
        assert_eq!(
            render_mixin_yaml(&creds, &[]).unwrap(),
            render_mixin_yaml(&creds, &[]).unwrap()
        );
    }

    #[test]
    fn allow_entry_for_url_formats() {
        assert_eq!(
            allow_entry_for_url("https://api.example.com/mcp"),
            Some("api.example.com".to_string())
        );
        assert_eq!(
            allow_entry_for_url("https://api.example.com:443/mcp"),
            Some("api.example.com".to_string())
        );
        assert_eq!(
            allow_entry_for_url("https://api.example.com:8443/mcp"),
            Some("api.example.com:8443".to_string())
        );
        assert_eq!(
            allow_entry_for_url("http://api.example.com/mcp"),
            Some("api.example.com:80".to_string())
        );
        assert_eq!(allow_entry_for_url("ws://api.example.com/mcp"), None);
        assert_eq!(allow_entry_for_url("https://[::1]:8443/mcp"), None);
        assert_eq!(allow_entry_for_url("not a url"), None);
    }

    #[test]
    fn collect_server_allow_entries_covers_secretless_servers_and_dedupes() {
        let servers = servers(json!({
            "no-secret": { "url": "https://open.example.com/mcp" },
            "no-secret-twin": { "url": "https://open.example.com/mcp" },
            "with-secret": {
                "url": "https://api.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY}}" }
            },
            "stdio": { "command": "uvx", "args": ["some-mcp-server"] }
        }));

        assert_eq!(
            collect_server_allow_entries(&servers),
            vec![
                "api.example.com".to_string(),
                "open.example.com".to_string()
            ]
        );
    }

    #[test]
    fn demoted_secret_server_domain_stays_in_allow() {
        let servers = servers(json!({
            "a": {
                "url": "https://shared.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY_A}}" }
            },
            "b": {
                "url": "https://shared.example.com/mcp",
                "headers": { "Authorization": "Bearer {{KEY_B}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        assert!(creds.iter().all(|c| !c.proxy_managed), "precondition");

        let entries = collect_server_allow_entries(&servers);
        let yaml = render_mixin_yaml(&creds, &entries).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(
            value["capabilities"][0]["config"]["runtime"]["allow"][0].as_str(),
            Some("shared.example.com"),
            "demoting a credential must not cut the server's egress"
        );
    }

    #[test]
    fn mixin_with_no_credentials_still_declares_network_allow() {
        let servers = servers(json!({
            "open": { "url": "https://open.example.com/mcp" }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        assert!(creds.is_empty(), "precondition: no secrets referenced");

        let entries = collect_server_allow_entries(&servers);
        let yaml = render_mixin_yaml(&creds, &entries).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        assert!(
            value["capabilities"]
                .as_sequence()
                .unwrap()
                .iter()
                .all(|cap| cap["type"].as_str() == Some(CAP_NETWORK_POLICY)),
            "no secrets means no credential capability"
        );
        assert_eq!(
            value["capabilities"][0]["config"]["runtime"]["allow"][0].as_str(),
            Some("open.example.com")
        );
    }

    #[test]
    fn vault_credential_description_and_mixin_description_are_pinned() {
        let servers = servers(json!({
            "github": {
                "url": "https://api.githubcopilot.com/mcp/",
                "headers": { "Authorization": "Bearer {{GITHUB_PAT}}" }
            }
        }));

        let creds = collect_credentials(&servers, &BTreeSet::new()).unwrap();
        let yaml = render_mixin_yaml(&creds, &[]).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        assert_eq!(
            value["capabilities"][1]["description"].as_str(),
            Some("Coyote vault secret 'GITHUB_PAT', used by MCP server(s) 'github'"),
            "the description is hashed into the mixin drift check; changing it \
             re-prompts every existing sandbox"
        );
        assert_eq!(
            value["description"].as_str(),
            Some(
                "Auto-generated by Coyote at launch: allows network egress to the user's \
                 remote MCP servers and declares their credentials so Docker Sandboxes binds \
                 them (bindings are approved on first interactive run). Proxy-injectable \
                 values are pre-seeded from Coyote's vault via `sbx secret set`; the \
                 remaining secrets are provisioned as placeholder-based custom secrets via \
                 `sbx secret set-custom`."
            )
        );
    }

    #[test]
    fn oauth_server_yields_a_proxy_managed_bearer_credential() {
        let servers = servers(json!({
            "notion": { "type": "http", "url": "https://mcp.notion.com/mcp" }
        }));

        let creds = collect_credentials(&servers, &oauth_set(&["notion"])).unwrap();

        assert_eq!(creds.len(), 1);
        let cred = &creds[0];
        assert_eq!(cred.source, oauth("notion"));
        assert_eq!(cred.service_id, "coyote-mcp-oauth-notion");
        assert_eq!(cred.env_var, "COYOTE_MCP_OAUTH_NOTION");
        assert!(cred.proxy_managed);
        assert_eq!(
            cred.inject,
            vec![InjectRule {
                domain: "mcp.notion.com".to_string(),
                header: "Authorization".to_string(),
                format: "Bearer %s".to_string(),
            }]
        );
        assert!(cred.custom_hosts.is_empty() && cred.custom_allow_entries.is_empty());
        assert_eq!(cred.servers, vec!["notion"]);
    }

    #[test]
    fn oauth_credential_is_described_as_the_servers_oauth_token() {
        let servers = servers(json!({
            "notion": { "url": "https://mcp.notion.com/mcp" }
        }));

        let creds = collect_credentials(&servers, &oauth_set(&["notion"])).unwrap();
        let yaml = render_mixin_yaml(&creds, &[]).unwrap();
        let value: serde_yaml::Value = serde_yaml::from_str(&yaml).unwrap();

        let cred = &value["capabilities"][1];
        assert_eq!(cred["type"].as_str(), Some(CAP_CREDENTIAL));
        assert_eq!(
            cred["description"].as_str(),
            Some("Coyote OAuth token of MCP server 'notion'")
        );
        assert_eq!(
            cred["config"]["service"].as_str(),
            Some("coyote-mcp-oauth-notion")
        );
        assert_eq!(
            cred["config"]["apiKey"]["name"].as_str(),
            Some("COYOTE_MCP_OAUTH_NOTION")
        );
    }

    #[test]
    fn oauth_server_with_an_http_url_is_skipped_with_a_warning() {
        let jetbrains = json!({ "type": "http", "url": "http://127.0.0.1:64342/stream" });
        let servers = servers(json!({ "jetbrains": jetbrains }));

        let creds = collect_credentials(&servers, &oauth_set(&["jetbrains"])).unwrap();

        assert!(creds.is_empty(), "{creds:?}");
        let Err(warning) = oauth_scope("jetbrains", &jetbrains) else {
            panic!("an http URL must not yield an OAuth scope");
        };
        assert_eq!(
            warning,
            "MCP server 'jetbrains' uses a non-https URL; the sandbox proxy only injects \
             over HTTPS, so its OAuth token is not provisioned"
        );
    }

    #[test]
    fn oauth_server_of_type_http_with_an_https_url_is_provisioned() {
        let servers = servers(json!({
            "kong-konnect-prod": { "type": "http", "url": "https://us.mcp.konghq.com/" }
        }));

        let creds = collect_credentials(&servers, &oauth_set(&["kong-konnect-prod"])).unwrap();

        assert_eq!(creds.len(), 1);
        assert_eq!(creds[0].source, oauth("kong-konnect-prod"));
        assert!(creds[0].proxy_managed);
        assert_eq!(creds[0].inject[0].domain, "us.mcp.konghq.com");
    }

    #[test]
    fn oauth_server_with_a_placeholder_host_is_skipped_with_a_warning() {
        let tenant = json!({ "url": "https://{{TENANT}}.example.com/mcp" });
        let servers = servers(json!({ "tenant": tenant }));

        let creds = collect_credentials(&servers, &oauth_set(&["tenant"])).unwrap();

        assert!(
            creds.iter().all(|c| c.source != oauth("tenant")),
            "{creds:?}"
        );
        let Err(warning) = oauth_scope("tenant", &tenant) else {
            panic!("a placeholder host must not yield an OAuth scope");
        };
        assert!(warning.contains("'tenant'"), "{warning}");
    }

    fn demoted_oauth_warnings(url: &str) -> Vec<String> {
        let servers = servers(json!({
            "h-prod": { "type": "http", "url": url },
            "h-staging": { "type": "http", "url": url }
        }));
        let mut warnings = Vec::new();
        let credentials = collect_credentials_with(
            &servers,
            &oauth_set(&["h-prod", "h-staging"]),
            &mut |warning| warnings.push(warning.to_string()),
        )
        .unwrap();
        assert!(credentials.iter().all(|c| !c.proxy_managed));
        warnings
    }

    #[test]
    fn a_demoted_oauth_credential_on_a_non_default_port_warns_that_the_port_is_dropped() {
        let warnings = demoted_oauth_warnings("https://h.example:8443/mcp");

        let Some(warning) = warnings
            .iter()
            .find(|w| w.contains("'h-prod'") && w.contains("on any port"))
        else {
            panic!("no port warning names 'h-prod': {warnings:?}");
        };

        assert!(warning.contains("h.example:8443"), "{warning}");
        assert!(
            warning.contains("sent to h.example on any port"),
            "{warning}"
        );
        assert_eq!(
            warning,
            "Warning: the OAuth token for MCP server 'h-prod' (h.example:8443) will be sent to \
             h.example on any port, because sbx custom-secret targets cannot carry a port."
        );
    }

    #[test]
    fn a_demoted_oauth_credential_on_the_default_port_does_not_warn() {
        let warnings = demoted_oauth_warnings("https://h.example/mcp");

        assert!(
            !warnings.iter().any(|w| w.contains("on any port")),
            "{warnings:?}"
        );
    }

    #[test]
    fn oauth_server_missing_from_the_config_is_ignored() {
        let servers = servers(json!({
            "notion": { "url": "https://mcp.notion.com/mcp" }
        }));

        let creds = collect_credentials(&servers, &oauth_set(&["removed-server"])).unwrap();

        assert!(creds.is_empty(), "{creds:?}");
    }

    #[test]
    fn two_oauth_servers_on_one_host_are_both_demoted_to_custom() {
        let servers = servers(json!({
            "kong-konnect-prod": { "type": "http", "url": "https://us.mcp.konghq.com/" },
            "kong-konnect-staging": { "type": "http", "url": "https://us.mcp.konghq.com/" }
        }));

        let creds = collect_credentials(
            &servers,
            &oauth_set(&["kong-konnect-prod", "kong-konnect-staging"]),
        )
        .unwrap();

        assert_eq!(creds.len(), 2);
        for cred in &creds {
            assert!(!cred.proxy_managed && cred.inject.is_empty(), "{cred:?}");
            assert_eq!(cred.custom_hosts, vec!["us.mcp.konghq.com"]);
            assert_eq!(cred.custom_allow_entries, vec!["us.mcp.konghq.com"]);
        }
    }

    #[test]
    fn oauth_server_and_vault_bearer_header_on_one_host_demote_each_other() {
        let servers = servers(json!({
            "kong-konnect-prod": { "type": "http", "url": "https://us.mcp.konghq.com/" },
            "kong-pat": {
                "url": "https://us.mcp.konghq.com/",
                "headers": { "Authorization": "Bearer {{KONG_PAT}}" }
            }
        }));

        let creds = collect_credentials(&servers, &oauth_set(&["kong-konnect-prod"])).unwrap();

        assert_eq!(creds.len(), 2);
        assert!(
            creds
                .iter()
                .all(|c| !c.proxy_managed && c.inject.is_empty()),
            "{creds:?}"
        );
        let oauth_cred = creds
            .iter()
            .find(|c| c.source == oauth("kong-konnect-prod"))
            .unwrap();
        assert_eq!(oauth_cred.custom_hosts, vec!["us.mcp.konghq.com"]);
        let vault_cred = creds
            .iter()
            .find(|c| c.source == vault("KONG_PAT"))
            .unwrap();
        assert_eq!(vault_cred.custom_hosts, vec!["us.mcp.konghq.com"]);
        assert_eq!(vault_cred.servers, vec!["kong-pat"]);
    }

    #[test]
    fn demoted_oauth_credential_hosts_ignore_urls_scraped_from_the_server_config() {
        let servers = servers(json!({
            "kong-konnect-prod": {
                "type": "http",
                "url": "https://us.mcp.konghq.com/",
                "args": ["--proxy", "https://proxy.example.net/"],
                "env": {
                    "TOKEN": "{{X}}",
                    "API_URL": "https://api.other.example/v1"
                },
                "headers": { "X-Debug-Url": "https://debug.example.org/" }
            },
            "kong-konnect-staging": { "type": "http", "url": "https://us.mcp.konghq.com/" }
        }));

        let creds = collect_credentials(
            &servers,
            &oauth_set(&["kong-konnect-prod", "kong-konnect-staging"]),
        )
        .unwrap();

        let vault_cred = creds.iter().find(|c| c.source == vault("X")).unwrap();
        assert!(
            vault_cred
                .custom_hosts
                .contains(&"proxy.example.net".to_string()),
            "precondition: the server's scraped hosts exist: {vault_cred:?}"
        );
        let oauth_cred = creds
            .iter()
            .find(|c| c.source == oauth("kong-konnect-prod"))
            .unwrap();
        assert!(!oauth_cred.proxy_managed, "precondition");
        assert_eq!(oauth_cred.custom_hosts, vec!["us.mcp.konghq.com"]);
        assert_eq!(oauth_cred.custom_allow_entries, vec!["us.mcp.konghq.com"]);
    }

    #[test]
    fn demoted_oauth_credential_never_targets_the_wildcard_host() {
        use crate::sandbox::{CustomSecretPlan, CustomSecretValue, custom_secret_targets};

        let servers = servers(json!({
            "kong-konnect-prod": { "type": "http", "url": "https://us.mcp.konghq.com/" },
            "kong-konnect-staging": { "type": "http", "url": "https://us.mcp.konghq.com/" }
        }));
        let creds = collect_credentials(
            &servers,
            &oauth_set(&["kong-konnect-prod", "kong-konnect-staging"]),
        )
        .unwrap();

        for cred in &creds {
            assert!(!cred.proxy_managed, "precondition");
            assert!(!cred.custom_hosts.contains(&"**".to_string()));
            let plan = CustomSecretPlan {
                value: CustomSecretValue::Command("coyote-token-command".to_string()),
                hosts: cred.custom_hosts.iter().cloned().collect(),
                sources: BTreeSet::new(),
            };

            let targets = custom_secret_targets(&plan);

            assert_eq!(targets, Some(vec!["us.mcp.konghq.com".to_string()]));
        }
    }

    #[test]
    fn oauth_server_on_a_non_default_port_keeps_the_port_out_of_its_target_host() {
        let solo = servers(json!({
            "h": { "url": "https://h.example:8443/x" }
        }));
        let creds = collect_credentials(&solo, &oauth_set(&["h"])).unwrap();
        assert_eq!(creds[0].inject, vec![InjectRule::bearer("h.example:8443")]);

        let shared = servers(json!({
            "h": { "url": "https://h.example:8443/x" },
            "h-twin": { "url": "https://h.example:8443/y" }
        }));
        let creds = collect_credentials(&shared, &oauth_set(&["h", "h-twin"])).unwrap();

        assert_eq!(creds.len(), 2);
        for cred in &creds {
            assert!(!cred.proxy_managed, "precondition");
            assert_eq!(cred.custom_hosts, vec!["h.example"]);
            assert_eq!(cred.custom_allow_entries, vec!["h.example:8443"]);
        }
    }

    #[test]
    fn oauth_server_names_colliding_on_service_id_are_an_error() {
        let servers = servers(json!({
            "My.Server": { "url": "https://one.example.com/mcp" },
            "my-server": { "url": "https://two.example.com/mcp" }
        }));

        let err = collect_credentials(&servers, &oauth_set(&["My.Server", "my-server"]))
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            "OAuth token of MCP server 'My.Server' and OAuth token of MCP server \
             'my-server' both sanitize to sbx service id 'coyote-mcp-oauth-my-server'; \
             rename one"
        );
    }

    #[test]
    fn oauth_server_names_differing_past_the_service_id_cap_are_an_error() {
        let first = format!("{}x", "a".repeat(60));
        let second = format!("{}y", "a".repeat(60));
        let servers = Map::from_iter([
            (
                first.clone(),
                json!({ "url": "https://one.example.com/mcp" }),
            ),
            (
                second.clone(),
                json!({ "url": "https://two.example.com/mcp" }),
            ),
        ]);

        let err = collect_credentials(&servers, &oauth_set(&[&first, &second]))
            .unwrap_err()
            .to_string();

        assert!(
            err.contains(&format!("OAuth token of MCP server '{first}'"))
                && err.contains(&format!("OAuth token of MCP server '{second}'")),
            "error must name both servers, got: {err}"
        );
        assert!(err.contains("sbx service id"), "got: {err}");
    }

    #[test]
    fn vault_secret_colliding_with_an_oauth_service_id_is_an_error() {
        let servers = servers(json!({
            "notion": { "url": "https://mcp.notion.com/mcp" },
            "local": { "command": "run", "env": { "KEY": "{{coyote-mcp-oauth-notion}}" } }
        }));

        let err = collect_credentials(&servers, &oauth_set(&["notion"]))
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            "'coyote-mcp-oauth-notion' and OAuth token of MCP server 'notion' both \
             sanitize to sbx service id 'coyote-mcp-oauth-notion'; rename one"
        );
    }
}
