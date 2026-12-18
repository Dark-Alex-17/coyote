//! The form that adds an MCP server, opened over the MCP servers pop-up.

use super::kit::dialog::{Dialog, DialogView};
use super::kit::form::{Field, FormState, FormView, Secret, Tag, Value};
use super::kit::frame::{HintLadder, hint_line};
use super::mcp::add_server_job;
use super::run::{detached_blocked, result_banner};
use super::{OpenOpts, PopupCx, PopupId, PopupKey, PopupOutcome, RunResult};
use crate::cli::McpScopeArg;
use crate::config::{RequestContext, live_prefix, paths};
use crate::mcp::McpTransportType;
use crate::mcp::manage::{McpAddSource, McpAddSpec, parse_env_pair, parse_header, validate_name};
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::theme::Theme;
use crate::utils::home_relative;
use crate::vault::SECRET_RE;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::env;
use std::path::Path;

const TITLE: &str = "Add an MCP server";
const COMMAND: &str = ".mcp add";
const FORM_WIDTH: u16 = 76;
/// The borders and a blank inside each of them.
const FORM_CHROME: u16 = 4;
const TRANSPORTS: [&str; 3] = ["stdio", "http", "sse"];
const STDIO: usize = 0;
const WORKSPACE: usize = 1;
const NAME: &str = "Name";
const TRANSPORT: &str = "Transport";
const SAVE_TO: &str = "Save to";
const PROGRAM: &str = "Command";
const ARGUMENTS: &str = "Arguments";
const WORKING_DIR: &str = "Working dir";
const ENVIRONMENT: &str = "Environment";
const URL: &str = "URL";
const HEADERS: &str = "Headers";
const CLIENT_ID: &str = "Client ID";
const CLIENT_SECRET: &str = "Client secret";
const CALLBACK_PORT: &str = "Callback port";
const REDIRECT_HOST: &str = "Redirect host";
const TRANSPORT_HELP: &str = "Left/Right to change. Sets which fields follow.";
const IN_VAULT: &str = "in vault";
const NOT_IN_VAULT: &str = "not in vault";
const RESTART: &str = "Restart coyote to load the server.";
const FORM_HINTS: HintLadder = &[
    &[
        "Tab next",
        "Shift+Tab back",
        "Del remove item",
        "Ctrl+S save",
        "Esc cancel",
    ],
    &["Tab next", "Ctrl+S save", "Esc cancel"],
    &["Ctrl+S save", "Esc cancel"],
];
const RESULT_HINTS: HintLadder = &[&["Enter ok"]];

#[derive(Debug, Default)]
pub(crate) struct Data {
    secrets: Vec<String>,
    user_path: String,
    workspace_path: String,
}

