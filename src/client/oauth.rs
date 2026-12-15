use super::access_token::{clear_rejected, is_rejected, is_valid_access_token, set_access_token};
use super::claude_oauth::ClaudeOAuthProvider;
use super::gemini_oauth::GeminiOAuthProvider;
use super::openai_compatible_oauth::OpenAICompatibleOAuthProvider;
use super::openai_oauth::OpenAIOAuthProvider;
use super::{ClientConfig, ProviderModels};
use crate::config::paths;
use crate::events::Origin;
use crate::prompt::{
    NO_HUMAN_FOR_OAUTH, PromptAction, PromptAnswer, PromptRequest, Prompter, Reach, ask,
    require_human,
};
use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::utils::{AbortSignal, wait_abort_signal, wait_user_interrupt};
use anyhow::{Context, Error, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::Utc;
use indexmap::IndexMap;
use reqwest::{Client as ReqwestClient, RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use std::{env, fmt, fs};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync;
use url::Url;
use uuid::Uuid;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TokenRequestFormat {
    Json,
    FormUrlEncoded,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OAuthFlow {
    #[default]
    Pkce,
    ClientCredentials,
    DeviceCode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthConfig {
    pub client_id: String,
    pub token_url: String,
    #[serde(default)]
    pub flow: OAuthFlow,

    pub client_secret: Option<String>,
    pub authorize_url: Option<String>,
    pub redirect_uri: Option<String>,
    pub redirect_port: Option<u16>,
    pub device_authorization_url: Option<String>,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub token_request_format: Option<TokenRequestFormat>,
    pub resource: Option<String>,
    #[serde(default)]
    pub extra_authorize_params: IndexMap<String, String>,
    #[serde(default)]
    pub extra_token_params: IndexMap<String, String>,
    #[serde(default)]
    pub extra_token_headers: IndexMap<String, String>,
    #[serde(default)]
    pub extra_request_headers: IndexMap<String, String>,
    #[serde(default)]
    pub echo_pkce_in_token_exchange: bool,
    #[serde(default)]
    pub use_pkce_in_device_flow: bool,
    #[serde(default = "default_true")]
    pub include_state_in_token_exchange: bool,
}

fn default_true() -> bool {
    true
}

impl OAuthConfig {
    pub fn merge(mut self, override_cfg: OAuthConfig) -> Self {
        self.client_id = override_cfg.client_id;
        self.token_url = override_cfg.token_url;
        self.flow = override_cfg.flow;
        if override_cfg.client_secret.is_some() {
            self.client_secret = override_cfg.client_secret;
        }
        if override_cfg.authorize_url.is_some() {
            self.authorize_url = override_cfg.authorize_url;
        }
        if override_cfg.redirect_uri.is_some() {
            self.redirect_uri = override_cfg.redirect_uri;
        }
        if override_cfg.redirect_port.is_some() {
            self.redirect_port = override_cfg.redirect_port;
        }
        if override_cfg.device_authorization_url.is_some() {
            self.device_authorization_url = override_cfg.device_authorization_url;
        }
        if !override_cfg.scopes.is_empty() {
            self.scopes = override_cfg.scopes;
        }
        if override_cfg.token_request_format.is_some() {
            self.token_request_format = override_cfg.token_request_format;
        }
        if override_cfg.resource.is_some() {
            self.resource = override_cfg.resource;
        }
        if !override_cfg.extra_authorize_params.is_empty() {
            self.extra_authorize_params
                .extend(override_cfg.extra_authorize_params);
        }
        if !override_cfg.extra_token_params.is_empty() {
            self.extra_token_params
                .extend(override_cfg.extra_token_params);
        }
        if !override_cfg.extra_token_headers.is_empty() {
            self.extra_token_headers
                .extend(override_cfg.extra_token_headers);
        }
        if !override_cfg.extra_request_headers.is_empty() {
            self.extra_request_headers
                .extend(override_cfg.extra_request_headers);
        }

        self.echo_pkce_in_token_exchange = override_cfg.echo_pkce_in_token_exchange;
        self.use_pkce_in_device_flow = override_cfg.use_pkce_in_device_flow;
        self.include_state_in_token_exchange = override_cfg.include_state_in_token_exchange;

        self
    }
}

pub trait OAuthProvider: Send + Sync {
    fn provider_name(&self) -> &str;
    fn client_id(&self) -> &str;
    fn authorize_url(&self) -> &str;
    fn token_url(&self) -> &str;
    fn redirect_uri(&self) -> &str;
    fn scopes(&self) -> String;

    fn client_secret(&self) -> Option<&str> {
        None
    }

    fn extra_authorize_params(&self) -> Vec<(&str, &str)> {
        vec![]
    }

    /// RFC 8707 resource indicator identifying the protected resource the
    /// token is for. Sent as the `resource` parameter on authorization
    /// requests (PKCE authorize URL, device-authorization request) and on
    /// every token request routed through `build_token_request`.
    /// An `extra_authorize_params` or `extra_token_params` entry keyed
    /// `resource` takes precedence over this value on its respective
    /// surface.
    fn resource(&self) -> Option<&str> {
        None
    }

    /// Extra form/body parameters appended to every token request routed
    /// through `build_token_request` (authorization-code exchange, refresh,
    /// client_credentials, and device-code polling). Used e.g. for the
    /// RFC 8707 `resource` indicator required by the MCP spec.
    /// NOTE: these are merged AFTER the caller's params and the first-class
    /// `resource()` value, and will overwrite a colliding key; do not
    /// return protocol parameter names (grant_type, client_id, code,
    /// refresh_token, ...).
    fn extra_token_params(&self) -> Vec<(&str, &str)> {
        vec![]
    }

    fn token_request_format(&self) -> TokenRequestFormat {
        TokenRequestFormat::Json
    }

    fn uses_localhost_redirect(&self) -> bool {
        false
    }

    fn extra_token_headers(&self) -> Vec<(&str, &str)> {
        vec![]
    }

    fn extra_request_headers(&self) -> Vec<(&str, &str)> {
        vec![]
    }

    fn fixed_redirect_uri(&self) -> Option<String> {
        None
    }

    fn extract_account_id(&self, _response: &Value) -> Option<String> {
        None
    }

    fn include_state_in_token_exchange(&self) -> bool {
        true
    }

    fn flow(&self) -> OAuthFlow {
        OAuthFlow::Pkce
    }

    fn echo_pkce_in_token_exchange(&self) -> bool {
        false
    }

    fn device_authorization_url(&self) -> Option<&str> {
        None
    }

    fn use_pkce_in_device_flow(&self) -> bool {
        false
    }
    fn requires_issuer_stamp(&self) -> bool {
        false
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: Option<String>,
    pub expires_at: i64,
    #[serde(default)]
    pub account_id: Option<String>,
    /// `"{token_url}|{client_id}"` of the issuing provider, stamped on save.
    /// `None` on files predating the stamp; those are grandfathered.
    #[serde(default)]
    pub issuer: Option<String>,
}

const TOKEN_ENDPOINT_TIMEOUT: Duration = Duration::from_secs(30);

/// The error a sign-in ends with when the user cancels the wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SignInCancelled;

impl fmt::Display for SignInCancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Sign-in cancelled. Nothing was saved.")
    }
}

impl std::error::Error for SignInCancelled {}

/// How a sign-in waits for the user to finish in the browser.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureMode {
    Listener,
    Paste,
    SandboxPaste,
    DeviceCode { code: String, uri: String },
}

#[derive(Debug, Clone)]
pub enum SignInEvent {
    Opened {
        provider: String,
        client: String,
        url: String,
        mode: CaptureMode,
    },
    /// Why a paste could not be read. Never contains the paste itself.
    PasteRejected(String),
    Note(String),
}

/// A front end that draws the sign-in itself. When a [`Prompter`] offers
/// one, the flow reports its steps here instead of printing them, and takes
/// pastes from it while waiting for the browser.
pub trait SignInUi: Send + Sync {
    fn show(&self, event: SignInEvent);

    /// Called once per flow; every paste the user submits arrives on it.
    fn pastes(&self) -> sync::mpsc::UnboundedReceiver<String>;
}

pub async fn run_oauth_flow(
    provider: &dyn OAuthProvider,
    client_name: &str,
    prompter: &dyn Prompter,
    origin: &Origin,
    abort: &AbortSignal,
) -> Result<()> {
    match provider.flow() {
        OAuthFlow::Pkce => run_pkce_flow(provider, client_name, prompter, origin, abort).await,
        OAuthFlow::ClientCredentials => {
            run_client_credentials_flow(provider, client_name).await?;
            println!(
                "Successfully authenticated client '{}' with {} via OAuth (client_credentials). Tokens saved.",
                client_name,
                provider.provider_name()
            );
            Ok(())
        }
        OAuthFlow::DeviceCode => {
            run_device_code_flow(provider, client_name, prompter.sign_in_ui(), abort).await
        }
    }
}

/// A front end that draws the sign-in reads Ctrl+C as a key and trips
/// `abort` itself; a cooked terminal delivers Ctrl+C as SIGINT instead.
async fn wait_for_cancel(abort: &AbortSignal, ui: Option<&dyn SignInUi>) {
    match ui {
        Some(_) => wait_abort_signal(abort).await,
        None => wait_user_interrupt(Some(abort)).await,
    }
}

/// Tests never start a real browser.
#[cfg(not(test))]
fn open_in_browser(url: &str) {
    let _ = open::that(url);
}

#[cfg(test)]
fn open_in_browser(_url: &str) {}

fn build_authorize_url(
    provider: &(impl OAuthProvider + ?Sized),
    redirect_uri: &str,
    code_challenge: &str,
    state: &str,
) -> String {
    let scopes = provider.scopes();
    let mut authorize_url = format!(
        "{}?client_id={}&response_type=code&scope={}&redirect_uri={}&code_challenge={}&code_challenge_method=S256&state={}",
        provider.authorize_url(),
        provider.client_id(),
        urlencoding::encode(&scopes),
        urlencoding::encode(redirect_uri),
        code_challenge,
        state
    );

    let extra_params = provider.extra_authorize_params();
    for (key, value) in &extra_params {
        authorize_url.push_str(&format!(
            "&{}={}",
            urlencoding::encode(key),
            urlencoding::encode(value)
        ));
    }

    if let Some(resource) = provider.resource()
        && !extra_params.iter().any(|(key, _)| *key == "resource")
    {
        authorize_url.push_str(&format!("&resource={}", urlencoding::encode(resource)));
    }

    authorize_url
}

async fn run_pkce_flow(
    provider: &dyn OAuthProvider,
    client_name: &str,
    prompter: &dyn Prompter,
    origin: &Origin,
    abort: &AbortSignal,
) -> Result<()> {
    let random_bytes: [u8; 32] = rand::random::<[u8; 32]>();
    let code_verifier = URL_SAFE_NO_PAD.encode(random_bytes);

    let mut hasher = Sha256::new();
    hasher.update(code_verifier.as_bytes());
    let code_challenge = URL_SAFE_NO_PAD.encode(hasher.finalize());

    let state = Uuid::new_v4().to_string();

    let (redirect_uri, use_callback_listener) = if let Some(fixed) = provider.fixed_redirect_uri() {
        (fixed, true)
    } else if provider.uses_localhost_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let uri = format!("http://127.0.0.1:{port}/callback");
        drop(listener);
        (uri, true)
    } else {
        (provider.redirect_uri().to_string(), false)
    };

    // The paste flows need someone at a terminal; checked before the URL is
    // printed or a browser opened for a sign-in nobody could finish.
    let capture = code_capture(use_callback_listener);
    if capture != CodeCapture::Listener {
        ensure_paste_can_be_asked(prompter, client_name)?;
    }

    let authorize_url = build_authorize_url(provider, &redirect_uri, &code_challenge, &state);

    let ui = prompter.sign_in_ui();
    match ui {
        Some(ui) => ui.show(SignInEvent::Opened {
            provider: provider.provider_name().to_string(),
            client: client_name.to_string(),
            url: authorize_url.clone(),
            mode: capture.mode(),
        }),
        None => {
            println!(
                "\nOpen this URL to authenticate with {} (client '{}'):\n",
                provider.provider_name(),
                client_name
            );
            println!("  {authorize_url}\n");
        }
    }

    open_in_browser(&authorize_url);

    let (code, returned_state) = match ui {
        Some(ui) => {
            if capture == CodeCapture::SandboxPaste {
                ui.show(SignInEvent::Note(sandbox_paste_hint(&redirect_uri)));
            }
            let listen_on = (capture == CodeCapture::Listener).then_some(redirect_uri.as_str());
            capture_with_ui(ui, listen_on, abort).await?
        }
        None => match capture {
            CodeCapture::Listener => {
                let (code, state) = listen_for_oauth_callback(&redirect_uri, abort).await?;
                (code, Some(state))
            }
            CodeCapture::SandboxPaste => {
                println!("{}\n", sandbox_paste_hint(&redirect_uri));
                ask_paste_input(prompter, client_name, SANDBOX_PASTE_QUESTION, origin)?
            }
            CodeCapture::Paste => ask_paste_input(prompter, client_name, PASTE_QUESTION, origin)?,
        },
    };

    if let Some(returned) = returned_state.as_deref() {
        if returned != state {
            bail!(
                "OAuth state mismatch: expected '{state}', got '{returned}'. \
                 This may indicate a CSRF attack or a stale authorization attempt."
            );
        }
    } else {
        match ui {
            Some(ui) => ui.show(SignInEvent::Note(NO_STATE_WARNING.to_string())),
            None => eprintln!("{NO_STATE_WARNING}"),
        }
    }

    let client = ReqwestClient::new();
    let mut token_params = vec![
        ("grant_type", "authorization_code"),
        ("client_id", provider.client_id()),
        ("code", code.as_str()),
        ("code_verifier", code_verifier.as_str()),
        ("redirect_uri", redirect_uri.as_str()),
    ];
    if provider.include_state_in_token_exchange() {
        token_params.push(("state", state.as_str()));
    }
    if provider.echo_pkce_in_token_exchange() {
        token_params.push(("code_challenge", code_challenge.as_str()));
        token_params.push(("code_challenge_method", "S256"));
    }
    let request = build_token_request(&client, provider, &token_params);

    let response: Value = request.send().await?.json().await?;

    let access_token = response["access_token"]
        .as_str()
        .ok_or_else(|| {
            anyhow!(
                "Missing access_token in response (keys: {})",
                token_response_keys(&response)
            )
        })?
        .to_string();
    let refresh_token = response["refresh_token"].as_str().map(|s| s.to_string());
    let expires_in = response["expires_in"].as_i64().ok_or_else(|| {
        anyhow!(
            "Missing expires_in in response (keys: {})",
            token_response_keys(&response)
        )
    })?;

    let expires_at = Utc::now().timestamp() + expires_in;

    let account_id = provider.extract_account_id(&response);

    let tokens = OAuthTokens {
        access_token,
        refresh_token,
        expires_at,
        account_id,
        issuer: None,
    };

    store_tokens(client_name, provider, tokens)?;

    println!(
        "Successfully authenticated client '{}' with {} via OAuth. Tokens saved.",
        client_name,
        provider.provider_name()
    );

    Ok(())
}

async fn run_client_credentials_flow(
    provider: &dyn OAuthProvider,
    client_name: &str,
) -> Result<()> {
    let client = ReqwestClient::builder()
        .timeout(TOKEN_ENDPOINT_TIMEOUT)
        .build()?;
    let scopes = provider.scopes();
    let mut params: Vec<(&str, &str)> = vec![
        ("grant_type", "client_credentials"),
        ("client_id", provider.client_id()),
    ];
    if !scopes.is_empty() {
        params.push(("scope", scopes.as_str()));
    }

    let request = build_token_request(&client, provider, &params);
    let response: Value = request.send().await?.json().await?;

    let access_token = response["access_token"]
        .as_str()
        .ok_or_else(|| {
            anyhow!(
                "Missing access_token in client_credentials response (keys: {})",
                token_response_keys(&response)
            )
        })?
        .to_string();
    let expires_in = response["expires_in"].as_i64().ok_or_else(|| {
        anyhow!(
            "Missing expires_in in client_credentials response (keys: {})",
            token_response_keys(&response)
        )
    })?;
    let expires_at = Utc::now().timestamp() + expires_in;

    let tokens = OAuthTokens {
        access_token,
        refresh_token: None,
        expires_at,
        account_id: provider.extract_account_id(&response),
        issuer: None,
    };
    store_tokens(client_name, provider, tokens)?;

    Ok(())
}

fn build_device_authorization_params<'a>(
    provider: &'a (impl OAuthProvider + ?Sized),
    scopes: &'a str,
    pkce_challenge: Option<&'a str>,
) -> Vec<(&'a str, &'a str)> {
    let mut device_params: Vec<(&str, &str)> = vec![("client_id", provider.client_id())];
    if !scopes.is_empty() {
        device_params.push(("scope", scopes));
    }

    if let Some(challenge) = pkce_challenge {
        device_params.push(("code_challenge", challenge));
        device_params.push(("code_challenge_method", "S256"));
    }

    if let Some(resource) = provider.resource() {
        device_params.push(("resource", resource));
    }

    device_params
}

