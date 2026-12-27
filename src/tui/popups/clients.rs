//! The clients pop-up: each configured client with how it signs in and
//! its models, and the actions that sign in to, add and remove them.

use super::kit::Banner;
use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::dialog::{Dialog, DialogAnswer, DialogOption, DialogView};
use super::kit::frame::{Fold, HintLadder, HubFrame, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::run::{PopupJob, detached_blocked, result_banner, stay_blocked};
use super::{OpenOpts, PopupCx, PopupId, PopupKey, PopupOutcome, RunResult};
use crate::client::ClientConfig;
use crate::client::oauth::{client_config_info, load_oauth_tokens};
use crate::config::remove_client::{client_references, remove_client};
use crate::config::{Config, RequestContext, live_prefix, paths};
use crate::tui::keys::PopupPane;
use crate::tui::notice_center::side_by_side;
use crate::tui::theme::Theme;
use crate::utils::home_relative;
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::cell::RefCell;
use std::{env, fs};

const TITLE: &str = "Clients";
const COMMAND: &str = "/client · Alt+O c";
const LIST_COLUMNS: u16 = 60;
/// How many model names the detail shows before counting the rest.
const MODELS_SHOWN: usize = 3;
const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys
const WIDE_HINTS: HintLadder = &[
    &[MOVE, "/ filter", "c to composer", "? keys", "Esc close"],
    &[MOVE, "Esc close"],
];
const NARROW_HINTS: HintLadder = &[
    &[
        MOVE,
        "/ filter",
        "Enter open",
        "c to composer",
        "? keys",
        "Esc close",
    ],
    &[MOVE, "Enter open", "Esc close"],
];
const OPENED_HINTS: HintLadder = &[&["Esc back", "? keys"], &["Esc back"]];
const DIALOG_HINTS: HintLadder = &[
    &[CHOOSE, "Enter confirm", "Esc keep"],
    &["Enter confirm", "Esc keep"],
];

#[derive(Debug, Default)]
pub(crate) struct Data {
    clients: Vec<Client>,
    /// The client of the current model.
    current: String,
    config_path: String,
}

#[derive(Debug)]
struct Client {
    name: String,
    provider: &'static str,
    auth: Login,
    models: Vec<String>,
    /// What uses the client as the config file has it; `None` when that
    /// file does not load.
    references: Option<Vec<String>>,
}

/// How a client signs in. Only whether an API key is set is known here,
/// never the key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Login {
    OAuth {
        signed_in: bool,
    },
    ApiKey,
    /// Vertex AI and Bedrock, which sign in with their cloud's credentials.
    Cloud,
    None,
}