impl Data {
    fn scopes(&self) -> [String; 2] {
        [
            format!("user · {}", self.user_path),
            format!("workspace · {}", self.workspace_path),
        ]
    }
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

/// The vault's secret names, which mark the `{{NAME}}` references, and
/// the mcp.json each scope writes to.
pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let workspace = paths::workspace_mcp_config_file()
        .unwrap_or_else(|| paths::workspace_config_dir().join("mcp.json"));
    Ok(Data {
        secrets: ctx.app.vault.list_secrets(false)?,
        user_path: home_relative(&paths::mcp_config_file()),
        workspace_path: workspace_label(&workspace),
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// `path` from the current directory when it is under it.
fn workspace_label(path: &Path) -> String {
    env::current_dir()
        .ok()
        .and_then(|cwd| path.strip_prefix(cwd).ok().map(Path::to_path_buf))
        .map_or_else(|| home_relative(path), |path| path.display().to_string())
}

pub(crate) struct State {
    data: Option<Data>,
    draft: Box<Draft>,
    mode: Mode,
    /// The form's banner, kept so a rebuilt form shows it again.
    banner: Option<String>,
    /// The missing secrets the last save asks for, which the result
    /// reports as added.
    asked: Vec<String>,
    blocked: Option<&'static str>,
}

enum Mode {
    Loading,
    Form(Box<FormState>),
    Result(Box<Dialog>),
}

/// What the form holds, kept across the rebuilds a transport switch
/// needs, so the other transport's fields come back as they were left.
#[derive(Default)]
struct Draft {
    name: String,
    transport: usize,
    scope: usize,
    command: String,
    args: Vec<String>,
    cwd: String,
    env: Vec<String>,
    url: String,
    headers: Vec<String>,
    client_id: String,
    client_secret: Option<Secret>,
    callback_port: String,
    redirect_host: String,
}

impl Draft {
    fn is_stdio(&self) -> bool {
        self.transport == STDIO
    }

    /// Takes the values of the fields `form` has, leaving the rest.
    fn read(&mut self, form: &FormState, data: &Data) {
        if let Some(Value::Text(chosen)) = form.value(TRANSPORT) {
            self.transport = TRANSPORTS
                .iter()
                .position(|t| *t == chosen)
                .unwrap_or(STDIO);
        }
        if let Some(Value::Text(chosen)) = form.value(SAVE_TO) {
            self.scope = data.scopes().iter().position(|s| *s == chosen).unwrap_or(0);
        }
        if let Some(Value::Secret(secret)) = form.value(CLIENT_SECRET) {
            self.client_secret = Some(secret);
        }
        let texts = [
            (NAME, &mut self.name),
            (PROGRAM, &mut self.command),
            (WORKING_DIR, &mut self.cwd),
            (URL, &mut self.url),
            (CLIENT_ID, &mut self.client_id),
            (CALLBACK_PORT, &mut self.callback_port),
            (REDIRECT_HOST, &mut self.redirect_host),
        ];
        for (label, slot) in texts {
            if let Some(Value::Text(text)) = form.value(label) {
                *slot = text;
            }
        }
        let lists = [
            (ARGUMENTS, &mut self.args),
            (ENVIRONMENT, &mut self.env),
            (HEADERS, &mut self.headers),
        ];
        for (label, slot) in lists {
            if let Some(Value::Items(items)) = form.value(label) {
                *slot = items;
            }
        }
    }

    fn callback_port(&self) -> Result<Option<u16>, String> {
        let text = self.callback_port.trim();
        if text.is_empty() {
            return Ok(None);
        }
        text.parse()
            .map(Some)
            .map_err(|_| format!("'{text}' is not a port number."))
    }

    /// Each field's first problem, by the field's label.
    fn errors(&self) -> Vec<(&'static str, String)> {
        let mut errors = Vec::new();
        if let Err(error) = validate_name(self.name.trim()) {
            errors.push((NAME, error.to_string()));
        }
        if self.is_stdio() {
            let env = self.env.iter().find_map(|item| {
                parse_env_pair(item)
                    .err()
                    .map(|error| format!("'{item}': {error}"))
            });
            errors.extend(env.map(|error| (ENVIRONMENT, error)));
        } else {
            let header = self.headers.iter().find_map(|item| {
                parse_header(item)
                    .err()
                    .map(|error| format!("'{item}': {error}"))
            });
            errors.extend(header.map(|error| (HEADERS, error)));
            if let Err(error) = self.callback_port() {
                errors.push((CALLBACK_PORT, error));
            }
        }
        errors
    }

    fn spec(&self) -> McpAddSpec {
        let stdio = self.is_stdio();
        let remote = |text: &str| non_empty(text).filter(|_| !stdio);
        let transport = match self.transport {
            STDIO => McpTransportType::Stdio,
            1 => McpTransportType::Http,
            _ => McpTransportType::Sse,
        };
        let command = if stdio {
            std::iter::once(self.command.trim().to_string())
                .chain(self.args.iter().cloned())
                .collect()
        } else {
            Vec::new()
        };
        McpAddSpec {
            name: self.name.trim().to_string(),
            transport: Some(transport),
            command,
            url: remote(&self.url),
            scope: if self.scope == WORKSPACE {
                McpScopeArg::Workspace
            } else {
                McpScopeArg::User
            },
            env: if stdio { self.env.clone() } else { Vec::new() },
            header: if stdio {
                Vec::new()
            } else {
                self.headers.clone()
            },
            cwd: non_empty(&self.cwd).filter(|_| stdio),
            client_id: remote(&self.client_id),
            client_secret: self
                .client_secret
                .as_ref()
                .and_then(|secret| remote(secret.expose())),
            callback_port: self.callback_port().ok().flatten().filter(|_| !stdio),
            redirect_host: remote(&self.redirect_host),
            force: false,
            source: McpAddSource::Popup,
        }
    }
}

fn non_empty(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// The vault secrets `values` refer to as `{{NAME}}`, each once.
fn references<'a>(values: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for value in values {
        for caps in SECRET_RE.captures_iter(value).filter_map(Result::ok) {
            if let Some(name) = caps.get(1).map(|m| m.as_str().trim().to_string())
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
    }
    names
}

fn missing<'a>(values: impl IntoIterator<Item = &'a str>, secrets: &[String]) -> Vec<String> {
    references(values)
        .into_iter()
        .filter(|name| !secrets.contains(name))
        .collect()
}

/// The missing secrets a save asks for: those in the values the add
/// provisions, which leave out the command and its arguments.
fn asked(spec: &McpAddSpec, secrets: &[String]) -> Vec<String> {
    let single = [
        &spec.url,
        &spec.client_secret,
        &spec.client_id,
        &spec.redirect_host,
        &spec.cwd,
    ];
    let values = single
        .into_iter()
        .flatten()
        .chain(&spec.env)
        .chain(&spec.header)
        .map(String::as_str);
    missing(values, secrets)
}

/// `'A'`, `'A' and 'B'`, `'A', 'B' and 'C'`.
fn quoted_list(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("'{name}'")).collect();
    match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => quoted.concat(),
    }
}