async fn run_device_code_flow(
    provider: &dyn OAuthProvider,
    client_name: &str,
    ui: Option<&dyn SignInUi>,
    abort: &AbortSignal,
) -> Result<()> {
    tokio::select! {
        result = poll_device_code(provider, client_name, ui) => result,
        _ = wait_for_cancel(abort, ui) => Err(SignInCancelled.into()),
    }
}

async fn poll_device_code(
    provider: &dyn OAuthProvider,
    client_name: &str,
    ui: Option<&dyn SignInUi>,
) -> Result<()> {
    let device_auth_url = provider.device_authorization_url().ok_or_else(|| {
        anyhow!(
            "Provider '{}' is configured with flow: device_code but has no device_authorization_url. \
             Set `oauth.device_authorization_url` in your config.",
            provider.provider_name()
        )
    })?;

    let client = ReqwestClient::new();

    let pkce = if provider.use_pkce_in_device_flow() {
        let random_bytes: [u8; 32] = rand::random::<[u8; 32]>();
        let verifier = URL_SAFE_NO_PAD.encode(random_bytes);
        let mut hasher = Sha256::new();
        hasher.update(verifier.as_bytes());
        let challenge = URL_SAFE_NO_PAD.encode(hasher.finalize());
        Some((verifier, challenge))
    } else {
        None
    };

    let scopes = provider.scopes();
    let device_params = build_device_authorization_params(
        provider,
        &scopes,
        pkce.as_ref().map(|(_, challenge)| challenge.as_str()),
    );
    let form: HashMap<&str, &str> = device_params.iter().copied().collect();

    let mut device_request = client
        .post(device_auth_url)
        .header("Accept", "application/json")
        .form(&form);
    for (key, value) in provider.extra_token_headers() {
        device_request = device_request.header(key, value);
    }
    let device_response: Value = device_request.send().await?.json().await?;

    let device_code = device_response["device_code"]
        .as_str()
        .ok_or_else(|| {
            anyhow!(
                "Missing device_code in device authorization response (keys: {})",
                token_response_keys(&device_response)
            )
        })?
        .to_string();
    let user_code = device_response["user_code"]
        .as_str()
        .ok_or_else(|| {
            anyhow!(
                "Missing user_code in device authorization response (keys: {})",
                token_response_keys(&device_response)
            )
        })?
        .to_string();
    let verification_uri = device_response["verification_uri"]
        .as_str()
        .ok_or_else(|| {
            anyhow!(
                "Missing verification_uri in device authorization response (keys: {})",
                token_response_keys(&device_response)
            )
        })?
        .to_string();
    let verification_uri_complete = device_response["verification_uri_complete"]
        .as_str()
        .map(|s| s.to_string());
    let expires_in = device_response["expires_in"].as_i64().unwrap_or(1800);
    let mut interval = device_response["interval"].as_u64().unwrap_or(5);
    let deadline = Utc::now().timestamp() + expires_in;

    let url_to_open = verification_uri_complete
        .as_deref()
        .unwrap_or(&verification_uri);

    match ui {
        Some(ui) => ui.show(SignInEvent::Opened {
            provider: provider.provider_name().to_string(),
            client: client_name.to_string(),
            url: url_to_open.to_string(),
            mode: CaptureMode::DeviceCode {
                code: user_code.clone(),
                uri: verification_uri.clone(),
            },
        }),
        None => {
            println!(
                "\nAuthenticate with {} (client '{}'):",
                provider.provider_name(),
                client_name
            );
            println!("  1. Open: {verification_uri}");
            println!("  2. Enter code: {user_code}\n");
            if let Some(complete) = &verification_uri_complete {
                println!("  (Or open the pre-filled URL: {complete})\n");
            }

            if env::var(crate::sandbox::SANDBOX_ENV_FLAG).is_ok()
                && let Ok(qr) = qrcode::QrCode::new(url_to_open)
            {
                let rendered = qr
                    .render::<qrcode::render::unicode::Dense1x2>()
                    .quiet_zone(true)
                    .build();
                println!("{rendered}\n");
            }
        }
    }

    open_in_browser(url_to_open);

    if ui.is_none() {
        println!("Waiting for authorization (polling every {interval}s)...\n");
    }

    loop {
        tokio::time::sleep(std::time::Duration::from_secs(interval)).await;

        if Utc::now().timestamp() >= deadline {
            bail!(
                "Device code expired before user approval. Run `coyote --authenticate {}` to try again.",
                client_name
            );
        }

        let mut token_params: Vec<(&str, &str)> = vec![
            ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ("device_code", device_code.as_str()),
            ("client_id", provider.client_id()),
        ];
        if let Some((verifier, _)) = pkce.as_ref() {
            token_params.push(("code_verifier", verifier.as_str()));
        }
        let token_response: Value = build_token_request(&client, provider, &token_params)
            .header("Accept", "application/json")
            .send()
            .await?
            .json()
            .await?;

        if let Some(access_token) = token_response["access_token"].as_str() {
            let refresh_token = token_response["refresh_token"].as_str().map(str::to_string);
            let expires_at = match token_response["expires_in"].as_i64() {
                Some(secs) => Utc::now().timestamp() + secs,
                None => i64::MAX,
            };
            let account_id = provider.extract_account_id(&token_response);

            let tokens = OAuthTokens {
                access_token: access_token.to_string(),
                refresh_token,
                expires_at,
                account_id,
                issuer: None,
            };
            store_tokens(client_name, provider, tokens)?;
            println!(
                "Successfully authenticated client '{}' with {} via OAuth (device_code). Tokens saved.",
                client_name,
                provider.provider_name()
            );
            return Ok(());
        }

        let error_code = token_response["error"].as_str().unwrap_or("");
        match error_code {
            "authorization_pending" => continue,
            "slow_down" => {
                interval += 5;
                let note =
                    format!("Server requested slower polling; increasing interval to {interval}s.");
                match ui {
                    Some(ui) => ui.show(SignInEvent::Note(note)),
                    None => println!("{note}"),
                }
                continue;
            }
            "expired_token" => bail!(
                "Device code expired. Run `coyote --authenticate {}` to try again.",
                client_name
            ),
            "access_denied" => bail!("Authorization was denied by the user."),
            other => bail!(
                "Device code polling failed: {} — {}",
                other,
                token_response["error_description"]
                    .as_str()
                    .unwrap_or("no description")
            ),
        }
    }
}