impl Login {
    fn label(self) -> &'static str {
        match self {
            Login::OAuth { .. } => "OAuth",
            Login::ApiKey => "API key",
            Login::Cloud => "cloud",
            Login::None => "none",
        }
    }

    fn state(self) -> &'static str {
        match self {
            Login::OAuth { signed_in: true } => "✓ signed in",
            Login::OAuth { signed_in: false } => "needs sign-in",
            Login::ApiKey => "✓ key set",
            Login::Cloud | Login::None => "-",
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

/// The clients the running config has, and what uses each as the config
/// file has it. That file is the one remove edits, and the roles and
/// agents `client_references` reads sit in the same config dir.
pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let config_path = paths::config_file();
    let on_disk = fs::read_to_string(&config_path)
        .ok()
        .and_then(|text| Config::load_from_str(&text).ok());
    let models = ctx.chat_models();
    let clients = ctx
        .app
        .config
        .clients
        .iter()
        .map(|client| {
            let (name, kind, _) = client_config_info(client);
            Client {
                name: name.to_string(),
                provider: provider_label(kind),
                auth: login(client, name),
                models: models
                    .iter()
                    .filter(|model| model.client_name() == name)
                    .map(|model| model.name().to_string())
                    .collect(),
                references: on_disk
                    .as_ref()
                    .map(|config| client_references(config, name)),
            }
        })
        .collect();
    Ok(Data {
        clients,
        current: ctx.current_model().client_name().to_string(),
        config_path: home_relative(&config_path),
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

fn provider_label(kind: &str) -> &'static str {
    match kind {
        "openai" => "OpenAI",
        "openai-compatible" => "OpenAI-compatible",
        "gemini" => "Gemini",
        "claude" => "Claude",
        "cohere" => "Cohere",
        "azure-openai" => "Azure OpenAI",
        "vertexai" => "Vertex AI",
        "bedrock" => "Bedrock",
        _ => "unknown",
    }
}

/// A key counts as set when the config has one or `<NAME>_API_KEY` is in
/// the environment, the two places the clients read it from.
fn login(client: &ClientConfig, name: &str) -> Login {
    let (_, _, auth) = client_config_info(client);
    if auth == Some("oauth") {
        return Login::OAuth {
            signed_in: load_oauth_tokens(name).is_some(),
        };
    }
    let configured = match client {
        ClientConfig::OpenAIConfig(c) => c.api_key.is_some(),
        ClientConfig::OpenAICompatibleConfig(c) => c.api_key.is_some(),
        ClientConfig::GeminiConfig(c) => c.api_key.is_some(),
        ClientConfig::ClaudeConfig(c) => c.api_key.is_some(),
        ClientConfig::CohereConfig(c) => c.api_key.is_some(),
        ClientConfig::AzureOpenAIConfig(c) => c.api_key.is_some(),
        ClientConfig::VertexAIConfig(_) | ClientConfig::BedrockConfig(_) => return Login::Cloud,
        ClientConfig::Unknown => return Login::None,
    };
    let in_env = env::var_os(format!("{name}_API_KEY").to_ascii_uppercase()).is_some();
    if configured || in_env {
        Login::ApiKey
    } else {
        Login::None
    }
}

pub(crate) struct State {
    /// Drawing records the list's page size and selection, and `render`
    /// only gets `&self`.
    list: Box<RefCell<FilterList>>,
    data: Option<Box<Data>>,
    mode: Mode,
    fold: Fold,
    /// The screen width as of the last context, which decides whether a
    /// run result needs the folded detail opened to show.
    width: u16,
    banner: Option<Banner>,
    /// Why sign-in, which runs on the context, cannot start, as of the
    /// last context the pop-up was told of.
    sign_in_blocked: Option<&'static str>,
    /// Why remove, which only writes the config file, cannot start.
    remove_blocked: Option<&'static str>,
}

enum Mode {
    List,
    Remove { name: String, dialog: Box<Dialog> },
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut list = FilterList::new(vec![
            Column::fixed("Client", 10),
            Column::fixed("Provider", 17),
            Column::fixed("Auth", 7),
            Column::flex("State"),
            Column::fixed("Models", 6).right_aligned(),
        ]);
        if let Some(filter) = opts.filter {
            list.set_query(filter);
        }
        Self {
            list: Box::new(RefCell::new(list)),
            data: None,
            mode: Mode::List,
            fold: Fold::default(),
            width: u16::MAX,
            banner: None,
            sign_in_blocked: None,
            remove_blocked: None,
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        let rows = data
            .clients
            .iter()
            .map(|client| {
                ListItem::Row(ListRow {
                    key: client.name.clone(),
                    cells: vec![
                        Span::raw(client.name.clone()),
                        Span::raw(client.provider),
                        Span::raw(client.auth.label()),
                        Span::raw(client.auth.state()),
                        Span::raw(client.models.len().to_string()),
                    ],
                    faded: false,
                })
            })
            .collect();
        let count = match data.clients.len() {
            1 => "1 client".to_string(),
            count => format!("{count} clients"),
        };
        let footer = if data
            .clients
            .iter()
            .any(|client| client.name == data.current)
        {
            format!("{count} · '{}' = current model's client", data.current)
        } else {
            count
        };
        let list = self.list.get_mut();
        list.set_items(rows);
        list.set_footer(Line::raw(footer));
        self.data = Some(Box::new(data));
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.on_context(cx);
        match self.mode {
            Mode::List => self.list_key(key, cx.width),
            Mode::Remove { .. } => self.remove_key(key),
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        self.sign_in_blocked = stay_blocked(cx);
        self.remove_blocked = detached_blocked(cx);
        self.width = cx.width;
    }

    /// The banner sits in the detail pane, so a folded screen opens it in
    /// the list's place.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        self.banner = result_banner(&result);
        if self.banner.is_some() && !side_by_side(self.width) {
            self.fold.detail_open = true;
        }
    }

    pub(crate) fn pane(&self) -> PopupPane {
        match self.mode {
            Mode::Remove { .. } => PopupPane::Dialog,
            Mode::List if self.list.borrow().filtering() => PopupPane::Filter,
            Mode::List if self.fold.detail_open => PopupPane::Detail,
            Mode::List => PopupPane::List,
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(data) = &self.data else {
            super::draw_loading(frame, area, theme);
            return;
        };
        let buf = frame.buffer_mut();
        let hints = if side_by_side(area.width) {
            WIDE_HINTS
        } else if self.fold.detail_open {
            OPENED_HINTS
        } else {
            NARROW_HINTS
        };
        let hub = HubFrame {
            title: TITLE,
            command: COMMAND,
            hints,
        };
        let body = hub_frame(area, buf, &hub, theme);
        let mut list = self.list.borrow_mut();
        match &self.mode {
            Mode::List => {
                let panes = hub_panes(
                    body,
                    area.width,
                    LIST_COLUMNS,
                    self.fold.detail_open,
                    buf,
                    theme,
                );
                if let Some(pane) = panes.list {
                    FilterListView {
                        list: &mut list,
                        theme,
                    }
                    .render(pane, buf);
                }
                if let Some(pane) = panes.detail {
                    let selected = data.client(list.selected_key());
                    DetailView {
                        pane: &mut self.detail(selected, data),
                        actions: Some(&ActionList::new(self.actions(selected))),
                        theme,
                    }
                    .render(pane, buf);
                }
            }
            Mode::Remove { dialog, .. } => {
                let whole_list = Rect {
                    width: body.width.saturating_sub(1),
                    ..body
                };
                FilterListView {
                    list: &mut list,
                    theme,
                }
                .render(whole_list, buf);
                DialogView { dialog, theme }.render(area, buf);
            }
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        match self.mode {
            Mode::Remove { .. } => "Esc keep",
            Mode::List => super::CLOSE_HINT,
        }
    }

    fn selected(&self) -> Option<String> {
        self.list.borrow().selected_key().map(str::to_string)
    }

    fn list_key(&mut self, key: PopupKey, width: u16) -> PopupOutcome {
        if self.data.is_none() {
            return match key {
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        }
        let before = self.selected();
        let list = self.list.get_mut();
        let taken = if list.filtering() {
            list.on_key(key)
        } else {
            self.fold.on_key(key, width) || list.on_key(key)
        };
        if taken {
            if self.selected() != before {
                self.banner = None;
            }
            return PopupOutcome::None;
        }
        match key {
            PopupKey::Esc => PopupOutcome::Close,
            PopupKey::Act(_) => self.act(key),
            _ => PopupOutcome::None,
        }
    }

    fn act(&mut self, key: PopupKey) -> PopupOutcome {
        let Some(data) = &self.data else {
            return PopupOutcome::None;
        };
        let selected = self.selected();
        let client = data.client(selected.as_deref());
        if key == PopupKey::Act('c') {
            return client
                .filter(|client| {
                    matches!(client.auth, Login::OAuth { .. })
                        && !client.name.contains(char::is_whitespace)
                })
                .map_or(PopupOutcome::None, |client| {
                    PopupOutcome::ToComposer(line(&format!("authenticate {}", client.name)))
                });
        }
        let actions = ActionList::new(self.actions(client));
        let Some(fired) = actions.fire(key) else {
            return PopupOutcome::None;
        };
        match (fired.key, client) {
            ("a", Some(_)) => fired.command.clone().map_or(PopupOutcome::None, |line| {
                PopupOutcome::Run(PopupJob::Line(line))
            }),
            ("m", Some(client)) => PopupOutcome::Open {
                id: PopupId::Models,
                filter: Some(format!("{}:", client.name)),
            },
            ("n", _) => PopupOutcome::Open {
                id: PopupId::ClientAdd,
                filter: None,
            },
            ("D", Some(client)) => {
                let dialog = Box::new(remove_dialog(client, &data.config_path));
                self.mode = Mode::Remove {
                    name: client.name.clone(),
                    dialog,
                };
                PopupOutcome::None
            }
            _ => PopupOutcome::None,
        }
    }

    /// Closes the dialog and runs the remove, unless another action is
    /// running, which the banner then says.
    fn remove_key(&mut self, key: PopupKey) -> PopupOutcome {
        let Mode::Remove { name, dialog } = &mut self.mode else {
            return PopupOutcome::None;
        };
        let outcome = match dialog.on_key(key) {
            None => return PopupOutcome::None,
            Some(DialogAnswer::Chose(REMOVE)) => match self.remove_blocked {
                Some(reason) => {
                    self.mode = Mode::List;
                    self.on_result(RunResult {
                        output: String::new(),
                        error: Some(reason.to_string()),
                        cancelled: false,
                    });
                    return PopupOutcome::None;
                }
                None => PopupOutcome::Run(remove_job(name.clone())),
            },
            Some(DialogAnswer::Chose(_) | DialogAnswer::Dismissed) => PopupOutcome::None,
        };
        self.mode = Mode::List;
        outcome
    }

    fn detail(&self, client: Option<&Client>, data: &Data) -> DetailPane {
        let Some(client) = client else {
            let title = if data.clients.is_empty() {
                "No clients are configured"
            } else {
                "No matches"
            };
            let mut pane = DetailPane::new(title);
            pane.set_banner(self.banner.clone());
            return pane;
        };
        let mut pane = DetailPane::new(client.name.clone())
            .status(Span::raw(client.auth.state()))
            .subtitle(format!(
                "{} · {} · {}",
                client.provider,
                client.auth.label(),
                data.config_path
            ))
            .section(
                Section::new(format!("Models ({})", client.models.len()))
                    .text(model_names(&client.models)),
            );
        pane.set_banner(self.banner.clone());
        pane
    }

    /// The actions on the highlighted client, or only adding one when
    /// none is highlighted. Only an OAuth client signs in.
    fn actions(&self, client: Option<&Client>) -> Vec<Action> {
        let mut actions = Vec::new();
        if let Some(client) = client {
            let name = &client.name;
            if matches!(client.auth, Login::OAuth { .. }) {
                // `.authenticate` splits its argument on whitespace and
                // does not unquote, so such a name cannot go on its line.
                let disabled = if name.contains(char::is_whitespace) {
                    Some(format!(
                        "the name has a space; run coyote --authenticate '{name}'"
                    ))
                } else {
                    self.sign_in_blocked.map(str::to_string)
                };
                actions.push(Action {
                    command: Some(sign_in_line(name)),
                    disabled,
                    ..Action::new("a", "sign in")
                });
            }
            actions.push(Action::new("m", "its models (opens Models, filtered)"));
        }
        actions.push(Action {
            command: Some(".client add".to_string()),
            ..Action::new("n", "add a client")
        });
        if let Some(client) = client {
            actions.push(Action {
                command: Some(format!(".client remove {}", client.name)),
                disabled: self.remove_blocked.map(str::to_string),
                danger: true,
                ..Action::new("D", "remove")
            });
        }
        actions
    }
}

impl Data {
    fn client(&self, name: Option<&str>) -> Option<&Client> {
        let name = name?;
        self.clients.iter().find(|client| client.name == name)
    }
}

fn model_names(models: &[String]) -> String {
    match models.len() {
        0 => "none".to_string(),
        count if count <= MODELS_SHOWN => models.join(", "),
        count => format!(
            "{} and {} more",
            models[..MODELS_SHOWN].join(", "),
            count - MODELS_SHOWN
        ),
    }
}

fn sign_in_line(name: &str) -> String {
    format!(".authenticate {name}")
}

/// `text` as the REPL takes it under the prefix in use.
fn line(text: &str) -> String {
    format!("{}{text}", live_prefix().display())
}

/// The remove dialog's option that removes; the one before it keeps.
const REMOVE: usize = 1;

/// The references come first, as one paragraph under a header that counts
/// them, because the dialog cuts its body from the bottom when the screen
/// is short and the count still says how many there are.
fn remove_dialog(client: &Client, config_path: &str) -> Dialog {
    let name = &client.name;
    let mut body = match &client.references {
        None => vec![format!(
            "'{config_path}' does not load, so what uses it can't be checked."
        )],
        Some(references) if references.is_empty() => {
            vec!["No default model, role or agent uses it.".to_string()]
        }
        Some(references) => {
            let things = match references.len() {
                1 => "1 thing".to_string(),
                count => format!("{count} things"),
            };
            vec![
                format!("Still used by {things} (change these after restarting):"),
                references.join(", "),
            ]
        }
    };
    body.push(match client.models.len() {
        0 => "The config file keeps a backup.".to_string(),
        1 => "Its model leaves the model list; a backup is kept.".to_string(),
        count => format!("Its {count} models leave the model list; a backup is kept."),
    });
    Dialog::new(
        format!("Remove client '{name}'?"),
        body,
        vec![
            DialogOption {
                label: "Keep it".to_string(),
                danger: false,
            },
            DialogOption {
                label: format!("Remove '{name}'"),
                danger: true,
            },
        ],
        DIALOG_HINTS,
    )
}

/// Removes the client as `.client remove` does, the dialog having asked
/// already, so no prompter is passed.
fn remove_job(name: String) -> PopupJob {
    PopupJob::Detached(Box::new(move |_, _| {
        remove_client(&paths::config_file(), &name, None)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AppConfig, AppState, CommandPrefix, LivePrefix, WorkingMode, live_prefix_override,
    };
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::sandbox::SANDBOX_ENV_FLAG;
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use crate::tui::popups::Popup;
    use crate::tui::popups::run::{ANOTHER_RUN, BannerKind, DetachedJob, WAIT_FOR_REPLY};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serde_json::json;
    use serial_test::serial;
    use std::sync::Arc;

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const CONFIG_PATH: &str = "~/.config/coyote/config.yaml";
    const CANCELLED: &str = "Sign-in cancelled. Nothing was saved.";
    const RESTART: &str = "Restart coyote for the change to take effect.";
    const SECRET: &str = "sk-very-secret-value";

    const CONFIG: &str = "\
model: groq:llama-3.3-70b
clients:
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
- type: openai-compatible
  name: groq
  api_base: https://api.groq.com/openai/v1
  api_key: '{{GROQ_API_KEY}}'
  models:
  - name: llama-3.3-70b
";

    fn client(name: &str, provider: &'static str, auth: Login, models: &[&str]) -> Client {
        Client {
            name: name.to_string(),
            provider,
            auth,
            models: models.iter().map(ToString::to_string).collect(),
            references: Some(Vec::new()),
        }
    }

    fn data() -> Data {
        let mut gemini = client(
            "gemini",
            "Gemini",
            Login::OAuth { signed_in: false },
            &[
                "gemini-2.5-pro",
                "gemini-2.5-flash",
                "gemini-2.0-flash",
                "gemini-2.0-flash-lite",
                "gemini-1.5-pro",
                "gemini-1.5-flash",
                "gemini-1.5-flash-8b",
            ],
        );
        gemini.references = Some(vec![
            "the default model 'gemini:gemini-2.5-pro'".to_string(),
            "role 'writer'".to_string(),
        ]);
        Data {
            clients: vec![
                client("openai", "OpenAI", Login::ApiKey, &["gpt-4o"; 12]),
                client(
                    "claude",
                    "Claude",
                    Login::OAuth { signed_in: true },
                    &["claude-sonnet-4"; 9],
                ),
                gemini,
                client("local", "OpenAI-compatible", Login::None, &["llama3"; 3]),
            ],
            current: "openai".to_string(),
            config_path: CONFIG_PATH.to_string(),
        }
    }

    fn state_with(data: Data) -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(data);
        state
    }

    /// The list with `gemini` highlighted.
    fn state() -> State {
        let mut state = state_with(data());
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Down);
        state
    }

    fn cx(width: u16) -> PopupCx {
        PopupCx {
            width,
            turn_running: false,
            run_in_flight: false,
        }
    }

    fn press(state: &mut State, key: PopupKey) -> PopupOutcome {
        state.on_key(key, &cx(120))
    }

    fn draw(state: &State, width: u16, height: u16) -> String {
        let theme = Theme::fallback(true);
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                let upper = Rect {
                    height: height - BELOW_UPPER,
                    ..frame.area()
                };
                state.render(frame, upper, &theme);
            })
            .unwrap();
        terminal.backend().to_string()
    }

    fn detached(outcome: PopupOutcome) -> DetachedJob {
        match outcome {
            PopupOutcome::Run(PopupJob::Detached(job)) => job,
            PopupOutcome::Run(PopupJob::Line(line)) => panic!("the action ran a line: {line}"),
            PopupOutcome::Run(PopupJob::Call(_)) => panic!("the action needs the context"),
            _ => panic!("the action ran nothing"),
        }
    }

    fn line(outcome: PopupOutcome) -> String {
        match outcome {
            PopupOutcome::Run(PopupJob::Line(line)) => line,
            _ => panic!("the action ran no line"),
        }
    }

    /// Why the highlighted client's action `key` is disabled, if it is.
    fn disabled(state: &State, key: &str) -> Option<String> {
        let data = state.data.as_ref().unwrap();
        let client = data.client(state.selected().as_deref());
        let action = state.actions(client).into_iter().find(|a| a.key == key);
        action.expect("the action is listed").disabled
    }

    fn context(clients: Vec<ClientConfig>) -> RequestContext {
        let app = AppState {
            config: Arc::new(AppConfig {
                clients,
                ..AppConfig::default()
            }),
            ..AppState::test_default()
        };
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    #[test]
    fn the_list_shows_each_clients_sign_in_and_the_highlighted_ones_models() {
        let state = state();
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("needs sign-in"), "{wide}");
        assert!(wide.contains("Models (7)"), "{wide}");
        assert!(wide.contains("sign in (.authenticate gemini)"), "{wide}");
        assert!(
            wide.contains("4 clients · 'openai' = current model's client"),
            "{wide}"
        );
        insta::assert_snapshot!("clients_120x36", wide);
        insta::assert_snapshot!("clients_80x24", draw(&state, 80, 24));
    }

    #[test]
    fn remove_asks_first_and_lists_every_reference() {
        let mut state = state();
        assert!(matches!(
            press(&mut state, PopupKey::Act('D')),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Dialog);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("Remove client 'gemini'?"), "{wide}");
        assert!(
            wide.contains("the default model 'gemini:gemini-2.5-pro'"),
            "{wide}"
        );
        assert!(wide.contains("role 'writer'"), "{wide}");
        insta::assert_snapshot!("clients_remove_120x36", wide);
        insta::assert_snapshot!("clients_remove_80x24", draw(&state, 80, 24));

        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);
        press(&mut state, PopupKey::Act('D'));
        press(&mut state, PopupKey::Down);
        drop(detached(press(&mut state, PopupKey::Enter)));
        assert_eq!(state.pane(), PopupPane::List);
    }

    #[test]
    fn a_config_that_does_not_load_is_named_in_the_remove_dialog() {
        let mut data = data();
        data.clients[2].references = None;
        let mut state = state_with(data);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('D'));
        let wide = draw(&state, 120, 36);
        assert!(
            wide.contains("'~/.config/coyote/config.yaml' does not load"),
            "{wide}"
        );
    }

    /// The dialog rows from the one starting with `header` to the next
    /// blank, cut to the dialog's text column, joined with spaces so text
    /// wrapped at a space reads as it was written.
    fn dialog_paragraph(screen: &str, header: &str) -> String {
        let rows: Vec<&str> = screen.lines().map(|row| row.trim_matches('"')).collect();
        let start = rows
            .iter()
            .position(|row| row.contains(header))
            .unwrap_or_else(|| panic!("no '{header}' row in\n{screen}"));
        let column = rows[start][..rows[start].find(header).unwrap()]
            .chars()
            .count();
        let text_width = 60;
        rows[start + 1..]
            .iter()
            .map(|row| {
                row.chars()
                    .skip(column)
                    .take(text_width)
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .take_while(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Fails unless the hub's bottom border row starts with `first_hint` and
    /// runs to the corner, so nothing was drawn over it.
    fn assert_hint_row_whole(screen: &str, first_hint: &str) {
        let start = format!(" \u{2514} {first_hint}");
        let hint_row = screen
            .lines()
            .map(|row| row.trim_matches('"'))
            .find(|row| row.starts_with(&start))
            .unwrap_or_else(|| panic!("no whole hub hint row in\n{screen}"));
        assert!(hint_row.trim_end().ends_with('\u{2518}'), "{screen}");
        assert!(!hint_row.contains("Esc keep"), "{screen}");
    }

    #[test]
    fn remove_shows_every_reference_and_leaves_the_hub_frame_whole() {
        let references: Vec<String> = [
            "the default model 'gemini:gemini-2.5-pro'",
            "role 'writer'",
            "role 'coder'",
            "role 'critic'",
            "role 'planner'",
            "role 'translator'",
            "agent 'researcher'",
        ]
        .map(String::from)
        .to_vec();
        let mut data = data();
        data.clients[2].references = Some(references.clone());
        let mut state = state_with(data);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('D'));

        for (width, height) in [(80, 24), (120, 36)] {
            let screen = draw(&state, width, height);
            let header = "Still used by 7 things (change these after restarting):";
            let shown = dialog_paragraph(&screen, header);
            assert!(shown.starts_with(&references.join(", ")), "{screen}");
            assert!(screen.contains("Remove 'gemini'"), "{screen}");
            assert_hint_row_whole(&screen, MOVE);
        }
    }

    #[test]
    #[serial]
    fn no_clients_says_none_are_configured() {
        let state = state_with(Data {
            clients: vec![],
            ..data()
        });
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("No clients are configured"), "{wide}");
        assert_hint_row_whole(&wide, MOVE);
        let narrow = draw(&state, 80, 24);
        assert_hint_row_whole(&narrow, MOVE);
        insta::assert_snapshot!("clients_empty_120x36", wide);
        insta::assert_snapshot!("clients_empty_80x24", narrow);
    }

    #[test]
    fn a_filter_that_matches_nothing_says_no_matches() {
        let mut state = State::new(OpenOpts {
            filter: Some("zzz".to_string()),
        });
        state.set_data(data());
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("No matches"), "{wide}");
        assert_hint_row_whole(&wide, MOVE);
        let narrow = draw(&state, 80, 24);
        assert_hint_row_whole(&narrow, MOVE);
        insta::assert_snapshot!("clients_no_matches_120x36", wide);
        insta::assert_snapshot!("clients_no_matches_80x24", narrow);
    }

    #[test]
    fn a_single_reference_is_counted_as_one_thing() {
        let mut data = data();
        data.clients[2].references = Some(vec!["role 'writer'".to_string()]);
        let mut state = state_with(data);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('D'));
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("Still used by 1 thing (change"), "{wide}");
    }

    #[test]
    fn a_cancelled_sign_in_shows_in_the_detail() {
        let mut state = state();
        state.on_result(RunResult {
            output: String::new(),
            error: Some(CANCELLED.to_string()),
            cancelled: false,
        });
        assert_eq!(state.banner.as_ref().unwrap().kind, BannerKind::Error);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains(CANCELLED), "{wide}");
        insta::assert_snapshot!("clients_sign_in_cancelled_120x36", wide);

        let mut narrow = self::state();
        narrow.on_context(&cx(80));
        narrow.on_result(RunResult {
            output: String::new(),
            error: Some(CANCELLED.to_string()),
            cancelled: false,
        });
        assert_eq!(narrow.pane(), PopupPane::Detail);
        let folded = draw(&narrow, 80, 24);
        assert!(folded.contains(CANCELLED), "{folded}");
        insta::assert_snapshot!("clients_sign_in_cancelled_80x24", folded);
    }

    /// `.authenticate` takes the name verbatim, so a quote passes through
    /// as typed.
    #[test]
    fn sign_in_runs_the_authenticate_line_with_the_name_as_typed() {
        let mut data = data();
        data.clients[2].name = "it's".to_string();
        let mut state = state_with(data);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Down);
        assert_eq!(
            line(press(&mut state, PopupKey::Act('a'))),
            ".authenticate it's"
        );
    }

    #[test]
    fn a_name_with_a_space_cannot_sign_in_and_says_how_to() {
        let mut data = data();
        data.clients[2].name = "my gemini".to_string();
        let mut state = state_with(data);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Down);
        assert!(matches!(
            press(&mut state, PopupKey::Act('a')),
            PopupOutcome::None
        ));
        assert_eq!(
            disabled(&state, "a").as_deref(),
            Some("the name has a space; run coyote --authenticate 'my gemini'")
        );
    }

    #[test]
    fn only_an_oauth_client_offers_sign_in() {
        let mut state = state_with(data());
        assert!(matches!(
            press(&mut state, PopupKey::Act('a')),
            PopupOutcome::None
        ));
        assert!(!draw(&state, 120, 36).contains("sign in"));
    }

    /// `c` puts the sign-in line in the composer, for a client that has one.
    #[test]
    #[serial]
    fn c_puts_the_sign_in_line_in_the_composer() {
        let mut data = data();
        data.clients[1].name = "my gemini".to_string();
        let mut state = state_with(data);
        assert!(matches!(
            press(&mut state, PopupKey::Act('c')),
            PopupOutcome::None
        ));
        press(&mut state, PopupKey::Down);
        assert!(matches!(
            press(&mut state, PopupKey::Act('c')),
            PopupOutcome::None
        ));
        press(&mut state, PopupKey::Down);
        assert!(matches!(
            press(&mut state, PopupKey::Act('c')),
            PopupOutcome::ToComposer(line) if line == ".authenticate gemini"
        ));

        let live = LivePrefix::default();
        live.store(CommandPrefix::Slash);
        let _prefix = live_prefix_override::install(live);
        assert!(matches!(
            press(&mut state, PopupKey::Act('c')),
            PopupOutcome::ToComposer(line) if line == "/authenticate gemini"
        ));
    }

    #[test]
    fn models_and_add_open_their_pop_ups() {
        let mut state = state();
        assert!(matches!(
            press(&mut state, PopupKey::Act('m')),
            PopupOutcome::Open { id: PopupId::Models, filter: Some(filter) } if filter == "gemini:"
        ));
        assert!(matches!(
            press(&mut state, PopupKey::Act('n')),
            PopupOutcome::Open {
                id: PopupId::ClientAdd,
                filter: None
            }
        ));
    }

    /// Remove only writes the config file, so a running turn leaves it
    /// enabled; sign-in needs the context and waits for the reply.
    #[test]
    fn a_running_turn_blocks_sign_in_but_not_remove() {
        let mut state = state();
        let turn = PopupCx {
            turn_running: true,
            ..cx(120)
        };
        state.on_context(&turn);
        assert_eq!(disabled(&state, "a").as_deref(), Some(WAIT_FOR_REPLY));
        assert_eq!(disabled(&state, "D"), None);
        assert!(matches!(
            state.on_key(PopupKey::Act('a'), &turn),
            PopupOutcome::None
        ));
        state.on_key(PopupKey::Act('D'), &turn);
        state.on_key(PopupKey::Down, &turn);
        drop(detached(state.on_key(PopupKey::Enter, &turn)));

        state.on_context(&cx(120));
        assert_eq!(disabled(&state, "a"), None);
    }

    /// The App tells an open pop-up of a turn through `Popup::on_context`.
    #[test]
    fn the_turn_state_hook_recomputes_sign_in_and_remove() {
        let mut popup = Popup::Clients(state());
        let reasons = |popup: &Popup| {
            let Popup::Clients(state) = popup else {
                panic!("the pop-up is not Clients");
            };
            (disabled(state, "a"), disabled(state, "D"))
        };
        popup.on_context(&PopupCx {
            turn_running: true,
            ..cx(120)
        });
        assert_eq!(reasons(&popup), (Some(WAIT_FOR_REPLY.to_string()), None));
        popup.on_context(&cx(120));
        assert_eq!(reasons(&popup), (None, None));
    }

    #[test]
    fn remove_confirmed_while_another_action_runs_runs_nothing_and_says_why() {
        let mut state = state();
        press(&mut state, PopupKey::Act('D'));
        press(&mut state, PopupKey::Down);
        let busy = PopupCx {
            run_in_flight: true,
            ..cx(120)
        };
        state.on_context(&busy);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &busy),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);
        assert_eq!(
            state.banner,
            Some(Banner {
                kind: BannerKind::Error,
                paragraphs: vec![ANOTHER_RUN.to_string()],
            })
        );
        assert_eq!(disabled(&state, "D").as_deref(), Some(ANOTHER_RUN));
        assert_eq!(disabled(&state, "a").as_deref(), Some(ANOTHER_RUN));
    }

    /// Removes `groq` through the pop-up's dialog and job, returning the
    /// pop-up and the job's output.
    fn remove_groq_through_the_popup() -> (State, String) {
        let mut data = data();
        data.clients[3].name = "groq".to_string();
        let mut state = state_with(data);
        for _ in 0..3 {
            press(&mut state, PopupKey::Down);
        }
        press(&mut state, PopupKey::Act('D'));
        press(&mut state, PopupKey::Down);
        let job = detached(press(&mut state, PopupKey::Enter));
        let refusing = ScriptedPrompter::refusing();
        let output = job(&AppState::test_default(), &refusing).unwrap();
        assert!(refusing.requests().is_empty());
        (state, output)
    }

    /// The pop-up's remove leaves the same file and backup as `.client
    /// remove` answered yes.
    #[test]
    #[serial]
    fn remove_writes_what_client_remove_writes() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let removed_by = |label: &str, popup: bool| {
            let guard = TestConfigDirGuard::new(label);
            let path = guard.path.join("config.yaml");
            assert_eq!(paths::config_file(), path);
            fs::write(&path, CONFIG).unwrap();
            if popup {
                remove_groq_through_the_popup();
            } else {
                let yes = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);
                remove_client(&path, "groq", Some(&yes)).unwrap();
            }
            (
                fs::read(&path).unwrap(),
                fs::read(guard.path.join("config.yaml.bak")).unwrap(),
            )
        };
        let from_popup = removed_by("clients-popup-remove", true);
        let from_repl = removed_by("clients-repl-remove", false);
        assert_eq!(from_popup, from_repl);
        assert!(!String::from_utf8_lossy(&from_popup.0).contains("name: groq"));
    }

    #[test]
    #[serial]
    fn a_remove_shows_the_restart_it_needs() {
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("clients-popup-restart");
        fs::write(guard.path.join("config.yaml"), CONFIG).unwrap();
        let (mut state, output) = remove_groq_through_the_popup();
        assert!(output.contains(RESTART), "{output}");
        let written = guard.path.join("config.yaml").display().to_string();
        let output = output.replace(&written, CONFIG_PATH);

        state.on_result(RunResult {
            output: output.clone(),
            error: None,
            cancelled: false,
        });
        let banner = state.banner.as_ref().unwrap();
        assert_eq!(banner.kind, BannerKind::Ok);
        assert!(banner.paragraphs.iter().any(|p| p == RESTART), "{banner:?}");
        let wide = draw(&state, 120, 36);
        assert!(wide.contains(RESTART), "{wide}");
        assert_hint_row_whole(&wide, MOVE);
        insta::assert_snapshot!("clients_removed_120x36", wide);

        fs::write(guard.path.join("config.yaml"), CONFIG).unwrap();
        let (mut narrow, _) = remove_groq_through_the_popup();
        narrow.on_context(&cx(80));
        narrow.on_result(RunResult {
            output,
            error: None,
            cancelled: false,
        });
        assert_eq!(narrow.pane(), PopupPane::Detail);
        let folded = draw(&narrow, 80, 24);
        assert!(folded.contains(RESTART), "{folded}");
        assert_hint_row_whole(&folded, "Esc back");
        insta::assert_snapshot!("clients_removed_80x24", folded);
    }

    /// Sign-in state comes from the token file of each OAuth client; the
    /// seeded model registry gives `claude` embedding models only, so it
    /// counts no chat models.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn load_reads_each_oauth_clients_sign_in_from_its_token_file() {
        let _guard = TestConfigDirGuard::new("clients-popup-oauth");
        let clients = json!([
            { "type": "claude", "auth": "oauth" },
            { "type": "claude", "name": "home", "auth": "oauth" },
        ]);
        let ctx = context(serde_json::from_value(clients).unwrap());
        let signed_in = |data: &Data, name: &str| data.client(Some(name)).unwrap().auth;

        let before = load(&ctx).await.unwrap();
        assert_eq!(
            signed_in(&before, "claude"),
            Login::OAuth { signed_in: false }
        );

        let token = paths::token_file("claude");
        fs::create_dir_all(token.parent().unwrap()).unwrap();
        fs::write(
            &token,
            json!({ "access_token": "token", "expires_at": 0 }).to_string(),
        )
        .unwrap();
        let after = load(&ctx).await.unwrap();
        assert_eq!(
            signed_in(&after, "claude"),
            Login::OAuth { signed_in: true }
        );
        assert_eq!(signed_in(&after, "home"), Login::OAuth { signed_in: false });
        assert!(after.client(Some("claude")).unwrap().models.is_empty());
    }

    /// `load` reads the references from the config file remove edits and
    /// from the roles and agents in that same config dir, and keeps no key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn load_reads_the_config_file_remove_edits_and_keeps_no_secret() {
        let guard = TestConfigDirGuard::new("clients-popup-load");
        fs::write(guard.path.join("config.yaml"), CONFIG).unwrap();
        let role = paths::role_file("fast");
        assert!(role.starts_with(&guard.path));
        fs::create_dir_all(role.parent().unwrap()).unwrap();
        fs::write(
            &role,
            "---\nmodel: groq:llama-3.3-70b\n---\nAnswer quickly.\n",
        )
        .unwrap();
        let agent = paths::agent_config_file("sql");
        assert!(agent.starts_with(&guard.path));
        fs::create_dir_all(agent.parent().unwrap()).unwrap();
        fs::write(&agent, "name: sql\nmodel: groq:llama-3.3-70b\n").unwrap();
        let clients = json!([
            { "type": "openai", "api_key": SECRET },
            { "type": "openai-compatible", "name": "groq" },
        ]);
        let ctx = context(serde_json::from_value(clients).unwrap());

        let data = load(&ctx).await.unwrap();

        let groq = data.client(Some("groq")).unwrap();
        assert_eq!(
            groq.references.as_deref(),
            Some(
                &[
                    "the default model 'groq:llama-3.3-70b'".to_string(),
                    "role 'fast'".to_string(),
                    "agent 'sql'".to_string(),
                ][..]
            )
        );
        assert_eq!(data.client(Some("openai")).unwrap().auth, Login::ApiKey);
        let debug = format!("{data:?}");
        assert!(!debug.contains(SECRET), "{debug}");
        let state = state_with(data);
        let shown = draw(&state, 120, 36);
        assert!(!shown.contains(SECRET), "{shown}");
    }
}