fn notes(spec: &McpAddSpec, secrets: &[String]) -> Vec<String> {
    let asked = asked(spec, secrets);
    let unasked: Vec<String> = missing(spec.command.iter().map(String::as_str), secrets)
        .into_iter()
        .filter(|name| !asked.contains(name))
        .collect();
    let mut notes = Vec::new();
    if !asked.is_empty() {
        let them = if asked.len() == 1 { "it" } else { "them" };
        notes.push(format!(
            "On save, coyote asks for {} and adds {them} to the vault.",
            quoted_list(&asked)
        ));
    }
    if !unasked.is_empty() {
        notes.push(format!(
            "Add {} to the vault before restarting coyote.",
            quoted_list(&unasked)
        ));
    }
    notes.push(RESTART.to_string());
    notes
}

/// Whether the vault has every secret `item` refers to; `None` when it
/// refers to none.
fn secret_tag(item: &str, secrets: &[String]) -> Option<Tag> {
    let names = references([item]);
    if names.is_empty() {
        None
    } else if names.iter().all(|name| secrets.contains(name)) {
        Some(Tag::Ok(IN_VAULT.to_string()))
    } else {
        Some(Tag::Warn(NOT_IN_VAULT.to_string()))
    }
}

fn list(label: &str, items: &[String], secrets: &[String]) -> Field {
    let texts: Vec<&str> = items.iter().map(String::as_str).collect();
    let mut field = Field::list(label, &texts);
    for (at, item) in items.iter().enumerate() {
        if let Some(tag) = secret_tag(item, secrets) {
            field = field.tag(at, tag);
        }
    }
    field
}

/// The fields for the draft's transport, its secret references marked
/// against the vault as it is now.
fn build(draft: &Draft, data: &Data) -> FormState {
    let secrets = &data.secrets;
    let scopes = data.scopes();
    let scopes: Vec<&str> = scopes.iter().map(String::as_str).collect();
    let mut fields = vec![
        Field::section("Server"),
        Field::text(NAME, &draft.name).required(),
        Field::select(TRANSPORT, &TRANSPORTS, draft.transport).help(TRANSPORT_HELP),
        Field::select(SAVE_TO, &scopes, draft.scope),
    ];
    if draft.is_stdio() {
        fields.extend([
            Field::section("Command"),
            Field::text(PROGRAM, &draft.command).required(),
            list(ARGUMENTS, &draft.args, secrets),
            Field::text(WORKING_DIR, &draft.cwd).placeholder("(current directory)"),
            list(ENVIRONMENT, &draft.env, secrets),
        ]);
    } else {
        let client_secret = draft.client_secret.as_ref().map_or("", Secret::expose);
        fields.extend([
            Field::section("Connection"),
            Field::text(URL, &draft.url).required(),
            list(HEADERS, &draft.headers, secrets),
            Field::section("OAuth (optional)"),
            Field::text(CLIENT_ID, &draft.client_id).placeholder("(dynamic registration)"),
            Field::secret(CLIENT_SECRET, client_secret).placeholder("{{NAME}} or blank"),
            Field::text(CALLBACK_PORT, &draft.callback_port).placeholder("(any free port)"),
            Field::text(REDIRECT_HOST, &draft.redirect_host).placeholder("127.0.0.1"),
        ]);
    }
    fields.extend(
        notes(&draft.spec(), secrets)
            .iter()
            .map(|note| Field::note(note)),
    );
    FormState::new(fields)
}

impl State {
    pub(crate) fn new(_opts: OpenOpts) -> Self {
        Self {
            data: None,
            draft: Box::default(),
            mode: Mode::Loading,
            banner: None,
            asked: Vec::new(),
            blocked: None,
        }
    }