pub fn load_oauth_tokens(client_name: &str) -> Option<OAuthTokens> {
    let path = paths::token_file(client_name);
    let content = fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

/// Stamps the issuer fingerprint of `provider` before writing so stored
/// tokens stay bound to the provider that issued them.
fn save_oauth_tokens(
    client_name: &str,
    provider: &(impl OAuthProvider + ?Sized),
    tokens: &OAuthTokens,
) -> Result<()> {
    let tokens = OAuthTokens {
        issuer: Some(issuer_fingerprint(provider)),
        ..tokens.clone()
    };
    let path = paths::token_file(client_name);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(&tokens)?;
    // Write-then-rename so a crash mid-write never truncates the live token file.
    let mut tmp = path.clone().into_os_string();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    // Tokens are live credentials: create the file owner-only, not umask-default.
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(&tmp)?.write_all(json.as_bytes())?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

/// Persists freshly-minted tokens and primes the in-memory cache so a running
/// session picks them up immediately instead of the stale token.
fn store_tokens(
    client_name: &str,
    provider: &(impl OAuthProvider + ?Sized),
    tokens: OAuthTokens,
) -> Result<()> {
    save_oauth_tokens(client_name, provider, &tokens)?;
    set_access_token(
        client_name,
        tokens.access_token,
        tokens.expires_at,
        tokens.account_id,
    );
    clear_rejected(client_name);
    Ok(())
}

fn issuer_fingerprint(provider: &(impl OAuthProvider + ?Sized)) -> String {
    format!("{}|{}", provider.token_url(), provider.client_id())
}

fn issuer_matches(tokens: &OAuthTokens, provider: &(impl OAuthProvider + ?Sized)) -> bool {
    match &tokens.issuer {
        Some(issuer) => *issuer == issuer_fingerprint(provider),
        None => !provider.requires_issuer_stamp(),
    }
}

pub(crate) fn token_response_keys(response: &Value) -> String {
    match response.as_object() {
        Some(map) => {
            let keys: Vec<&str> = map.keys().map(String::as_str).collect();
            format!("[{}]", keys.join(", "))
        }
        None => "<non-object response>".to_string(),
    }
}

fn parse_refresh_response(
    status: StatusCode,
    response: &Value,
    previous_refresh_token: Option<&str>,
) -> Result<(String, Option<String>, i64)> {
    if let Some(error) = response["error"].as_str() {
        let description = response["error_description"]
            .as_str()
            .unwrap_or("no description");
        if matches!(error, "invalid_grant" | "invalid_token") {
            bail!(
                "OAuth refresh token was rejected ({error}: {description}). Please re-authenticate."
            );
        }
        bail!("Token refresh failed ({error}: {description})");
    }
    if !status.is_success() {
        bail!("Token refresh failed with HTTP status {status}");
    }

    let access_token = response["access_token"]
        .as_str()
        .ok_or_else(|| {
            anyhow!(
                "Missing access_token in refresh response (keys: {})",
                token_response_keys(response)
            )
        })?
        .to_string();
    let refresh_token = response["refresh_token"]
        .as_str()
        .or(previous_refresh_token)
        .map(str::to_string);
    let expires_in = response["expires_in"].as_i64().ok_or_else(|| {
        anyhow!(
            "Missing expires_in in refresh response (keys: {})",
            token_response_keys(response)
        )
    })?;

    Ok((access_token, refresh_token, expires_in))
}

pub async fn refresh_oauth_token(
    client: &ReqwestClient,
    provider: &dyn OAuthProvider,
    client_name: &str,
    tokens: &OAuthTokens,
) -> Result<OAuthTokens> {
    let refresh_token_val = tokens.refresh_token.as_deref().ok_or_else(|| {
        anyhow!(
            "No refresh token available for '{}'. Please re-authenticate.",
            client_name
        )
    })?;
    let request = build_token_request(
        client,
        provider,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", provider.client_id()),
            ("refresh_token", refresh_token_val),
        ],
    );

    let (status, response) = tokio::time::timeout(TOKEN_ENDPOINT_TIMEOUT, async {
        let response = request.send().await?;
        let status = response.status();
        let body: Value = response.json().await?;
        Ok::<_, Error>((status, body))
    })
    .await
    .map_err(|_| {
        anyhow!(
            "Token refresh for '{}' timed out after {}s",
            client_name,
            TOKEN_ENDPOINT_TIMEOUT.as_secs()
        )
    })??;

    let (access_token, refresh_token, expires_in) =
        parse_refresh_response(status, &response, tokens.refresh_token.as_deref())?;

    let expires_at = Utc::now().timestamp() + expires_in;

    let account_id = provider
        .extract_account_id(&response)
        .or_else(|| tokens.account_id.clone());

    let new_tokens = OAuthTokens {
        access_token,
        refresh_token,
        expires_at,
        account_id,
        issuer: None,
    };

    save_oauth_tokens(client_name, provider, &new_tokens)?;

    Ok(new_tokens)
}

/// Per-client lock so concurrent requests perform a single refresh.
/// Returns a clone of the Arc so the parking_lot guard is dropped before the
/// caller awaits on the tokio mutex.
fn refresh_guard(client_name: &str) -> Arc<sync::Mutex<()>> {
    static GUARDS: OnceLock<parking_lot::Mutex<HashMap<String, Arc<sync::Mutex<()>>>>> =
        OnceLock::new();
    GUARDS
        .get_or_init(Default::default)
        .lock()
        .entry(client_name.to_string())
        .or_default()
        .clone()
}

pub async fn prepare_oauth_access_token(
    client: &ReqwestClient,
    provider: &dyn OAuthProvider,
    client_name: &str,
) -> Result<bool> {
    if is_valid_access_token(client_name) {
        return Ok(true);
    }

    let tokens = match load_oauth_tokens(client_name) {
        Some(t) => t,
        None => return Ok(false),
    };

    if !issuer_matches(&tokens, provider) {
        return Ok(false);
    }

    let tokens = if Utc::now().timestamp() >= tokens.expires_at
        || is_rejected(client_name, &tokens.access_token)
    {
        let guard = refresh_guard(client_name);
        let _guard = guard.lock().await;

        // A concurrent caller may have refreshed while we waited for the
        // lock; a valid in-memory token means the winner already populated
        // the cache.
        if is_valid_access_token(client_name) {
            return Ok(true);
        }

        let tokens = match load_oauth_tokens(client_name) {
            Some(t) => t,
            None => return Ok(false),
        };

        if !issuer_matches(&tokens, provider) {
            return Ok(false);
        }

        if Utc::now().timestamp() >= tokens.expires_at
            || is_rejected(client_name, &tokens.access_token)
        {
            match provider.flow() {
                OAuthFlow::Pkce | OAuthFlow::DeviceCode => {
                    refresh_oauth_token(client, provider, client_name, &tokens).await?
                }
                OAuthFlow::ClientCredentials => {
                    run_client_credentials_flow(provider, client_name).await?;
                    load_oauth_tokens(client_name).ok_or_else(|| {
                        anyhow!("Token file missing after client_credentials refresh")
                    })?
                }
            }
        } else {
            tokens
        }
    } else {
        tokens
    };

    set_access_token(
        client_name,
        tokens.access_token,
        tokens.expires_at,
        tokens.account_id,
    );
    // Clear even when the refresh returned the same token (some IdPs reuse
    // JWTs within validity); otherwise every request re-hits the token endpoint.
    clear_rejected(client_name);

    Ok(true)
}

fn build_token_request(
    client: &ReqwestClient,
    provider: &(impl OAuthProvider + ?Sized),
    params: &[(&str, &str)],
) -> RequestBuilder {
    let all_params: Vec<(&str, &str)> = params
        .iter()
        .copied()
        .chain(provider.resource().map(|r| ("resource", r)))
        .chain(provider.extra_token_params())
        .collect();
    let mut request = match provider.token_request_format() {
        TokenRequestFormat::Json => {
            let body: serde_json::Map<String, Value> = all_params
                .iter()
                .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
                .collect();
            if let Some(secret) = provider.client_secret() {
                let mut body = body;
                body.insert(
                    "client_secret".to_string(),
                    Value::String(secret.to_string()),
                );
                client.post(provider.token_url()).json(&body)
            } else {
                client.post(provider.token_url()).json(&body)
            }
        }
        TokenRequestFormat::FormUrlEncoded => {
            let mut form: HashMap<String, String> = all_params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            if let Some(secret) = provider.client_secret() {
                form.insert("client_secret".to_string(), secret.to_string());
            }
            client.post(provider.token_url()).form(&form)
        }
    };

    for (key, value) in provider.extra_token_headers() {
        request = request.header(key, value);
    }

    request
}

const PASTE_QUESTION: &str = "Paste the authorization code or callback URL:";
const SANDBOX_PASTE_QUESTION: &str = "Paste the callback URL from your browser's address bar:";
const NO_STATE_WARNING: &str = "Warning: no state returned in the paste; skipping CSRF check. \
     If your provider's callback page shows a URL or code#state string, paste that instead.";

fn ask_paste_input(
    prompter: &dyn Prompter,
    client_name: &str,
    question: &str,
    origin: &Origin,
) -> Result<(String, Option<String>)> {
    ensure_paste_can_be_asked(prompter, client_name)?;
    let req = PromptRequest {
        sensitive: true,
        ..PromptRequest::new(PromptAction::Input, question, origin.clone())
    };
    let input = ask(prompter, req).and_then(PromptAnswer::into_text)?;
    parse_paste_input(input.trim())
}

fn ensure_paste_can_be_asked(prompter: &dyn Prompter, client_name: &str) -> Result<()> {
    // Refused before any widget exists, with the flow's own message rather
    // than the prompter's typed refusal, so a headless run reads the same
    // error whichever step it stops at; `ask_paste_input_bails_without_a_human_before_asking`
    // pins that no request reaches the prompter. A run with a human but no
    // terminal to paste into gets the shared non-interactive refusal.
    if prompter.reach() == Reach::Headless {
        bail!("{NO_HUMAN_FOR_OAUTH}");
    }
    require_human(
        prompter,
        format_args!("sign in to '{client_name}' with OAuth"),
        ".",
    )?;
    Ok(())
}

fn parse_paste_input(input: &str) -> Result<(String, Option<String>)> {
    if input.is_empty() {
        bail!("Empty input; paste the code, code#state, or callback URL from your browser.");
    }

    if input.starts_with("http://") || input.starts_with("https://") {
        let parsed = Url::parse(input).context("Failed to parse the pasted callback URL")?;
        let code = parsed
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.to_string())
            .ok_or_else(|| {
                anyhow!("Pasted URL is missing the ?code= parameter. Paste the URL you were redirected to after approving.")
            })?;
        let state = parsed
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.to_string());
        return Ok((code, state));
    }

    if let Some((code, state)) = input.split_once('#') {
        return Ok((code.to_string(), Some(state.to_string())));
    }

    Ok((input.to_string(), None))
}

#[derive(Debug, PartialEq, Eq)]
enum CodeCapture {
    Listener,
    Paste,
    /// The browser runs on the host, so a loopback redirect never reaches a
    /// listener inside the sandbox; the user pastes the failed redirect URL.
    SandboxPaste,
}

impl CodeCapture {
    fn mode(&self) -> CaptureMode {
        match self {
            CodeCapture::Listener => CaptureMode::Listener,
            CodeCapture::Paste => CaptureMode::Paste,
            CodeCapture::SandboxPaste => CaptureMode::SandboxPaste,
        }
    }
}

fn code_capture(use_callback_listener: bool) -> CodeCapture {
    if !use_callback_listener {
        CodeCapture::Paste
    } else if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        CodeCapture::SandboxPaste
    } else {
        CodeCapture::Listener
    }
}

fn sandbox_paste_hint(redirect_uri: &str) -> String {
    format!(
        "Coyote is running inside a sandbox, so your browser cannot reach its callback at \
         {redirect_uri}. After you approve, the browser shows a connection error page: copy \
         the full URL from its address bar and paste it below."
    )
}

/// Waits for whichever comes first: the browser's callback on `listen_on`
/// (when set), a paste that parses, or `abort`. A paste that does not parse
/// is reported to `ui` and the wait goes on.
async fn capture_with_ui(
    ui: &dyn SignInUi,
    listen_on: Option<&str>,
    abort: &AbortSignal,
) -> Result<(String, Option<String>)> {
    let mut pastes = ui.pastes();
    let next_valid_paste = async {
        while let Some(paste) = pastes.recv().await {
            match parse_paste_input(paste.trim()) {
                Ok(parsed) => return Ok(parsed),
                Err(err) => ui.show(SignInEvent::PasteRejected(format!("{err:#}"))),
            }
        }
        std::future::pending().await
    };
    let callback = async {
        match listen_on {
            Some(redirect_uri) => accept_oauth_callback(redirect_uri)
                .await
                .map(|(code, state)| (code, Some(state))),
            None => std::future::pending().await,
        }
    };

    tokio::select! {
        captured = callback => captured,
        pasted = next_valid_paste => pasted,
        _ = wait_abort_signal(abort) => Err(SignInCancelled.into()),
    }
}

async fn listen_for_oauth_callback(
    redirect_uri: &str,
    abort: &AbortSignal,
) -> Result<(String, String)> {
    println!("Waiting for OAuth callback on {redirect_uri} ...");
    println!(
        "(If the browser shows a 'paste this code' page, ignore it. Coyote captures the callback automatically.)\n"
    );

    tokio::select! {
        callback = accept_oauth_callback(redirect_uri) => callback,
        _ = wait_user_interrupt(Some(abort)) => Err(SignInCancelled.into()),
    }
}

async fn accept_oauth_callback(redirect_uri: &str) -> Result<(String, String)> {
    let url: Url = redirect_uri.parse()?;
    let host = url.host_str().unwrap_or("127.0.0.1");
    let port = url
        .port()
        .ok_or_else(|| anyhow!("No port in redirect URI"))?;
    let path = url.path();

    let listener = tokio::net::TcpListener::bind(format!("{host}:{port}")).await?;

    loop {
        let (mut stream, _) = listener.accept().await?;
        let mut reader = BufReader::new(&mut stream);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).await.is_err() || request_line.trim().is_empty() {
            continue;
        }

        let Some(request_path) = request_line.split_whitespace().nth(1) else {
            continue;
        };

        let Ok(parsed) = format!("http://{host}:{port}{request_path}").parse::<Url>() else {
            continue;
        };

        if !parsed.path().starts_with(path) {
            let _ = stream
                .write_all(
                    b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            continue;
        }

        let code = parsed
            .query_pairs()
            .find(|(k, _)| k == "code")
            .map(|(_, v)| v.to_string())
            .ok_or_else(|| {
                let error = parsed
                    .query_pairs()
                    .find(|(k, _)| k == "error")
                    .map(|(_, v)| v.to_string())
                    .unwrap_or_else(|| "unknown".to_string());
                anyhow!("OAuth callback returned error: {error}")
            })?;

        let returned_state = parsed
            .query_pairs()
            .find(|(k, _)| k == "state")
            .map(|(_, v)| v.to_string())
            .ok_or_else(|| anyhow!("Missing state parameter in OAuth callback"))?;

        let response_body = "<html><body><h2>Authentication successful!</h2><p>You can close this tab and return to your terminal.</p></body></html>";
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            response_body.len(),
            response_body
        );
        stream.write_all(response.as_bytes()).await?;

        return Ok((code, returned_state));
    }
}

pub fn get_oauth_provider(provider_type: &str) -> Option<Box<dyn OAuthProvider>> {
    match provider_type {
        "claude" => Some(Box::new(ClaudeOAuthProvider)),
        "gemini" => Some(Box::new(GeminiOAuthProvider)),
        "openai" => Some(Box::new(OpenAIOAuthProvider)),
        _ => None,
    }
}

pub(crate) fn config_oauth_for_client(
    client_config: &ClientConfig,
    all_provider_models: &[ProviderModels],
) -> Option<OAuthConfig> {
    let (client_name, _, _) = client_config_info(client_config);
    let user_oauth = match client_config {
        ClientConfig::OpenAICompatibleConfig(c) => c.oauth.clone().map(|b| *b),
        ClientConfig::ClaudeConfig(c) => c.oauth.clone().map(|b| *b),
        ClientConfig::OpenAIConfig(c) => c.oauth.clone().map(|b| *b),
        ClientConfig::GeminiConfig(c) => c.oauth.clone().map(|b| *b),
        _ => return None,
    };
    let base = all_provider_models
        .iter()
        .find(|p| p.provider == client_name)
        .and_then(|p| p.oauth.clone());
    match (base, user_oauth) {
        (None, None) => None,
        (Some(b), None) => Some(b),
        (None, Some(u)) => Some(u),
        (Some(b), Some(u)) => Some(b.merge(u)),
    }
}

/// Resolves a config-driven `oauth:` block to the generic provider, or falls back to `stock`.
/// Returns the provider and whether the stock provider is in use.
fn oauth_provider_for_client(
    client_config: &ClientConfig,
    all_provider_models: &[ProviderModels],
    stock: fn() -> Box<dyn OAuthProvider>,
) -> (Box<dyn OAuthProvider>, bool) {
    let (client_name, _, _) = client_config_info(client_config);
    match config_oauth_for_client(client_config, all_provider_models) {
        Some(merged) => (
            Box::new(OpenAICompatibleOAuthProvider {
                config: merged,
                client_name: client_name.to_string(),
                requires_issuer_stamp: true,
            }),
            false,
        ),
        None => (stock(), true),
    }
}

pub(crate) fn claude_oauth_provider_for_client(
    client_config: &ClientConfig,
    all_provider_models: &[ProviderModels],
) -> (Box<dyn OAuthProvider>, bool) {
    oauth_provider_for_client(client_config, all_provider_models, || {
        Box::new(ClaudeOAuthProvider)
    })
}

pub(crate) fn openai_oauth_provider_for_client(
    client_config: &ClientConfig,
    all_provider_models: &[ProviderModels],
) -> (Box<dyn OAuthProvider>, bool) {
    oauth_provider_for_client(client_config, all_provider_models, || {
        Box::new(OpenAIOAuthProvider)
    })
}

pub(crate) fn gemini_oauth_provider_for_client(
    client_config: &ClientConfig,
    all_provider_models: &[ProviderModels],
) -> (Box<dyn OAuthProvider>, bool) {
    oauth_provider_for_client(client_config, all_provider_models, || {
        Box::new(GeminiOAuthProvider)
    })
}

pub fn get_oauth_provider_for_client(
    client_config: &ClientConfig,
    all_provider_models: &[ProviderModels],
) -> Option<Box<dyn OAuthProvider>> {
    let (client_name, provider_type, auth) = client_config_info(client_config);
    if auth != Some("oauth") {
        return None;
    }

    match client_config {
        ClientConfig::OpenAICompatibleConfig(_) => {
            let merged = config_oauth_for_client(client_config, all_provider_models)?;
            Some(Box::new(OpenAICompatibleOAuthProvider {
                config: merged,
                client_name: client_name.to_string(),
                requires_issuer_stamp: false,
            }))
        }
        ClientConfig::ClaudeConfig(_) => {
            let (provider, _) =
                claude_oauth_provider_for_client(client_config, all_provider_models);
            Some(provider)
        }
        ClientConfig::OpenAIConfig(_) => {
            let (provider, _) =
                openai_oauth_provider_for_client(client_config, all_provider_models);
            Some(provider)
        }
        ClientConfig::GeminiConfig(_) => {
            let (provider, _) =
                gemini_oauth_provider_for_client(client_config, all_provider_models);
            Some(provider)
        }
        _ => get_oauth_provider(provider_type),
    }
}

pub fn list_oauth_capable_clients(clients: &[ClientConfig]) -> Vec<String> {
    clients
        .iter()
        .filter_map(|client_config| {
            let (name, _, auth) = client_config_info(client_config);
            if auth == Some("oauth") {
                Some(name.to_string())
            } else {
                None
            }
        })
        .collect()
}