    /// The first load builds the form. A load after a run, which the App
    /// asks for, rebuilds it to mark the references against the vault as
    /// the run left it, keeping what was typed and the result shown.
    pub(crate) fn set_data(&mut self, data: Data) {
        self.data = Some(data);
        match self.mode {
            Mode::Loading => self.build_form(),
            Mode::Form(_) => self.rebuild(),
            Mode::Result(_) => {}
        }
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.blocked = detached_blocked(cx);
        match self.mode {
            Mode::Loading | Mode::Form(_) if key == PopupKey::Esc => PopupOutcome::Close,
            Mode::Loading => PopupOutcome::None,
            Mode::Form(_) => self.form_key(key),
            // The App does not reload the MCP pop-up when a pop-up over it
            // closes, so opening it again is what lists the new server.
            Mode::Result(_) if matches!(key, PopupKey::Enter | PopupKey::Esc) => {
                PopupOutcome::Open {
                    id: PopupId::Mcp,
                    filter: None,
                }
            }
            Mode::Result(_) => PopupOutcome::None,
        }
    }

    /// A failure stays in the form under its banner; a success shows what
    /// was written.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        let Mode::Form(form) = &mut self.mode else {
            return;
        };
        if result.error.is_some() || result.cancelled {
            self.banner = result_banner(&result).map(|banner| banner.paragraphs.join(" "));
            form.set_banner(self.banner.clone());
            return;
        }
        let name = self.draft.name.trim();
        let dialog = if result.output == format!("Kept the existing MCP server '{name}'.") {
            Dialog::new("Server kept", vec![result.output], Vec::new(), RESULT_HINTS)
        } else {
            let mut lines = result.output.lines().map(str::to_string);
            let mut body: Vec<String> = lines.next().into_iter().collect();
            body.extend(
                self.asked
                    .iter()
                    .map(|secret| format!("Secret '{secret}' added to the vault.")),
            );
            let rest: Vec<String> = lines.collect();
            if !rest.is_empty() {
                body.push(String::new());
                body.extend(rest);
            }
            body.push("Until then it is listed as 'restart needed'.".to_string());
            Dialog::new("Server added", body, Vec::new(), RESULT_HINTS)
        };
        self.mode = Mode::Result(Box::new(dialog));
    }

    pub(crate) fn pane(&self) -> PopupPane {
        match self.mode {
            Mode::Loading => PopupPane::List,
            Mode::Form(_) => PopupPane::Form,
            Mode::Result(_) => PopupPane::Dialog,
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        if !matches!(self.mode, Mode::Loading) {
            Clear.render(area, frame.buffer_mut());
        }
        match &self.mode {
            Mode::Loading => super::draw_loading(frame, area, theme),
            Mode::Form(form) => draw_form(form, area, frame.buffer_mut(), theme),
            Mode::Result(dialog) => DialogView { dialog, theme }.render(area, frame.buffer_mut()),
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        match self.mode {
            Mode::Loading => super::CLOSE_HINT,
            Mode::Form(_) => "Ctrl+S save  Esc cancel",
            Mode::Result(_) => "Enter ok",
        }
    }

    fn build_form(&mut self) {
        let Some(data) = &self.data else {
            return;
        };
        let mut form = build(&self.draft, data);
        form.set_banner(self.banner.clone());
        self.mode = Mode::Form(Box::new(form));
    }

    /// Builds the form again from what it holds, which puts the focus
    /// back on the first field.
    fn rebuild(&mut self) {
        if let (Mode::Form(form), Some(data)) = (&self.mode, &self.data) {
            self.draft.read(form, data);
        }
        self.build_form();
    }

    fn form_key(&mut self, key: PopupKey) -> PopupOutcome {
        let Mode::Form(form) = &mut self.mode else {
            return PopupOutcome::None;
        };
        match key {
            PopupKey::Text(event)
                if event.code == KeyCode::Char('s')
                    && event.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.save()
            }
            _ => {
                if !form.handle(key) {
                    return PopupOutcome::None;
                }
                if let Some(Value::Text(chosen)) = form.value(TRANSPORT)
                    && TRANSPORTS.get(self.draft.transport) != Some(&chosen.as_str())
                {
                    self.rebuild();
                    if let Mode::Form(form) = &mut self.mode {
                        form.handle(PopupKey::Tab);
                    }
                } else {
                    self.remark();
                }
                PopupOutcome::None
            }
        }
    }

    /// Marks the references and writes the notes again from what the form
    /// holds now, so a `{{NAME}}` is marked as it is typed.
    fn remark(&mut self) {
        let (Mode::Form(form), Some(data)) = (&mut self.mode, &self.data) else {
            return;
        };
        self.draft.read(form, data);
        for label in [ARGUMENTS, ENVIRONMENT, HEADERS] {
            form.set_tags(label, |item| secret_tag(item, &data.secrets));
        }
        form.set_notes(&notes(&self.draft.spec(), &data.secrets));
    }

    /// Runs the add once the form is filled and every field reads, else
    /// shows each problem under its field.
    fn save(&mut self) -> PopupOutcome {
        let (Mode::Form(form), Some(data)) = (&mut self.mode, &self.data) else {
            return PopupOutcome::None;
        };
        if let Some(reason) = self.blocked {
            self.banner = Some(reason.to_string());
            form.set_banner(self.banner.clone());
            return PopupOutcome::None;
        }
        if !form.submit() {
            return PopupOutcome::None;
        }
        self.draft.read(form, data);
        self.banner = None;
        let errors = self.draft.errors();
        if !errors.is_empty() {
            self.build_form();
            if let Mode::Form(form) = &mut self.mode {
                for (label, error) in errors {
                    form.set_error(label, Some(error));
                }
            }
            return PopupOutcome::None;
        }
        form.set_banner(None);
        let spec = self.draft.spec();
        self.asked = asked(&spec, &data.secrets);
        PopupOutcome::Run(add_server_job(spec))
    }
}