pub(crate) fn client_config_info(
    client_config: &ClientConfig,
) -> (&str, &'static str, Option<&str>) {
    match client_config {
        ClientConfig::ClaudeConfig(c) => (
            c.name.as_deref().unwrap_or("claude"),
            "claude",
            c.auth.as_deref(),
        ),
        ClientConfig::OpenAIConfig(c) => (
            c.name.as_deref().unwrap_or("openai"),
            "openai",
            c.auth.as_deref(),
        ),
        ClientConfig::OpenAICompatibleConfig(c) => (
            c.name.as_deref().unwrap_or("openai-compatible"),
            "openai-compatible",
            c.auth.as_deref(),
        ),
        ClientConfig::GeminiConfig(c) => (
            c.name.as_deref().unwrap_or("gemini"),
            "gemini",
            c.auth.as_deref(),
        ),
        ClientConfig::CohereConfig(c) => (c.name.as_deref().unwrap_or("cohere"), "cohere", None),
        ClientConfig::AzureOpenAIConfig(c) => (
            c.name.as_deref().unwrap_or("azure-openai"),
            "azure-openai",
            None,
        ),
        ClientConfig::VertexAIConfig(c) => {
            (c.name.as_deref().unwrap_or("vertexai"), "vertexai", None)
        }
        ClientConfig::BedrockConfig(c) => (c.name.as_deref().unwrap_or("bedrock"), "bedrock", None),
        ClientConfig::Unknown => ("unknown", "unknown", None),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;
    use std::str;

    use super::*;
    use crate::client::access_token::{distrust_access_token, get_access_token};
    use crate::client::claude::ClaudeConfig;
    use crate::client::gemini::GeminiConfig;
    use crate::client::openai::OpenAIConfig;
    use crate::client::openai_compatible::OpenAICompatibleConfig;
    use crate::client::{ModelData, ProviderModels};
    use crate::config::conflict::prompt_script;
    use crate::events::{Event, RecordingSink};
    use crate::prompt::{ScriptedPrompter, prompt_events};
    use crate::testing::AtomicFlagGuard;
    use crate::utils::{HEADLESS, create_abort_signal, get_env_name};
    use serial_test::serial;
    use std::env;
    use std::time::Instant;
    use tokio::io::AsyncReadExt;

    fn with_temp_cache<F: FnOnce()>(f: F) {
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
        let root = env::temp_dir().join(format!("coyote-client-oauth-test-{unique}"));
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

    fn base_config() -> OAuthConfig {
        OAuthConfig {
            client_id: "base-id".into(),
            token_url: "https://base.example/token".into(),
            flow: OAuthFlow::Pkce,
            client_secret: Some("base-secret".into()),
            authorize_url: Some("https://base.example/authorize".into()),
            redirect_uri: None,
            redirect_port: Some(1234),
            device_authorization_url: None,
            scopes: vec!["a".into(), "b".into()],
            token_request_format: Some(TokenRequestFormat::FormUrlEncoded),
            resource: None,
            extra_authorize_params: IndexMap::from([("plan".into(), "base".into())]),
            extra_token_params: IndexMap::new(),
            extra_token_headers: IndexMap::new(),
            extra_request_headers: IndexMap::new(),
            echo_pkce_in_token_exchange: false,
            use_pkce_in_device_flow: false,
            include_state_in_token_exchange: true,
        }
    }

    fn empty_user_override(client_id: &str, token_url: &str) -> OAuthConfig {
        OAuthConfig {
            client_id: client_id.into(),
            token_url: token_url.into(),
            flow: OAuthFlow::Pkce,
            client_secret: None,
            authorize_url: None,
            redirect_uri: None,
            redirect_port: None,
            device_authorization_url: None,
            scopes: vec![],
            token_request_format: None,
            resource: None,
            extra_authorize_params: IndexMap::new(),
            extra_token_params: IndexMap::new(),
            extra_token_headers: IndexMap::new(),
            extra_request_headers: IndexMap::new(),
            echo_pkce_in_token_exchange: false,
            use_pkce_in_device_flow: false,
            include_state_in_token_exchange: true,
        }
    }

    #[test]
    fn oauth_config_merge_user_wins_per_field() {
        let base = base_config();
        let mut user = empty_user_override("user-id", "https://user.example/token");
        user.client_secret = Some("user-secret".into());
        user.scopes = vec!["c".into()];
        user.extra_authorize_params = IndexMap::from([("plan".into(), "user".into())]);

        let merged = base.merge(user);

        assert_eq!(merged.client_id, "user-id");
        assert_eq!(merged.token_url, "https://user.example/token");
        assert_eq!(merged.client_secret.as_deref(), Some("user-secret"));
        assert_eq!(
            merged.authorize_url.as_deref(),
            Some("https://base.example/authorize")
        );
        assert_eq!(merged.redirect_port, Some(1234));
        assert_eq!(merged.scopes, vec!["c"]);
        assert_eq!(
            merged
                .extra_authorize_params
                .get("plan")
                .map(String::as_str),
            Some("user")
        );
    }

    #[test]
    fn oauth_config_merge_empty_user_keeps_base_optionals() {
        let base = base_config();
        let user = empty_user_override("user-id", "https://user.example/token");

        let merged = base.merge(user);

        assert_eq!(merged.client_id, "user-id");
        assert_eq!(merged.token_url, "https://user.example/token");
        assert_eq!(merged.client_secret.as_deref(), Some("base-secret"));
        assert_eq!(
            merged.authorize_url.as_deref(),
            Some("https://base.example/authorize")
        );
        assert_eq!(merged.redirect_port, Some(1234));
        assert_eq!(merged.scopes, vec!["a", "b"]);
        assert!(matches!(
            merged.token_request_format,
            Some(TokenRequestFormat::FormUrlEncoded)
        ));
        assert_eq!(
            merged
                .extra_authorize_params
                .get("plan")
                .map(String::as_str),
            Some("base")
        );
    }

    #[test]
    fn oauth_config_serde_roundtrip_from_yaml() {
        let yaml = r#"
client_id: xai-client
token_url: https://auth.x.ai/oauth2/token
authorize_url: https://auth.x.ai/oauth2/authorize
scopes:
  - openid
  - profile
  - api:access
redirect_port: 56121
flow: pkce
token_request_format: form_url_encoded
extra_authorize_params:
  plan: generic
  referrer: coyote
echo_pkce_in_token_exchange: true
"#;

        let cfg: OAuthConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(cfg.client_id, "xai-client");
        assert_eq!(cfg.token_url, "https://auth.x.ai/oauth2/token");
        assert_eq!(cfg.scopes.len(), 3);
        assert_eq!(cfg.redirect_port, Some(56121));
        assert!(matches!(cfg.flow, OAuthFlow::Pkce));
        assert!(matches!(
            cfg.token_request_format,
            Some(TokenRequestFormat::FormUrlEncoded)
        ));
        assert!(cfg.echo_pkce_in_token_exchange);
        assert!(cfg.include_state_in_token_exchange);
        assert_eq!(
            cfg.extra_authorize_params.get("plan").map(String::as_str),
            Some("generic")
        );
    }

    #[test]
    fn oauth_flow_defaults_to_pkce_when_missing() {
        let yaml = "client_id: x\ntoken_url: y";

        let cfg: OAuthConfig = serde_yaml::from_str(yaml).unwrap();

        assert!(matches!(cfg.flow, OAuthFlow::Pkce));
    }

    #[test]
    fn oauth_flow_client_credentials_parses() {
        let yaml = "client_id: x\ntoken_url: y\nflow: client_credentials";

        let cfg: OAuthConfig = serde_yaml::from_str(yaml).unwrap();

        assert!(matches!(cfg.flow, OAuthFlow::ClientCredentials));
    }

    fn make_provider_models(provider: &str, oauth: Option<OAuthConfig>) -> ProviderModels {
        ProviderModels {
            provider: provider.into(),
            oauth,
            models: vec![ModelData::new("some-model")],
        }
    }

    fn make_openai_compat_client(
        name: &str,
        auth: Option<&str>,
        oauth: Option<OAuthConfig>,
    ) -> ClientConfig {
        ClientConfig::OpenAICompatibleConfig(OpenAICompatibleConfig {
            name: Some(name.into()),
            api_base: Some("https://api.example/v1".into()),
            auth: auth.map(str::to_string),
            oauth: oauth.map(Box::new),
            ..Default::default()
        })
    }

    fn make_claude_client(
        name: &str,
        auth: Option<&str>,
        oauth: Option<OAuthConfig>,
    ) -> ClientConfig {
        ClientConfig::ClaudeConfig(ClaudeConfig {
            name: Some(name.into()),
            auth: auth.map(str::to_string),
            oauth: oauth.map(Box::new),
            ..Default::default()
        })
    }

    fn make_openai_client(
        name: &str,
        auth: Option<&str>,
        oauth: Option<OAuthConfig>,
    ) -> ClientConfig {
        ClientConfig::OpenAIConfig(OpenAIConfig {
            name: Some(name.into()),
            auth: auth.map(str::to_string),
            oauth: oauth.map(Box::new),
            ..Default::default()
        })
    }

    fn make_gemini_client(
        name: &str,
        auth: Option<&str>,
        oauth: Option<OAuthConfig>,
    ) -> ClientConfig {
        ClientConfig::GeminiConfig(GeminiConfig {
            name: Some(name.into()),
            auth: auth.map(str::to_string),
            oauth: oauth.map(Box::new),
            ..Default::default()
        })
    }

    #[test]
    fn get_oauth_provider_for_client_merges_defaults_with_user_override() {
        let base = base_config();
        let mut user = empty_user_override("user-id", "https://user.example/token");
        user.echo_pkce_in_token_exchange = true;
        let models = vec![make_provider_models("acme", Some(base))];
        let cc = make_openai_compat_client("acme", Some("oauth"), Some(user));

        let provider = get_oauth_provider_for_client(&cc, &models).unwrap();

        assert_eq!(provider.client_id(), "user-id");
        assert_eq!(provider.token_url(), "https://user.example/token");
        assert!(provider.echo_pkce_in_token_exchange());
        assert_eq!(
            provider.fixed_redirect_uri().as_deref(),
            Some("http://127.0.0.1:1234/callback")
        );
    }

    #[test]
    fn get_oauth_provider_for_client_uses_bundled_defaults_only() {
        let base = base_config();
        let models = vec![make_provider_models("bundled-only", Some(base))];
        let cc = make_openai_compat_client("bundled-only", Some("oauth"), None);

        let provider = get_oauth_provider_for_client(&cc, &models).unwrap();

        assert_eq!(provider.client_id(), "base-id");
        assert_eq!(provider.token_url(), "https://base.example/token");
    }

    #[test]
    fn get_oauth_provider_for_client_uses_inline_only() {
        let user = OAuthConfig {
            client_id: "inline-id".into(),
            token_url: "https://inline.example/token".into(),
            ..empty_user_override("inline-id", "https://inline.example/token")
        };
        let cc = make_openai_compat_client("inline-only", Some("oauth"), Some(user));

        let provider = get_oauth_provider_for_client(&cc, &[]).unwrap();

        assert_eq!(provider.client_id(), "inline-id");
    }

    #[test]
    fn get_oauth_provider_for_client_returns_none_when_no_config_anywhere() {
        let cc = make_openai_compat_client("nothing", Some("oauth"), None);

        assert!(get_oauth_provider_for_client(&cc, &[]).is_none());
    }

    #[test]
    fn get_oauth_provider_for_client_returns_none_when_auth_not_oauth() {
        let base = base_config();
        let models = vec![make_provider_models("api-key-client", Some(base))];

        let cc = make_openai_compat_client("api-key-client", None, None);

        assert!(get_oauth_provider_for_client(&cc, &models).is_none());
    }

    #[test]
    fn claude_client_with_user_oauth_block_uses_generic_provider() {
        let mut user = empty_user_override("gateway-id", "https://gateway.example/token");
        user.device_authorization_url = Some("https://gateway.example/device".into());
        let cc = make_claude_client("claude", Some("oauth"), Some(user));

        let provider = get_oauth_provider_for_client(&cc, &[]).unwrap();

        assert_eq!(provider.provider_name(), "claude");
        assert_eq!(provider.client_id(), "gateway-id");
        assert_eq!(provider.token_url(), "https://gateway.example/token");
        assert_eq!(
            provider.device_authorization_url(),
            Some("https://gateway.example/device")
        );
    }

    #[test]
    fn claude_client_without_oauth_block_falls_back_to_stock_provider() {
        let cc = make_claude_client("claude", Some("oauth"), None);

        let provider = get_oauth_provider_for_client(&cc, &[]).unwrap();

        assert_eq!(provider.provider_name(), "claude");
        assert_eq!(provider.client_id(), "9d1c250a-e61b-44d9-88ed-5944d1962f5e");
        assert_eq!(
            provider.extra_request_headers(),
            vec![("anthropic-beta", "oauth-2025-04-20")]
        );
    }

    #[test]
    fn claude_client_merges_bundled_defaults_with_user_override() {
        let base = base_config();
        let user = empty_user_override("user-id", "https://user.example/token");
        let models = vec![make_provider_models("claude", Some(base))];
        let cc = make_claude_client("claude", Some("oauth"), Some(user));

        let provider = get_oauth_provider_for_client(&cc, &models).unwrap();

        assert_eq!(provider.provider_name(), "claude");
        assert_eq!(provider.client_id(), "user-id");
        assert_eq!(provider.token_url(), "https://user.example/token");
        assert_eq!(provider.authorize_url(), "https://base.example/authorize");
    }

    #[test]
    fn claude_bundled_only_oauth_block_uses_generic_provider() {
        let base = base_config();
        let models = vec![make_provider_models("claude", Some(base))];
        let cc = make_claude_client("claude", Some("oauth"), None);

        let (provider, is_stock) = claude_oauth_provider_for_client(&cc, &models);

        assert!(!is_stock);
        assert_eq!(provider.client_id(), "base-id");
        assert_eq!(provider.token_url(), "https://base.example/token");
        assert!(provider.extra_request_headers().is_empty());
    }

    #[test]
    fn claude_config_provider_requires_issuer_stamp() {
        let user = empty_user_override("gateway-id", "https://gateway.example/token");
        let cc = make_claude_client("claude", Some("oauth"), Some(user));

        let (provider, is_stock) = claude_oauth_provider_for_client(&cc, &[]);

        assert!(!is_stock);
        assert!(provider.requires_issuer_stamp());
    }

    #[test]
    fn claude_stock_provider_grandfathers_legacy_tokens() {
        let cc = make_claude_client("claude", Some("oauth"), None);

        let (provider, is_stock) = claude_oauth_provider_for_client(&cc, &[]);

        assert!(is_stock);
        assert!(!provider.requires_issuer_stamp());
    }

    #[test]
    fn openai_client_with_user_oauth_block_uses_generic_provider() {
        let user = empty_user_override("gateway-id", "https://gateway.example/token");
        let cc = make_openai_client("openai", Some("oauth"), Some(user));

        let provider = get_oauth_provider_for_client(&cc, &[]).unwrap();

        assert_eq!(provider.provider_name(), "openai");
        assert_eq!(provider.client_id(), "gateway-id");
        assert_eq!(provider.token_url(), "https://gateway.example/token");
    }

    #[test]
    fn openai_client_without_oauth_block_falls_back_to_stock_provider() {
        let cc = make_openai_client("openai", Some("oauth"), None);

        let provider = get_oauth_provider_for_client(&cc, &[]).unwrap();

        assert_eq!(provider.provider_name(), "openai");
        assert_eq!(provider.client_id(), "app_EMoamEEZ73f0CkXaXp7hrann");
    }

    #[test]
    fn openai_config_provider_requires_issuer_stamp() {
        let user = empty_user_override("gateway-id", "https://gateway.example/token");
        let cc = make_openai_client("openai", Some("oauth"), Some(user));

        let (provider, is_stock) = openai_oauth_provider_for_client(&cc, &[]);

        assert!(!is_stock);
        assert!(provider.requires_issuer_stamp());
    }

    #[test]
    fn openai_stock_provider_grandfathers_legacy_tokens() {
        let cc = make_openai_client("openai", Some("oauth"), None);

        let (provider, is_stock) = openai_oauth_provider_for_client(&cc, &[]);

        assert!(is_stock);
        assert!(!provider.requires_issuer_stamp());
    }

    #[test]
    fn gemini_client_with_user_oauth_block_uses_generic_provider() {
        let user = empty_user_override("gateway-id", "https://gateway.example/token");
        let cc = make_gemini_client("gemini", Some("oauth"), Some(user));

        let provider = get_oauth_provider_for_client(&cc, &[]).unwrap();

        assert_eq!(provider.provider_name(), "gemini");
        assert_eq!(provider.client_id(), "gateway-id");
        assert_eq!(provider.token_url(), "https://gateway.example/token");
    }

    #[test]
    fn gemini_client_without_oauth_block_falls_back_to_stock_provider() {
        let cc = make_gemini_client("gemini", Some("oauth"), None);

        let provider = get_oauth_provider_for_client(&cc, &[]).unwrap();

        assert_eq!(provider.provider_name(), "gemini");
        assert_eq!(provider.token_url(), "https://oauth2.googleapis.com/token");
    }

    #[test]
    fn gemini_config_provider_requires_issuer_stamp() {
        let user = empty_user_override("gateway-id", "https://gateway.example/token");
        let cc = make_gemini_client("gemini", Some("oauth"), Some(user));

        let (provider, is_stock) = gemini_oauth_provider_for_client(&cc, &[]);

        assert!(!is_stock);
        assert!(provider.requires_issuer_stamp());
    }

    #[test]
    fn gemini_stock_provider_grandfathers_legacy_tokens() {
        let cc = make_gemini_client("gemini", Some("oauth"), None);

        let (provider, is_stock) = gemini_oauth_provider_for_client(&cc, &[]);

        assert!(is_stock);
        assert!(!provider.requires_issuer_stamp());
    }

    #[test]
    fn openai_compatible_provider_joins_scopes_with_spaces() {
        let mut cfg = base_config();
        cfg.scopes = vec!["one".into(), "two".into(), "three".into()];

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert_eq!(provider.scopes(), "one two three");
    }

    #[test]
    fn openai_compatible_provider_prefers_redirect_uri_over_port() {
        let mut cfg = base_config();
        cfg.redirect_uri = Some("http://127.0.0.1:9000/cb".into());
        cfg.redirect_port = Some(9999);

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert_eq!(
            provider.fixed_redirect_uri().as_deref(),
            Some("http://127.0.0.1:9000/cb")
        );
    }

    #[test]
    fn openai_compatible_provider_ephemeral_when_no_redirect() {
        let mut cfg = base_config();
        cfg.redirect_uri = None;
        cfg.redirect_port = None;

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert!(provider.uses_localhost_redirect());
        assert!(provider.fixed_redirect_uri().is_none());
    }

    #[test]
    fn default_extra_token_params_is_empty() {
        let provider = OpenAICompatibleOAuthProvider {
            config: base_config(),
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert!(provider.extra_token_params().is_empty());
    }

    #[test]
    fn oauth_flow_device_code_parses() {
        let yaml = "client_id: x\ntoken_url: y\nflow: device_code";

        let cfg: OAuthConfig = serde_yaml::from_str(yaml).unwrap();

        assert!(matches!(cfg.flow, OAuthFlow::DeviceCode));
    }

    #[test]
    fn oauth_config_merge_preserves_device_authorization_url_when_user_omits() {
        let mut base = base_config();
        base.device_authorization_url = Some("https://base.example/device".into());
        let user = empty_user_override("user-id", "https://user.example/token");

        let merged = base.merge(user);

        assert_eq!(
            merged.device_authorization_url.as_deref(),
            Some("https://base.example/device")
        );
    }

    #[test]
    fn oauth_config_merge_user_device_authorization_url_wins() {
        let mut base = base_config();
        base.device_authorization_url = Some("https://base.example/device".into());
        let mut user = empty_user_override("user-id", "https://user.example/token");
        user.device_authorization_url = Some("https://user.example/device".into());

        let merged = base.merge(user);

        assert_eq!(
            merged.device_authorization_url.as_deref(),
            Some("https://user.example/device")
        );
    }

    #[test]
    fn oauth_config_merge_user_pkce_in_device_flow_wins() {
        let base = base_config();
        let mut user = empty_user_override("user-id", "https://user.example/token");
        user.use_pkce_in_device_flow = true;

        let merged = base.merge(user);

        assert!(merged.use_pkce_in_device_flow);
    }

    #[test]
    fn oauth_config_merge_user_resource_wins() {
        let mut base = base_config();
        base.resource = Some("https://base.example/".into());
        let mut user = empty_user_override("user-id", "https://user.example/token");
        user.resource = Some("https://user.example/".into());

        let merged = base.merge(user);

        assert_eq!(merged.resource.as_deref(), Some("https://user.example/"));
    }

    #[test]
    fn oauth_config_merge_preserves_resource_when_user_omits() {
        let mut base = base_config();
        base.resource = Some("https://base.example/".into());
        let user = empty_user_override("user-id", "https://user.example/token");

        let merged = base.merge(user);

        assert_eq!(merged.resource.as_deref(), Some("https://base.example/"));
    }

    #[test]
    fn oauth_config_merge_extends_extra_token_params() {
        let mut base = base_config();
        base.extra_token_params = IndexMap::from([
            ("audience".into(), "base".into()),
            ("kept".into(), "yes".into()),
        ]);
        let mut user = empty_user_override("user-id", "https://user.example/token");
        user.extra_token_params = IndexMap::from([("audience".into(), "user".into())]);

        let merged = base.merge(user);

        assert_eq!(
            merged
                .extra_token_params
                .get("audience")
                .map(String::as_str),
            Some("user")
        );
        assert_eq!(
            merged.extra_token_params.get("kept").map(String::as_str),
            Some("yes")
        );
    }

    #[test]
    fn openai_compatible_provider_exposes_device_authorization_url() {
        let mut cfg = base_config();
        cfg.device_authorization_url = Some("https://example/device".into());

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert_eq!(
            provider.device_authorization_url(),
            Some("https://example/device")
        );
    }

    #[test]
    fn openai_compatible_provider_device_authorization_url_none_when_unset() {
        let provider = OpenAICompatibleOAuthProvider {
            config: base_config(),
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert!(provider.device_authorization_url().is_none());
    }

    #[test]
    fn openai_compatible_provider_use_pkce_in_device_flow_defaults_false() {
        let provider = OpenAICompatibleOAuthProvider {
            config: base_config(),
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert!(!provider.use_pkce_in_device_flow());
    }

    #[test]
    fn openai_compatible_provider_use_pkce_in_device_flow_returns_true_when_set() {
        let mut cfg = base_config();
        cfg.use_pkce_in_device_flow = true;

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert!(provider.use_pkce_in_device_flow());
    }

    #[test]
    fn openai_compatible_provider_exposes_resource_and_extra_token_params() {
        let mut cfg = base_config();
        cfg.resource = Some("https://rs.example/".into());
        cfg.extra_token_params = IndexMap::from([("audience".into(), "gateway".into())]);

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert_eq!(provider.resource(), Some("https://rs.example/"));
        assert_eq!(provider.extra_token_params(), vec![("audience", "gateway")]);
    }

    #[test]
    fn parse_paste_input_full_callback_url() {
        let (code, state) =
            parse_paste_input("https://provider.example/oauth/callback?code=abc123&state=xyz")
                .unwrap();
        assert_eq!(code, "abc123");
        assert_eq!(state.as_deref(), Some("xyz"));
    }

    #[test]
    fn parse_paste_input_url_without_state() {
        let (code, state) =
            parse_paste_input("https://provider.example/oauth/callback?code=abc123").unwrap();
        assert_eq!(code, "abc123");
        assert!(state.is_none());
    }

    #[test]
    fn parse_paste_input_code_state_fragment() {
        let (code, state) = parse_paste_input("abc123#xyz").unwrap();
        assert_eq!(code, "abc123");
        assert_eq!(state.as_deref(), Some("xyz"));
    }

    #[test]
    fn parse_paste_input_bare_code() {
        let (code, state) = parse_paste_input("abc123").unwrap();
        assert_eq!(code, "abc123");
        assert!(state.is_none());
    }

    #[test]
    fn a_malformed_pasted_url_is_not_echoed_in_the_error() {
        let err = parse_paste_input("https://[bad?code=code-3q8z").unwrap_err();
        assert!(!format!("{err:#}").contains("code-3q8z"), "{err:#}");
    }

    #[test]
    fn parse_paste_input_url_missing_code_fails() {
        let err =
            parse_paste_input("https://provider.example/oauth/callback?state=xyz").unwrap_err();
        assert!(err.to_string().contains("code"), "unexpected error: {err}");
    }

    #[test]
    #[serial]
    fn ask_paste_input_round_trips_a_url_and_a_code_state_paste() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _tty = prompt_script::install(&[]);
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text(
                " https://provider.example/oauth/callback?code=abc123&state=xyz ".to_string(),
            ),
            PromptAnswer::Text("def456#uvw".to_string()),
        ]);
        let origin = Origin {
            agent_id: Some("paste-origin-x7x".to_string()),
            depth: 1,
            node: None,
        };

        let (code, state) =
            ask_paste_input(&prompter, "client-x", PASTE_QUESTION, &origin).unwrap();
        assert_eq!(code, "abc123");
        assert_eq!(state.as_deref(), Some("xyz"));
        let (code, state) =
            ask_paste_input(&prompter, "client-x", PASTE_QUESTION, &origin).unwrap();
        assert_eq!(code, "def456");
        assert_eq!(state.as_deref(), Some("uvw"));

        let requests = prompter.requests();
        assert_eq!(requests.len(), 2);
        for req in &requests {
            assert_eq!(req.action, PromptAction::Input);
            assert_eq!(req.origin, origin);
            assert_eq!(
                req.question,
                "Paste the authorization code or callback URL:"
            );
        }
    }

    #[test]
    #[serial]
    fn ask_paste_input_reports_a_cancel() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _tty = prompt_script::install(&[]);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);

        let err = ask_paste_input(&prompter, "client-x", PASTE_QUESTION, &Origin::detached())
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Operation was canceled by the user"),
            "{err}"
        );
    }

    /// The pasted code is a credential, so neither paste question lets it
    /// onto the event bus.
    #[test]
    #[serial]
    fn ask_paste_input_never_publishes_the_paste() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _tty = prompt_script::install(&[]);
        let sink = RecordingSink::install();
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("code-5r7x#state-5r7x".to_string()),
            PromptAnswer::Text(
                "http://localhost/callback?code=code-8m2w&state=state-8m2w".to_string(),
            ),
        ]);

        let (code, _) =
            ask_paste_input(&prompter, "client-x", PASTE_QUESTION, &Origin::detached()).unwrap();
        assert_eq!(code, "code-5r7x");
        let (code, _) = ask_paste_input(
            &prompter,
            "client-x",
            SANDBOX_PASTE_QUESTION,
            &Origin::detached(),
        )
        .unwrap();
        assert_eq!(code, "code-8m2w");

        let events = sink.drain();
        for question in [PASTE_QUESTION, SANDBOX_PASTE_QUESTION] {
            let (requested, answered) = prompt_events(events.clone(), question);
            assert_eq!(requested.len(), 1, "{requested:?}");
            assert!(
                matches!(answered.as_slice(), [Event::PromptAnswered { answer, .. }] if answer == "<redacted>"),
                "{answered:?}"
            );
        }
        let published = format!("{events:?}");
        assert!(!published.contains("code-5r7x"), "{published}");
        assert!(!published.contains("code-8m2w"), "{published}");
    }

    #[test]
    #[serial]
    fn ask_paste_input_bails_without_a_human_before_asking() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, true);
        let prompter = ScriptedPrompter::refusing();

        let err = ask_paste_input(&prompter, "client-x", PASTE_QUESTION, &Origin::detached())
            .unwrap_err();

        assert_eq!(err.to_string(), NO_HUMAN_FOR_OAUTH);
        assert!(prompter.requests().is_empty());
    }

    #[test]
    #[serial]
    fn ask_paste_input_refuses_without_a_terminal_before_asking() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _no_tty = prompt_script::install_non_interactive();
        let prompter = ScriptedPrompter::refusing();

        let err = ask_paste_input(&prompter, "client-x", PASTE_QUESTION, &Origin::detached())
            .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to sign in to 'client-x' with OAuth non-interactively. Re-run in a terminal."
        );
        assert!(prompter.requests().is_empty());
    }

    #[test]
    #[serial]
    fn ensure_paste_can_be_asked_refuses_without_a_terminal() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _no_tty = prompt_script::install_non_interactive();

        let err = ensure_paste_can_be_asked(&ScriptedPrompter::refusing(), "client-x").unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to sign in to 'client-x' with OAuth non-interactively. Re-run in a terminal."
        );
    }

    /// A paste-flow provider (no fixed or localhost redirect) that fails the
    /// test if anything reads its authorize URL, which the flow needs both
    /// to print the URL and to open the browser.
    struct UnreachableAuthorizeProvider;

    impl OAuthProvider for UnreachableAuthorizeProvider {
        fn provider_name(&self) -> &str {
            "stub"
        }

        fn client_id(&self) -> &str {
            "stub-client"
        }

        fn authorize_url(&self) -> &str {
            panic!("the authorize URL was built before the paste flow was refused")
        }

        fn token_url(&self) -> &str {
            "https://as.example/token"
        }

        fn redirect_uri(&self) -> &str {
            "urn:ietf:wg:oauth:2.0:oob"
        }

        fn scopes(&self) -> String {
            String::new()
        }
    }

    #[tokio::test]
    #[serial]
    async fn paste_flow_without_a_terminal_refuses_before_building_the_authorize_url() {
        let _headless = AtomicFlagGuard::set(&HEADLESS, false);
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _no_tty = prompt_script::install_non_interactive();
        let prompter = ScriptedPrompter::refusing();

        let err = run_pkce_flow(
            &UnreachableAuthorizeProvider,
            "client-x",
            &prompter,
            &Origin::detached(),
            &create_abort_signal(),
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            "Refusing to sign in to 'client-x' with OAuth non-interactively. Re-run in a terminal."
        );
        assert!(prompter.requests().is_empty());
    }

    #[test]
    fn parse_paste_input_empty_fails() {
        let err = parse_paste_input("").unwrap_err();
        assert!(err.to_string().contains("Empty"), "unexpected error: {err}");
    }

    struct ScriptedSignInUi {
        events: parking_lot::Mutex<Vec<SignInEvent>>,
        pastes: parking_lot::Mutex<Option<sync::mpsc::UnboundedReceiver<String>>>,
    }

    impl ScriptedSignInUi {
        fn new() -> (Self, sync::mpsc::UnboundedSender<String>) {
            let (tx, rx) = sync::mpsc::unbounded_channel();
            let ui = Self {
                events: parking_lot::Mutex::new(Vec::new()),
                pastes: parking_lot::Mutex::new(Some(rx)),
            };
            (ui, tx)
        }

        fn rejections(&self) -> Vec<String> {
            self.events
                .lock()
                .iter()
                .filter_map(|event| match event {
                    SignInEvent::PasteRejected(msg) => Some(msg.clone()),
                    _ => None,
                })
                .collect()
        }

        fn events(&self) -> Vec<SignInEvent> {
            self.events.lock().clone()
        }
    }

    impl SignInUi for ScriptedSignInUi {
        fn show(&self, event: SignInEvent) {
            self.events.lock().push(event);
        }

        fn pastes(&self) -> sync::mpsc::UnboundedReceiver<String> {
            self.pastes
                .lock()
                .take()
                .expect("one paste receiver per flow")
        }
    }

    fn unused_loopback_redirect() -> String {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        format!("http://127.0.0.1:{port}/callback")
    }

    fn abort_after(delay: Duration) -> (AbortSignal, Instant) {
        let abort = create_abort_signal();
        let setter = abort.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            setter.set_ctrlc();
        });
        (abort, Instant::now() + delay)
    }

    async fn send_to_loopback(redirect_uri: &str, request_path: &str) -> String {
        let authority = redirect_uri.parse::<Url>().unwrap().authority().to_string();
        let mut stream = loop {
            match tokio::net::TcpStream::connect(&authority).await {
                Ok(stream) => break stream,
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        };
        stream
            .write_all(
                format!("GET {request_path} HTTP/1.1\r\nHost: {authority}\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        response
    }

    #[tokio::test]
    async fn a_sign_in_ui_wait_returns_the_browser_callback() {
        let redirect_uri = unused_loopback_redirect();
        let (ui, _pastes) = ScriptedSignInUi::new();
        let client_uri = redirect_uri.clone();
        let client = tokio::spawn(async move {
            send_to_loopback(&client_uri, "/callback?code=code-8m3w&state=state-8m3w").await
        });

        let (code, state) = tokio::time::timeout(
            Duration::from_secs(5),
            capture_with_ui(&ui, Some(&redirect_uri), &create_abort_signal()),
        )
        .await
        .expect("the callback must end the wait")
        .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("the client must read the response")
            .unwrap();

        assert_eq!(code, "code-8m3w");
        assert_eq!(state.as_deref(), Some("state-8m3w"));
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
        assert!(ui.rejections().is_empty());
    }

    #[tokio::test]
    async fn a_listener_wait_returns_the_browser_callback() {
        let redirect_uri = unused_loopback_redirect();
        let client_uri = redirect_uri.clone();
        let client = tokio::spawn(async move {
            send_to_loopback(&client_uri, "/callback?code=code-2h7c&state=state-2h7c").await
        });

        let (code, state) = tokio::time::timeout(
            Duration::from_secs(5),
            listen_for_oauth_callback(&redirect_uri, &create_abort_signal()),
        )
        .await
        .expect("the callback must end the wait")
        .unwrap();
        let response = tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("the client must read the response")
            .unwrap();

        assert_eq!(code, "code-2h7c");
        assert_eq!(state, "state-2h7c");
        assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    }

    #[tokio::test]
    async fn a_listener_wait_answers_404_off_the_callback_path_and_keeps_waiting() {
        let redirect_uri = unused_loopback_redirect();
        let client_uri = redirect_uri.clone();
        let client = tokio::spawn(async move {
            let stray = send_to_loopback(&client_uri, "/favicon.ico").await;
            let callback =
                send_to_loopback(&client_uri, "/callback?code=code-5r1j&state=state-5r1j").await;
            (stray, callback)
        });

        let (code, state) = tokio::time::timeout(
            Duration::from_secs(5),
            listen_for_oauth_callback(&redirect_uri, &create_abort_signal()),
        )
        .await
        .expect("the callback must end the wait")
        .unwrap();
        let (stray, callback) = tokio::time::timeout(Duration::from_secs(5), client)
            .await
            .expect("the client must read both responses")
            .unwrap();

        assert!(stray.starts_with("HTTP/1.1 404 Not Found"), "{stray}");
        assert!(callback.starts_with("HTTP/1.1 200 OK"), "{callback}");
        assert_eq!(code, "code-5r1j");
        assert_eq!(state, "state-5r1j");
    }

    #[tokio::test]
    async fn a_listener_wait_is_cancelled_within_a_second_of_the_abort() {
        let redirect_uri = unused_loopback_redirect();
        let (abort, aborted_at) = abort_after(Duration::from_millis(100));

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            listen_for_oauth_callback(&redirect_uri, &abort),
        )
        .await
        .expect("the abort must end the wait")
        .unwrap_err();

        assert!(err.is::<SignInCancelled>(), "{err:?}");
        assert_eq!(err.to_string(), "Sign-in cancelled. Nothing was saved.");
        assert!(aborted_at.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_sign_in_ui_wait_is_cancelled_within_a_second_of_the_abort() {
        let redirect_uri = unused_loopback_redirect();
        let (ui, _pastes) = ScriptedSignInUi::new();
        let (abort, aborted_at) = abort_after(Duration::from_millis(100));

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            capture_with_ui(&ui, Some(&redirect_uri), &abort),
        )
        .await
        .expect("the abort must end the wait")
        .unwrap_err();

        assert!(err.is::<SignInCancelled>(), "{err:?}");
        assert_eq!(err.to_string(), "Sign-in cancelled. Nothing was saved.");
        assert!(aborted_at.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_device_code_wait_is_cancelled_within_a_second_of_the_abort() {
        let silent_endpoint = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut cfg = base_config();
        cfg.flow = OAuthFlow::DeviceCode;
        cfg.device_authorization_url = Some(format!(
            "http://{}/device",
            silent_endpoint.local_addr().unwrap()
        ));
        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "client-d".into(),
            requires_issuer_stamp: false,
        };
        let (abort, aborted_at) = abort_after(Duration::from_millis(100));

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            run_device_code_flow(&provider, "client-d", None, &abort),
        )
        .await
        .expect("the abort must end the wait")
        .unwrap_err();

        assert!(err.is::<SignInCancelled>(), "{err:?}");
        assert_eq!(err.to_string(), "Sign-in cancelled. Nothing was saved.");
        assert!(aborted_at.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn a_paste_that_arrives_before_the_callback_signs_in() {
        let redirect_uri = unused_loopback_redirect();
        let (ui, pastes) = ScriptedSignInUi::new();
        pastes.send(" code-4t9k#state-4t9k ".to_string()).unwrap();

        let (code, state) = tokio::time::timeout(
            Duration::from_secs(5),
            capture_with_ui(&ui, Some(&redirect_uri), &create_abort_signal()),
        )
        .await
        .expect("the paste must end the wait")
        .unwrap();

        assert_eq!(code, "code-4t9k");
        assert_eq!(state.as_deref(), Some("state-4t9k"));
        assert!(ui.rejections().is_empty());
    }

    #[tokio::test]
    async fn a_malformed_paste_is_rejected_and_a_later_valid_paste_signs_in() {
        let (ui, pastes) = ScriptedSignInUi::new();
        pastes
            .send("https://[bad?code=code-3q8z".to_string())
            .unwrap();
        pastes
            .send("http://127.0.0.1:1/callback?code=code-6v2p&state=state-6v2p".to_string())
            .unwrap();

        let (code, state) = tokio::time::timeout(
            Duration::from_secs(5),
            capture_with_ui(&ui, None, &create_abort_signal()),
        )
        .await
        .expect("the valid paste must end the wait")
        .unwrap();

        assert_eq!(code, "code-6v2p");
        assert_eq!(state.as_deref(), Some("state-6v2p"));
        let rejections = ui.rejections();
        assert_eq!(rejections.len(), 1, "{rejections:?}");
        assert!(!rejections[0].contains("code-3q8z"), "{rejections:?}");
    }

    /// A prompter with a human at a terminal and `ui` drawing the sign-in.
    struct SignInPrompter(ScriptedSignInUi);

    impl fmt::Debug for SignInPrompter {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("SignInPrompter")
        }
    }

    impl Prompter for SignInPrompter {
        fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
            panic!("a sign-in with a UI asked the prompter: {req:?}")
        }

        fn reach(&self) -> Reach {
            Reach::Human
        }

        fn sign_in_ui(&self) -> Option<&dyn SignInUi> {
            Some(&self.0)
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn sign_in_prompter() -> (SignInPrompter, sync::mpsc::UnboundedSender<String>) {
        let (ui, pastes) = ScriptedSignInUi::new();
        (SignInPrompter(ui), pastes)
    }

    fn provider_with(config: OAuthConfig, client_name: &str) -> OpenAICompatibleOAuthProvider {
        OpenAICompatibleOAuthProvider {
            config,
            client_name: client_name.into(),
            requires_issuer_stamp: false,
        }
    }

    /// Answers every request with the JSON its path is routed to, `{}`
    /// off the routes, and gives back the server's base URL.
    async fn json_server(routes: &'static [(&'static str, &'static str)]) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let mut reader = BufReader::new(stream);
                let mut request_line = String::new();
                reader.read_line(&mut request_line).await.unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).await.unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = header.split_once(':')
                        && name.eq_ignore_ascii_case("content-length")
                    {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).await.unwrap();
                let path = request_line.split_whitespace().nth(1).unwrap_or_default();
                let reply = routes
                    .iter()
                    .find(|(route, _)| *route == path)
                    .map_or("{}", |(_, reply)| reply);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                );
                reader
                    .get_mut()
                    .write_all(response.as_bytes())
                    .await
                    .unwrap();
            }
        });
        base
    }

    /// The listener flow reports its link to the UI instead of printing
    /// it, and a cancel ends it with the typed error.
    #[tokio::test]
    #[serial]
    async fn a_sign_in_ui_gets_the_listener_link_and_nothing_is_printed() {
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let mut cfg = base_config();
        cfg.redirect_port = None;
        let provider = provider_with(cfg, "client-l");
        let (prompter, _pastes) = sign_in_prompter();
        let (abort, _) = abort_after(Duration::from_millis(100));

        #[cfg(unix)]
        let (saved, mut reader) = crate::testing::capture_stdout_and_stderr();
        let result = tokio::time::timeout(
            Duration::from_secs(5),
            run_pkce_flow(
                &provider,
                "client-l",
                &prompter,
                &Origin::detached(),
                &abort,
            ),
        )
        .await;
        #[cfg(unix)]
        {
            drop(saved);
            let printed = crate::testing::read_all(&mut reader);
            assert!(!printed.contains("Open this URL"), "{printed}");
            assert!(!printed.contains("Waiting for OAuth callback"), "{printed}");
        }

        let err = result.expect("the abort must end the wait").unwrap_err();
        assert!(err.is::<SignInCancelled>(), "{err:?}");
        let events = prompter.0.events();
        assert!(
            matches!(
                events.as_slice(),
                [SignInEvent::Opened { client, url, mode: CaptureMode::Listener, .. }]
                    if client == "client-l" && url.starts_with("https://base.example/authorize?")
            ),
            "{events:?}"
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_sign_in_ui_in_a_sandbox_gets_the_paste_mode_and_its_hint() {
        let _sandbox = crate::testing::EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let provider = provider_with(base_config(), "client-s");
        let (prompter, _pastes) = sign_in_prompter();
        let (abort, _) = abort_after(Duration::from_millis(100));

        let err = tokio::time::timeout(
            Duration::from_secs(5),
            run_pkce_flow(
                &provider,
                "client-s",
                &prompter,
                &Origin::detached(),
                &abort,
            ),
        )
        .await
        .expect("the abort must end the wait")
        .unwrap_err();

        assert!(err.is::<SignInCancelled>(), "{err:?}");
        let events = prompter.0.events();
        let hint = sandbox_paste_hint("http://127.0.0.1:1234/callback");
        assert!(
            matches!(
                events.as_slice(),
                [
                    SignInEvent::Opened { mode: CaptureMode::SandboxPaste, .. },
                    SignInEvent::Note(note),
                ] if *note == hint
            ),
            "{events:?}"
        );
    }

    /// A pasted code with no state signs in, with the skipped CSRF check
    /// reported to the UI.
    #[test]
    #[serial]
    fn a_paste_without_state_signs_in_and_notes_the_skipped_check() {
        with_temp_cache(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                let base =
                    json_server(&[("/token", r#"{"access_token":"at","expires_in":3600}"#)]).await;
                let mut cfg = base_config();
                cfg.redirect_uri = Some("https://provider.example/callback".into());
                cfg.redirect_port = None;
                cfg.token_url = format!("{base}/token");
                let provider = provider_with(cfg, "client-paste-note");
                let (prompter, pastes) = sign_in_prompter();
                pastes.send("code-only".to_string()).unwrap();

                tokio::time::timeout(
                    Duration::from_secs(5),
                    run_pkce_flow(
                        &provider,
                        "client-paste-note",
                        &prompter,
                        &Origin::detached(),
                        &create_abort_signal(),
                    ),
                )
                .await
                .expect("the paste must end the wait")
                .unwrap();

                let events = prompter.0.events();
                assert!(
                    matches!(
                        events.as_slice(),
                        [
                            SignInEvent::Opened { mode: CaptureMode::Paste, .. },
                            SignInEvent::Note(note),
                        ] if note == NO_STATE_WARNING
                    ),
                    "{events:?}"
                );
            });
        });
    }

    /// The device-code flow shows its code to the UI and reports a
    /// `slow_down` as a note instead of printing either.
    #[tokio::test]
    #[serial]
    async fn a_sign_in_ui_gets_the_device_code_and_the_slow_down_note() {
        let base = json_server(&[
            (
                "/device",
                r#"{"device_code":"d","user_code":"U-1","verification_uri":"http://127.0.0.1:1/v","interval":0,"expires_in":60}"#,
            ),
            ("/token", r#"{"error":"slow_down"}"#),
        ])
        .await;
        let mut cfg = base_config();
        cfg.flow = OAuthFlow::DeviceCode;
        cfg.device_authorization_url = Some(format!("{base}/device"));
        cfg.token_url = format!("{base}/token");
        let provider = provider_with(cfg, "client-d");
        let (prompter, _pastes) = sign_in_prompter();
        let origin = Origin::detached();
        let abort = create_abort_signal();
        // The slowed-down poll waits five seconds; the cancel ends it.
        let cancel_on_the_note = async {
            while !prompter
                .0
                .events()
                .iter()
                .any(|event| matches!(event, SignInEvent::Note(_)))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            abort.set_ctrlc();
        };

        #[cfg(unix)]
        let (saved, mut reader) = crate::testing::capture_stdout_and_stderr();
        let (result, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_secs(5),
                run_oauth_flow(&provider, "client-d", &prompter, &origin, &abort),
            ),
            cancel_on_the_note,
        );
        #[cfg(unix)]
        {
            drop(saved);
            let printed = crate::testing::read_all(&mut reader);
            assert!(!printed.contains("Enter code"), "{printed}");
            assert!(!printed.contains("Server requested"), "{printed}");
        }

        let err = result.expect("the abort must end the wait").unwrap_err();
        assert!(err.is::<SignInCancelled>(), "{err:?}");
        let events = prompter.0.events();
        assert!(
            matches!(
                events.as_slice(),
                [
                    SignInEvent::Opened {
                        url,
                        mode: CaptureMode::DeviceCode { code, uri },
                        ..
                    },
                    SignInEvent::Note(note),
                ] if code == "U-1"
                    && uri == "http://127.0.0.1:1/v"
                    && url == "http://127.0.0.1:1/v"
                    && note == "Server requested slower polling; increasing interval to 5s."
            ),
            "{events:?}"
        );
    }

    #[test]
    #[serial]
    fn code_capture_listens_on_the_host() {
        let _sandbox = crate::testing::EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        assert_eq!(code_capture(true), CodeCapture::Listener);
        assert_eq!(code_capture(false), CodeCapture::Paste);
    }

    #[test]
    #[serial]
    fn code_capture_pastes_the_redirect_inside_a_sandbox() {
        let _sandbox = crate::testing::EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        assert_eq!(code_capture(true), CodeCapture::SandboxPaste);
        assert_eq!(code_capture(false), CodeCapture::Paste);
    }

    #[test]
    fn sandbox_paste_hint_names_the_unreachable_callback() {
        let hint = sandbox_paste_hint("http://127.0.0.1:63066/callback");
        assert!(hint.contains("http://127.0.0.1:63066/callback"), "{hint}");
        assert!(hint.contains("address bar"), "{hint}");
    }

    #[test]
    fn parse_paste_input_failed_loopback_redirect_yields_code_and_state() {
        let (code, state) =
            parse_paste_input("http://127.0.0.1:63066/callback?code=abc123&state=xyz").unwrap();
        assert_eq!(code, "abc123");
        assert_eq!(state.as_deref(), Some("xyz"));
    }

    #[test]
    fn openai_compatible_provider_fixed_redirect_uri_none_for_public_url() {
        let mut cfg = base_config();
        cfg.redirect_uri = Some("https://provider.example.com/callback".into());
        cfg.redirect_port = None;

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert!(provider.fixed_redirect_uri().is_none());
    }

    #[test]
    fn openai_compatible_provider_fixed_redirect_uri_some_for_localhost() {
        let mut cfg = base_config();
        cfg.redirect_uri = Some("http://127.0.0.1:9999/cb".into());
        cfg.redirect_port = None;

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert_eq!(
            provider.fixed_redirect_uri().as_deref(),
            Some("http://127.0.0.1:9999/cb")
        );
    }

    #[test]
    fn openai_compatible_provider_fixed_redirect_uri_some_for_localhost_hostname() {
        let mut cfg = base_config();
        cfg.redirect_uri = Some("http://localhost:9999/cb".into());
        cfg.redirect_port = None;

        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        assert_eq!(
            provider.fixed_redirect_uri().as_deref(),
            Some("http://localhost:9999/cb")
        );
    }

    #[test]
    fn oauth_config_serde_roundtrip_device_code_yaml() {
        let yaml = r#"
client_id: my-client
token_url: https://auth.example/oauth/token
device_authorization_url: https://auth.example/oauth/device_authorization
flow: device_code
token_request_format: form_url_encoded
use_pkce_in_device_flow: true
scopes:
  - read
  - write
"#;

        let cfg: OAuthConfig = serde_yaml::from_str(yaml).unwrap();

        assert_eq!(cfg.client_id, "my-client");
        assert_eq!(cfg.token_url, "https://auth.example/oauth/token");
        assert_eq!(
            cfg.device_authorization_url.as_deref(),
            Some("https://auth.example/oauth/device_authorization")
        );
        assert!(matches!(cfg.flow, OAuthFlow::DeviceCode));
        assert!(matches!(
            cfg.token_request_format,
            Some(TokenRequestFormat::FormUrlEncoded)
        ));
        assert!(cfg.use_pkce_in_device_flow);
        assert_eq!(cfg.scopes, vec!["read", "write"]);
    }

    #[test]
    fn oauth_config_serde_parses_resource_and_extra_token_params() {
        let yaml = r#"
flow: device_code
client_id: 1a2b3c4d-1a2b-1234-987a-1a2b3c4d5e6f
device_authorization_url: https://some.site.com/oauth/device_authorization
token_url: https://some.site.com/oauth/token
scopes: [invoke]
resource: https://some.site.com/
extra_token_params:
  audience: me
"#;

        let cfg: OAuthConfig = serde_yaml::from_str(yaml).unwrap();

        assert!(matches!(cfg.flow, OAuthFlow::DeviceCode));
        assert_eq!(cfg.resource.as_deref(), Some("https://some.site.com/"));
        assert_eq!(
            cfg.extra_token_params.get("audience").map(String::as_str),
            Some("me")
        );
        assert_eq!(cfg.scopes, vec!["invoke"]);
    }

    struct ResourceStubProvider;

    impl OAuthProvider for ResourceStubProvider {
        fn provider_name(&self) -> &str {
            "stub"
        }

        fn client_id(&self) -> &str {
            "stub-client"
        }

        fn authorize_url(&self) -> &str {
            "https://as.example/authorize"
        }

        fn token_url(&self) -> &str {
            "https://as.example/token"
        }

        fn redirect_uri(&self) -> &str {
            ""
        }

        fn scopes(&self) -> String {
            String::new()
        }

        fn token_request_format(&self) -> TokenRequestFormat {
            TokenRequestFormat::FormUrlEncoded
        }

        fn extra_token_params(&self) -> Vec<(&str, &str)> {
            vec![("resource", "https://rs.example/mcp")]
        }
    }

    #[test]
    fn build_token_request_appends_extra_token_params_to_form_body() {
        let provider = ResourceStubProvider;

        let request = build_token_request(
            &ReqwestClient::new(),
            &provider,
            &[("grant_type", "authorization_code")],
        )
        .build()
        .unwrap();

        let body = str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(
            body.contains("resource=https%3A%2F%2Frs.example%2Fmcp"),
            "body missing resource param: {body}"
        );
        assert!(
            body.contains("grant_type=authorization_code"),
            "body missing grant_type param: {body}"
        );
    }

    #[test]
    fn build_token_request_appends_first_class_resource_to_form_body() {
        let mut cfg = base_config();
        cfg.resource = Some("https://rs.example/".into());
        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        let request = build_token_request(
            &ReqwestClient::new(),
            &provider,
            &[("grant_type", "refresh_token")],
        )
        .build()
        .unwrap();

        let body = str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(
            body.contains("resource=https%3A%2F%2Frs.example%2F"),
            "body missing resource param: {body}"
        );
        assert!(
            body.contains("grant_type=refresh_token"),
            "body missing grant_type param: {body}"
        );
    }

    struct CollidingResourceStubProvider;

    impl OAuthProvider for CollidingResourceStubProvider {
        fn provider_name(&self) -> &str {
            "stub"
        }

        fn client_id(&self) -> &str {
            "stub-client"
        }

        fn authorize_url(&self) -> &str {
            "https://as.example/authorize"
        }

        fn token_url(&self) -> &str {
            "https://as.example/token"
        }

        fn redirect_uri(&self) -> &str {
            ""
        }

        fn scopes(&self) -> String {
            String::new()
        }

        fn token_request_format(&self) -> TokenRequestFormat {
            TokenRequestFormat::FormUrlEncoded
        }

        fn resource(&self) -> Option<&str> {
            Some("first-class")
        }

        fn extra_token_params(&self) -> Vec<(&str, &str)> {
            vec![("resource", "override")]
        }
    }

    #[test]
    fn build_token_request_extra_token_params_win_resource_collision() {
        let provider = CollidingResourceStubProvider;

        let request = build_token_request(
            &ReqwestClient::new(),
            &provider,
            &[("grant_type", "authorization_code")],
        )
        .build()
        .unwrap();

        let body = str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(
            body.contains("resource=override"),
            "extra_token_params did not win collision: {body}"
        );
        assert!(
            !body.contains("first-class"),
            "first-class resource not overridden: {body}"
        );
    }

    struct JsonCollidingResourceStubProvider;

    impl OAuthProvider for JsonCollidingResourceStubProvider {
        fn provider_name(&self) -> &str {
            "stub"
        }

        fn client_id(&self) -> &str {
            "stub-client"
        }

        fn authorize_url(&self) -> &str {
            "https://as.example/authorize"
        }

        fn token_url(&self) -> &str {
            "https://as.example/token"
        }

        fn redirect_uri(&self) -> &str {
            ""
        }

        fn scopes(&self) -> String {
            String::new()
        }

        fn token_request_format(&self) -> TokenRequestFormat {
            TokenRequestFormat::Json
        }

        fn resource(&self) -> Option<&str> {
            Some("first-class")
        }

        fn extra_token_params(&self) -> Vec<(&str, &str)> {
            vec![("resource", "override")]
        }
    }

    #[test]
    fn build_token_request_extra_token_params_win_resource_collision_json() {
        let provider = JsonCollidingResourceStubProvider;

        let request = build_token_request(
            &ReqwestClient::new(),
            &provider,
            &[("grant_type", "authorization_code")],
        )
        .build()
        .unwrap();

        let body = str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(
            body.contains(r#""resource":"override""#),
            "extra_token_params did not win collision: {body}"
        );
        assert!(
            !body.contains("first-class"),
            "first-class resource not overridden: {body}"
        );
    }

    #[test]
    fn build_token_request_omits_resource_when_unset() {
        let provider = OpenAICompatibleOAuthProvider {
            config: base_config(),
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        let request = build_token_request(
            &ReqwestClient::new(),
            &provider,
            &[("grant_type", "refresh_token")],
        )
        .build()
        .unwrap();

        let body = str::from_utf8(request.body().unwrap().as_bytes().unwrap()).unwrap();
        assert!(
            !body.contains("resource="),
            "unexpected resource param: {body}"
        );
    }

    #[test]
    fn build_authorize_url_includes_resource_when_set() {
        let mut cfg = base_config();
        cfg.resource = Some("https://rs.example/".into());
        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        let url = build_authorize_url(
            &provider,
            "http://127.0.0.1:1234/callback",
            "challenge",
            "state",
        );
        assert!(
            url.contains("&resource=https%3A%2F%2Frs.example%2F"),
            "authorize URL missing resource param: {url}"
        );
    }

    #[test]
    fn build_authorize_url_omits_resource_when_none() {
        let provider = OpenAICompatibleOAuthProvider {
            config: base_config(),
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        let url = build_authorize_url(
            &provider,
            "http://127.0.0.1:1234/callback",
            "challenge",
            "state",
        );
        assert!(
            !url.contains("resource="),
            "unexpected resource param: {url}"
        );
    }

    #[test]
    fn build_authorize_url_extra_authorize_params_win_resource_collision() {
        let mut cfg = base_config();
        cfg.resource = Some("first-class".into());
        cfg.extra_authorize_params = IndexMap::from([("resource".into(), "override".into())]);
        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        let url = build_authorize_url(
            &provider,
            "http://127.0.0.1:1234/callback",
            "challenge",
            "state",
        );
        assert_eq!(
            url.matches("resource=").count(),
            1,
            "resource param not deduped: {url}"
        );
        assert!(
            url.contains("&resource=override"),
            "extra_authorize_params did not win collision: {url}"
        );
        assert!(
            !url.contains("first-class"),
            "first-class resource not overridden: {url}"
        );
    }

    #[test]
    fn build_device_authorization_params_includes_resource_when_set() {
        let mut cfg = base_config();
        cfg.resource = Some("https://rs.example/".into());
        let provider = OpenAICompatibleOAuthProvider {
            config: cfg,
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        let params = build_device_authorization_params(&provider, "a b", None);
        assert!(
            params.contains(&("resource", "https://rs.example/")),
            "device params missing resource: {params:?}"
        );
    }

    #[test]
    fn build_device_authorization_params_omits_resource_when_none() {
        let provider = OpenAICompatibleOAuthProvider {
            config: base_config(),
            client_name: "test".into(),
            requires_issuer_stamp: false,
        };

        let params = build_device_authorization_params(&provider, "a b", Some("challenge"));
        assert!(
            !params.iter().any(|(key, _)| *key == "resource"),
            "unexpected resource param: {params:?}"
        );
    }

    #[test]
    #[serial]
    fn save_oauth_tokens_roundtrips_and_leaves_no_tmp_file() {
        with_temp_cache(|| {
            let tokens = OAuthTokens {
                access_token: "at-123".into(),
                refresh_token: Some("rt-456".into()),
                expires_at: 1234567890,
                account_id: Some("acct-789".into()),
                issuer: None,
            };

            save_oauth_tokens("atomic-test", &ResourceStubProvider, &tokens).unwrap();

            let loaded = load_oauth_tokens("atomic-test").unwrap();
            assert_eq!(loaded.access_token, "at-123");
            assert_eq!(loaded.refresh_token.as_deref(), Some("rt-456"));
            assert_eq!(loaded.expires_at, 1234567890);
            assert_eq!(loaded.account_id.as_deref(), Some("acct-789"));

            let dir = paths::oauth_tokens_dir();
            let leftover_tmp = fs::read_dir(&dir)
                .unwrap()
                .any(|e| e.unwrap().file_name().to_string_lossy().ends_with(".tmp"));
            assert!(!leftover_tmp, "temp file left behind in {dir:?}");

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(paths::token_file("atomic-test"))
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "token file mode was {mode:o}");
            }
        });
    }

    #[test]
    #[serial]
    fn prepare_rejected_valid_file_token_attempts_refresh_branch() {
        with_temp_cache(|| {
            let client_name = "prepare-rejected-branch-test";
            let expires_at = Utc::now().timestamp() + 3600;
            save_oauth_tokens(
                client_name,
                &ResourceStubProvider,
                &OAuthTokens {
                    access_token: "rejected-at".into(),
                    refresh_token: None,
                    expires_at,
                    account_id: None,
                    issuer: None,
                },
            )
            .unwrap();
            set_access_token(client_name, "rejected-at".into(), expires_at, None);
            assert!(distrust_access_token(client_name, "rejected-at"));

            let err = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(prepare_oauth_access_token(
                    &ReqwestClient::new(),
                    &ResourceStubProvider,
                    client_name,
                ))
                .unwrap_err()
                .to_string();

            // The timestamp-valid but rejected file token must not be trusted;
            // the refresh branch is taken and bails on the missing refresh token.
            assert!(err.contains("No refresh token"), "unexpected error: {err}");
        });
    }

    #[test]
    #[serial]
    fn prepare_trusts_differing_unmarked_valid_file_token() {
        with_temp_cache(|| {
            let client_name = "prepare-differing-token-test";
            let expires_at = Utc::now().timestamp() + 3600;
            set_access_token(client_name, "rejected-at".into(), expires_at, None);
            assert!(distrust_access_token(client_name, "rejected-at"));
            save_oauth_tokens(
                client_name,
                &ResourceStubProvider,
                &OAuthTokens {
                    access_token: "fresh-at".into(),
                    refresh_token: None,
                    expires_at,
                    account_id: None,
                    issuer: None,
                },
            )
            .unwrap();

            let ready = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(prepare_oauth_access_token(
                    &ReqwestClient::new(),
                    &ResourceStubProvider,
                    client_name,
                ))
                .unwrap();

            assert!(ready);
            assert_eq!(get_access_token(client_name).unwrap(), "fresh-at");
            assert!(
                !is_rejected(client_name, "rejected-at"),
                "marker not cleared after successful prepare"
            );
        });
    }

    #[test]
    #[serial]
    fn store_tokens_caches_token_and_clears_rejection() {
        with_temp_cache(|| {
            let client_name = "store-tokens-test";
            let expires_at = Utc::now().timestamp() + 3600;
            set_access_token(client_name, "old-at".into(), expires_at, None);
            assert!(distrust_access_token(client_name, "old-at"));

            store_tokens(
                client_name,
                &ResourceStubProvider,
                OAuthTokens {
                    access_token: "fresh-at".into(),
                    refresh_token: None,
                    expires_at,
                    account_id: None,
                    issuer: None,
                },
            )
            .unwrap();

            assert_eq!(get_access_token(client_name).unwrap(), "fresh-at");
            assert!(is_valid_access_token(client_name));
            assert!(
                !is_rejected(client_name, "old-at"),
                "rejection marker not cleared by store_tokens"
            );
        });
    }

    fn write_raw_token_file(client_name: &str, json: &str) {
        let path = paths::token_file(client_name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, json).unwrap();
    }

    #[test]
    #[serial]
    fn save_oauth_tokens_stamps_issuer_fingerprint() {
        with_temp_cache(|| {
            save_oauth_tokens(
                "issuer-stamp-test",
                &ResourceStubProvider,
                &OAuthTokens {
                    access_token: "at".into(),
                    refresh_token: None,
                    expires_at: 1234567890,
                    account_id: None,
                    issuer: None,
                },
            )
            .unwrap();

            let loaded = load_oauth_tokens("issuer-stamp-test").unwrap();
            assert_eq!(
                loaded.issuer.as_deref(),
                Some("https://as.example/token|stub-client")
            );
        });
    }

    #[test]
    #[serial]
    fn prepare_rejects_unexpired_tokens_with_mismatched_issuer() {
        with_temp_cache(|| {
            let client_name = "issuer-mismatch-valid-test";
            let expires_at = Utc::now().timestamp() + 3600;
            write_raw_token_file(
                client_name,
                &format!(
                    r#"{{"access_token":"foreign-at","expires_at":{expires_at},"issuer":"https://old.example/token|old-client"}}"#
                ),
            );

            let ready = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(prepare_oauth_access_token(
                    &ReqwestClient::new(),
                    &ResourceStubProvider,
                    client_name,
                ))
                .unwrap();

            assert!(!ready);
            assert!(
                get_access_token(client_name).is_err(),
                "foreign token must not enter the cache"
            );
        });
    }

    #[test]
    #[serial]
    fn prepare_rejects_expired_mismatched_issuer_without_refreshing() {
        with_temp_cache(|| {
            let client_name = "issuer-mismatch-expired-test";
            write_raw_token_file(
                client_name,
                r#"{"access_token":"foreign-at","refresh_token":"foreign-rt","expires_at":0,"issuer":"https://old.example/token|old-client"}"#,
            );

            // A refresh attempt would POST to the stub's token_url and fail
            // with a transport error; Ok(false) proves the refresh token was
            // never forwarded.
            let ready = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(prepare_oauth_access_token(
                    &ReqwestClient::new(),
                    &ResourceStubProvider,
                    client_name,
                ))
                .unwrap();

            assert!(!ready);
        });
    }

    #[test]
    #[serial]
    fn prepare_accepts_legacy_tokens_without_issuer() {
        with_temp_cache(|| {
            let client_name = "issuer-legacy-test";
            let expires_at = Utc::now().timestamp() + 3600;
            write_raw_token_file(
                client_name,
                &format!(r#"{{"access_token":"legacy-at","expires_at":{expires_at}}}"#),
            );

            let ready = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(prepare_oauth_access_token(
                    &ReqwestClient::new(),
                    &ResourceStubProvider,
                    client_name,
                ))
                .unwrap();

            assert!(ready);
            assert_eq!(get_access_token(client_name).unwrap(), "legacy-at");
        });
    }

    #[test]
    #[serial]
    fn prepare_rejects_legacy_tokens_for_claude_config_provider() {
        with_temp_cache(|| {
            let client_name = "issuer-legacy-claude-config-test";
            let user = empty_user_override("gateway-id", "https://gateway.example/token");
            let cc = make_claude_client(client_name, Some("oauth"), Some(user));
            let (provider, _) = claude_oauth_provider_for_client(&cc, &[]);
            write_raw_token_file(
                client_name,
                r#"{"access_token":"legacy-at","refresh_token":"legacy-rt","expires_at":0}"#,
            );

            // Legacy files predate config-driven claude oauth, so they are
            // Anthropic-issued; Ok(false) proves neither the access token
            // nor the refresh token reaches the configured endpoint.
            let ready = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(prepare_oauth_access_token(
                    &ReqwestClient::new(),
                    &*provider,
                    client_name,
                ))
                .unwrap();

            assert!(!ready);
            assert!(
                get_access_token(client_name).is_err(),
                "legacy token must not enter the cache"
            );
        });
    }

    #[test]
    #[serial]
    fn prepare_accepts_legacy_tokens_for_stock_claude_provider() {
        with_temp_cache(|| {
            let client_name = "issuer-legacy-claude-stock-test";
            let cc = make_claude_client(client_name, Some("oauth"), None);
            let (provider, _) = claude_oauth_provider_for_client(&cc, &[]);
            let expires_at = Utc::now().timestamp() + 3600;
            write_raw_token_file(
                client_name,
                &format!(r#"{{"access_token":"legacy-at","expires_at":{expires_at}}}"#),
            );

            let ready = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(prepare_oauth_access_token(
                    &ReqwestClient::new(),
                    &*provider,
                    client_name,
                ))
                .unwrap();

            assert!(ready);
            assert_eq!(get_access_token(client_name).unwrap(), "legacy-at");
        });
    }

    #[test]
    fn parse_refresh_response_invalid_grant_redacts_and_prompts_reauth() {
        let response = serde_json::json!({
            "error": "invalid_grant",
            "error_description": "refresh token revoked",
            "refresh_token": "planted-secret-token",
        });

        let err = parse_refresh_response(StatusCode::BAD_REQUEST, &response, Some("old-rt"))
            .unwrap_err()
            .to_string();

        assert!(err.contains("re-authenticate"), "unexpected error: {err}");
        assert!(
            !err.contains("planted-secret-token"),
            "error leaked token material: {err}"
        );
    }

    #[test]
    fn token_response_keys_lists_keys_without_values() {
        let response = serde_json::json!({
            "access_token": "secret-at",
            "token_type": "SecretBearer",
        });

        let keys = token_response_keys(&response);

        assert!(keys.contains("access_token"), "missing key name: {keys}");
        assert!(keys.contains("token_type"), "missing key name: {keys}");
        assert!(!keys.contains("secret-at"), "leaked value: {keys}");
        assert!(!keys.contains("SecretBearer"), "leaked value: {keys}");
    }

    #[test]
    fn parse_refresh_response_rotates_refresh_token_when_present() {
        let response = serde_json::json!({
            "access_token": "new-at",
            "refresh_token": "new-rt",
            "expires_in": 3600,
        });

        let (access_token, refresh_token, expires_in) =
            parse_refresh_response(StatusCode::OK, &response, Some("old-rt")).unwrap();

        assert_eq!(access_token, "new-at");
        assert_eq!(refresh_token.as_deref(), Some("new-rt"));
        assert_eq!(expires_in, 3600);
    }

    #[test]
    fn parse_refresh_response_keeps_old_refresh_token_when_absent() {
        let response = serde_json::json!({
            "access_token": "new-at",
            "expires_in": 3600,
        });

        let (_, refresh_token, _) =
            parse_refresh_response(StatusCode::OK, &response, Some("old-rt")).unwrap();

        assert_eq!(refresh_token.as_deref(), Some("old-rt"));
    }
}