/// The form boxed in the middle of `upper`, as tall as its rows need, on
/// a band of the chrome surface a column wider on each side.
fn draw_form(form: &FormState, upper: Rect, buf: &mut Buffer, theme: &Theme) {
    let room = upper.inner(MARGIN).intersection(*buf.area());
    let width = FORM_WIDTH.min(room.width.saturating_sub(2));
    if width <= FORM_CHROME || room.height <= FORM_CHROME {
        return;
    }
    let fits = |height| {
        let inner = Block::bordered().inner(Rect::new(0, 0, width, height));
        form.scroll_range(inner).is_none()
    };
    let height = (FORM_CHROME + 1..room.height)
        .find(|&height| fits(height))
        .unwrap_or(room.height);
    let area = Rect {
        x: upper.x + (upper.width - width) / 2,
        y: room.y
            + ((room.height - height) / 2)
                .max(1)
                .min(room.height - height),
        width,
        height,
    };
    let inner = Block::bordered().inner(area);
    let right: Vec<String> = [Some(live_prefix().spell(COMMAND)), form.scroll_range(inner)]
        .into_iter()
        .flatten()
        .map(|text| format!(" {text} "))
        .collect();
    let block = Block::bordered()
        .title(Span::styled(format!(" {TITLE} "), theme.heading))
        .title(Line::styled(right.join("─"), theme.faded).right_aligned())
        .title_bottom(hint_line(FORM_HINTS, width, theme));
    let band = Rect {
        x: area.x - 1,
        width: area.width + 2,
        ..area
    }
    .intersection(room);
    Clear.render(band, buf);
    buf.set_style(band, theme.surface_chrome);
    buf.set_style(area, theme.surface_raised);
    block.render(area, buf);
    FormView { state: form, theme }.render(inner, buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WorkingMode};
    use crate::mcp::load_mcp_servers;
    use crate::prompt::ScriptedPrompter;
    use crate::testing::{TempLocalVault, TestConfigDirGuard};
    use crate::tui::popups::mcp;
    use crate::tui::popups::run::{DetachedJob, PopupJob};
    use crate::vault::Vault;
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::sync::Arc;

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const SECRETS: [&str; 2] = ["DOCS_TOKEN", "GITHUB_TOKEN"];
    const ADDED: &str = "MCP server 'sqlite' added to ~/.config/coyote/mcp.json.\n\
                         Restart coyote to load it.";

    fn data() -> Data {
        Data {
            secrets: SECRETS.iter().map(ToString::to_string).collect(),
            user_path: "~/.config/coyote/mcp.json".to_string(),
            workspace_path: ".coyote/mcp.json".to_string(),
        }
    }

    fn state() -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(data());
        state
    }

    /// The form built from `draft`, as a transport switch or a reload
    /// builds it, with the focus on the first field.
    fn with_draft(draft: Draft) -> State {
        let mut state = state();
        state.draft = Box::new(draft);
        state.build_form();
        state
    }

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(ToString::to_string).collect()
    }

    fn sqlite() -> Draft {
        Draft {
            name: "sqlite".to_string(),
            command: "mcp-sqlite".to_string(),
            args: strings(&["--db", "{{SQLITE_DB_PATH}}"]),
            env: strings(&["LOG_LEVEL=info"]),
            ..Draft::default()
        }
    }

    fn docs_search() -> Draft {
        Draft {
            name: "docs search".to_string(),
            transport: 1,
            scope: WORKSPACE,
            url: "https://mcp.example.com/docs".to_string(),
            headers: strings(&["Authorization: Bearer {{DOCS_TOKEN}}"]),
            ..Draft::default()
        }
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

    fn type_text(state: &mut State, text: &str) {
        for c in text.chars() {
            press(state, PopupKey::Text(KeyEvent::from(KeyCode::Char(c))));
        }
    }

    fn tab(state: &mut State, times: usize) {
        for _ in 0..times {
            press(state, PopupKey::Tab);
        }
    }

    fn save() -> PopupKey {
        PopupKey::Text(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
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
            PopupOutcome::Run(_) => panic!("the save needs the context"),
            _ => panic!("the save ran nothing"),
        }
    }

    fn added(output: &str) -> RunResult {
        RunResult {
            output: output.to_string(),
            error: None,
            cancelled: false,
        }
    }

    fn context(vault: Vault, mcp_config: Option<crate::mcp::McpServersConfig>) -> RequestContext {
        let app = AppState {
            vault: Arc::new(vault),
            mcp_config,
            ..AppState::test_default()
        };
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    #[test]
    fn the_stdio_form_marks_a_reference_the_vault_lacks() {
        let mut state = with_draft(sqlite());
        tab(&mut state, 5);
        assert_eq!(state.pane(), PopupPane::Form);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("not in vault"), "{wide}");
        assert!(
            wide.contains("Add 'SQLITE_DB_PATH' to the vault before restarting coyote."),
            "{wide}"
        );
        assert!(wide.contains(RESTART), "{wide}");
        insta::assert_snapshot!("mcp_add_stdio_120x36", wide);
        insta::assert_snapshot!("mcp_add_stdio_80x24", draw(&state, 80, 24));
    }

    #[test]
    fn a_typed_reference_is_marked_and_noted_at_once() {
        let mut state = state();
        type_text(&mut state, "probe");
        tab(&mut state, 3);
        type_text(&mut state, "echo");
        tab(&mut state, 3);
        assert!(!draw(&state, 120, 36).contains("not in vault"));
        type_text(&mut state, "TOKEN={{PROBE_SECRET}}");
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("not in vault"), "{wide}");
        assert!(
            wide.contains("On save, coyote asks for 'PROBE_SECRET' and adds it to the vault."),
            "{wide}"
        );

        tab(&mut state, 1);
        type_text(&mut state, "B={{DOCS_TOKEN}}");
        let wide = draw(&state, 120, 36);
        assert_eq!(wide.matches("in vault").count(), 2, "{wide}");
        assert_eq!(wide.matches("On save, coyote asks").count(), 1, "{wide}");
    }

    #[test]
    fn an_invalid_name_shows_under_the_name() {
        let mut state = with_draft(docs_search());
        assert!(matches!(press(&mut state, save()), PopupOutcome::None));
        assert_eq!(state.pane(), PopupPane::Form);
        let wide = draw(&state, 120, 36);
        assert!(
            wide.contains("Invalid MCP server name 'docs search'"),
            "{wide}"
        );
        assert!(wide.contains("in vault"), "{wide}");
        assert!(!wide.contains("not in vault"), "{wide}");
        insta::assert_snapshot!("mcp_add_http_120x36", wide);
        insta::assert_snapshot!("mcp_add_http_80x24", draw(&state, 80, 24));
    }

    #[test]
    fn an_invalid_environment_variable_shows_under_the_environment() {
        let mut state = with_draft(Draft {
            env: strings(&["LOG_LEVEL=info", "VERBOSE"]),
            ..sqlite()
        });
        assert!(matches!(press(&mut state, save()), PopupOutcome::None));
        let wide = draw(&state, 120, 36);
        let environment = wide.find("Environment").unwrap();
        let error = wide.find("'VERBOSE': expected KEY=VALUE").expect(&wide);
        assert!(environment < error, "{wide}");
    }

    #[test]
    fn an_invalid_header_or_port_shows_under_its_field() {
        let mut state = with_draft(Draft {
            name: "docs".to_string(),
            headers: strings(&["Authorization Bearer x"]),
            callback_port: "eighty".to_string(),
            ..docs_search()
        });
        assert!(matches!(press(&mut state, save()), PopupOutcome::None));
        let shown = |state: &State| {
            let Mode::Form(form) = &state.mode else {
                panic!("the form closed");
            };
            let theme = Theme::fallback(true);
            let mut terminal = Terminal::new(TestBackend::new(80, 60)).unwrap();
            terminal
                .draw(|frame| {
                    FormView {
                        state: form,
                        theme: &theme,
                    }
                    .render(frame.area(), frame.buffer_mut());
                })
                .unwrap();
            terminal.backend().to_string()
        };
        let form = shown(&state);
        let headers = form.find("Headers").unwrap();
        let header_error = form
            .find("'Authorization Bearer x': expected 'Name: Value'")
            .expect(&form);
        let port = form.find("Callback port").unwrap();
        let port_error = form.find("'eighty' is not a port number.").expect(&form);
        assert!(headers < header_error && header_error < port, "{form}");
        assert!(port < port_error, "{form}");
        assert!(!form.contains("Invalid MCP server name"), "{form}");
    }

    #[test]
    fn the_transport_decides_which_fields_show_and_keeps_the_rest() {
        let mut state = state();
        type_text(&mut state, "docs");
        press(&mut state, PopupKey::Tab);
        press(&mut state, PopupKey::Right);
        let http = draw(&state, 120, 36);
        for shown in ["Connection", "URL", "Headers", "OAuth (optional)", "docs"] {
            assert!(http.contains(shown), "{shown}: {http}");
        }
        assert!(!http.contains("Working dir"), "{http}");
        assert!(http.contains("http"), "{http}");

        press(&mut state, PopupKey::Right);
        assert_eq!(state.draft.transport, 2);
        press(&mut state, PopupKey::Right);
        let stdio = draw(&state, 120, 36);
        for shown in [
            "Command *",
            "Arguments",
            "Working dir",
            "Environment",
            "docs",
        ] {
            assert!(stdio.contains(shown), "{shown}: {stdio}");
        }
        assert!(!stdio.contains("URL"), "{stdio}");
    }

    #[test]
    fn a_switch_back_restores_the_fields_left_behind() {
        let mut state = with_draft(sqlite());
        press(&mut state, PopupKey::Tab);
        press(&mut state, PopupKey::Right);
        press(&mut state, PopupKey::Left);
        let back = draw(&state, 120, 36);
        assert!(back.contains("mcp-sqlite"), "{back}");
        assert!(back.contains("LOG_LEVEL=info"), "{back}");
    }

    #[test]
    fn a_filled_form_saves_as_a_detached_job_built_from_its_fields() {
        let mut state = with_draft(Draft {
            cwd: " ~/db ".to_string(),
            ..sqlite()
        });
        drop(detached(press(&mut state, save())));
        let spec = state.draft.spec();
        assert_eq!(spec.name, "sqlite");
        assert_eq!(spec.transport, Some(McpTransportType::Stdio));
        assert_eq!(spec.command, ["mcp-sqlite", "--db", "{{SQLITE_DB_PATH}}"]);
        assert_eq!(spec.env, ["LOG_LEVEL=info"]);
        assert_eq!(spec.cwd.as_deref(), Some("~/db"));
        assert_eq!(spec.scope, McpScopeArg::User);
        assert!(spec.url.is_none() && spec.header.is_empty());
        assert!(!spec.force);
        assert_eq!(spec.source, McpAddSource::Popup);
    }

    #[test]
    fn a_remote_spec_leaves_out_the_stdio_fields() {
        let state = with_draft(Draft {
            name: "docs".to_string(),
            transport: 2,
            command: "left-over".to_string(),
            env: strings(&["A=b"]),
            callback_port: "8765".to_string(),
            ..docs_search()
        });
        let spec = state.draft.spec();
        assert_eq!(spec.transport, Some(McpTransportType::Sse));
        assert!(spec.command.is_empty() && spec.env.is_empty());
        assert_eq!(spec.url.as_deref(), Some("https://mcp.example.com/docs"));
        assert_eq!(spec.header, ["Authorization: Bearer {{DOCS_TOKEN}}"]);
        assert_eq!(spec.callback_port, Some(8765));
        assert_eq!(spec.scope, McpScopeArg::Workspace);
    }

    #[test]
    fn the_client_secret_is_masked() {
        let mut state = with_draft(Draft {
            name: "docs".to_string(),
            ..docs_search()
        });
        tab(&mut state, 7);
        type_text(&mut state, "s3cret");
        let wide = draw(&state, 120, 36);
        assert!(!wide.contains("s3cret"), "{wide}");
        assert!(wide.contains("******"), "{wide}");
    }

    #[test]
    fn a_save_while_another_action_runs_says_why_and_runs_nothing() {
        let mut state = with_draft(sqlite());
        let busy = PopupCx {
            run_in_flight: true,
            ..cx(120)
        };
        assert!(matches!(state.on_key(save(), &busy), PopupOutcome::None));
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("Another action is running"), "{wide}");

        let turn = PopupCx {
            turn_running: true,
            ..cx(120)
        };
        drop(detached(state.on_key(save(), &turn)));
    }

    #[test]
    fn the_result_names_the_secrets_it_asked_for_and_enter_reopens_the_list() {
        let mut state = with_draft(Draft {
            env: strings(&["DB_PATH={{SQLITE_DB_PATH}}"]),
            ..sqlite()
        });
        assert!(
            draw(&state, 120, 36)
                .contains("On save, coyote asks for 'SQLITE_DB_PATH' and adds it to the vault.")
        );
        drop(detached(press(&mut state, save())));
        state.on_result(added(ADDED));
        state.set_data(data());
        assert_eq!(state.pane(), PopupPane::Dialog);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("Server added"), "{wide}");
        assert!(
            wide.contains("Secret 'SQLITE_DB_PATH' added to the vault."),
            "{wide}"
        );
        assert!(wide.contains("Restart coyote to load it."), "{wide}");
        assert!(
            wide.contains("Until then it is listed as 'restart needed'."),
            "{wide}"
        );
        insta::assert_snapshot!("mcp_added_120x36", wide);
        insta::assert_snapshot!("mcp_added_80x24", draw(&state, 80, 24));

        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::Open {
                id: PopupId::Mcp,
                filter: None
            }
        ));
    }

    #[test]
    fn a_kept_server_says_so() {
        let mut state = with_draft(sqlite());
        drop(detached(press(&mut state, save())));
        state.on_result(added("Kept the existing MCP server 'sqlite'."));
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("Server kept"), "{wide}");
        assert!(!wide.contains("Server added"), "{wide}");
    }

    /// A failed add stays in the form with what was typed, under the
    /// error, through the reload that follows the run.
    #[test]
    fn a_failed_add_shows_its_error_and_keeps_the_form() {
        let mut state = with_draft(sqlite());
        drop(detached(press(&mut state, save())));
        state.on_result(RunResult {
            output: String::new(),
            error: Some("Vault secret 'SQLITE_DB_PATH' is required by the config".to_string()),
            cancelled: false,
        });
        state.set_data(data());
        assert_eq!(state.pane(), PopupPane::Form);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("is required by the config"), "{wide}");
        assert!(wide.contains("mcp-sqlite"), "{wide}");
        assert!(matches!(
            press(&mut state, PopupKey::Esc),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn quoted_list_joins_names_in_plain_english() {
        assert_eq!(quoted_list(&strings(&["A"])), "'A'");
        assert_eq!(quoted_list(&strings(&["A", "B"])), "'A' and 'B'");
        assert_eq!(quoted_list(&strings(&["A", "B", "C"])), "'A', 'B' and 'C'");
    }

    /// The form's job writes the server to the user mcp.json, and the MCP
    /// pop-up lists it once the config is loaded again.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_saved_server_is_listed_after_a_reload() {
        let config = TestConfigDirGuard::new("mcp-add-popup");
        let store = TempLocalVault::new("mcp-add-popup");
        let ctx = context(store.vault.clone(), None);
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(load(&ctx).await.unwrap());
        type_text(&mut state, "notes");
        tab(&mut state, 3);
        type_text(&mut state, "notes-mcp");

        let job = detached(press(&mut state, save()));
        let output = job(&ctx.app, &ScriptedPrompter::refusing()).unwrap();
        let path = config.path.join("mcp.json");
        assert_eq!(
            output,
            format!(
                "MCP server 'notes' added to {}.\nRestart coyote to load it.",
                path.display()
            )
        );
        state.on_result(added(&output));
        assert_eq!(state.pane(), PopupPane::Dialog);

        let content = std::fs::read_to_string(&path).unwrap();
        let reloaded = context(
            store.vault.clone(),
            Some(load_mcp_servers(&content, &store.vault).unwrap()),
        );
        let mut list = mcp::State::new(OpenOpts { filter: None });
        list.set_data(mcp::load(&reloaded).await.unwrap());
        let theme = Theme::fallback(true);
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal
            .draw(|frame| list.render(frame, frame.area(), &theme))
            .unwrap();
        let shown = terminal.backend().to_string();
        assert!(shown.contains("notes"), "{shown}");
        assert!(shown.contains("stdio"), "{shown}");
    }
}
