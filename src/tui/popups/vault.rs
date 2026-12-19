//! The vault pop-up: its secrets, what refers to each, and the actions
//! that reveal, add, update and delete them.

use super::kit::Banner;
use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::dialog::{Dialog, DialogAnswer, DialogOption, DialogView};
use super::kit::form::{Field, FormState, FormView, Secret, Value};
use super::kit::frame::{Fold, HintLadder, HubFrame, hint_line, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::run::{PopupJob, detached_blocked, result_banner};
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::{RequestContext, live_prefix};
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::notice_center::side_by_side;
use crate::tui::theme::Theme;
use crate::vault::{self, Owner, Place, Reference};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::cell::RefCell;
use std::collections::HashMap;
use std::fmt;

const TITLE: &str = "Vault";
const COMMAND: &str = "/vault · Alt+O v";
const LIST_COLUMNS: u16 = 56;
const NAME_COLUMNS: u16 = 22;
const FORM_WIDTH: u16 = 64;
const FORM_LABEL_WIDTH: u16 = 10;
/// The borders and a blank inside each of them.
const FORM_CHROME: u16 = 4;
const NAME: &str = "Name";
const VALUE: &str = "Value";
const REQUIRED: &str = "Required.";
const HIDDEN: &str = "•••••••••••••••• (hidden: r to reveal)";
const OVERWRITE: &str = "Already in the vault. Saving replaces its value.";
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
const FORM_HINTS: HintLadder = &[
    &["Tab next", "Ctrl+S save", "Esc cancel"],
    &["Ctrl+S save", "Esc cancel"],
];
const DIALOG_HINTS: HintLadder = &[
    &[CHOOSE, "Enter confirm", "Esc keep"],
    &["Enter confirm", "Esc keep"],
];

#[derive(Debug, Default)]
pub(crate) struct Data {
    secrets: Vec<String>,
    references: HashMap<String, Vec<Reference>>,
    provider: &'static str,
}

#[derive(Debug, Default)]
pub(crate) struct Detail {
    value: Revealed,
}

/// A secret's value fetched for `r`, printed by `Debug` as `***`.
#[derive(Default)]
struct Revealed(String);

impl fmt::Debug for Revealed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("***")
    }
}

/// The secrets and what refers to them. In sandbox mode the vault
/// refuses, and the refusal is what the pop-up shows.
pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let vault = &ctx.app.vault;
    let mut secrets = vault.list_secrets(false)?;
    secrets.sort();
    Ok(Data {
        secrets,
        references: vault::references(),
        provider: vault.provider_label(),
    })
}

/// The value of secret `key`, which only `r` asks for.
pub(crate) async fn load_detail(ctx: &RequestContext, key: &str) -> anyhow::Result<Detail> {
    Ok(Detail {
        value: Revealed(ctx.app.vault.get_secret(key, false)?),
    })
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
    /// The highlighted secret's value, once `r` brought it; moving the
    /// highlight drops it.
    revealed: Option<(String, Revealed)>,
    /// The secret `r` asked for, until its value arrives.
    revealing: Option<String>,
    /// Why the actions that run on the context cannot, as of the last
    /// context the pop-up was told of.
    blocked: Option<&'static str>,
}

enum Mode {
    List,
    Form(Box<SecretForm>),
    Delete { name: String, dialog: Box<Dialog> },
}

struct SecretForm {
    form: FormState,
    /// The secret an update form replaces; an add form names its own.
    update: Option<String>,
    overwrites: bool,
}

impl SecretForm {
    fn add() -> Self {
        Self {
            form: FormState::new(vec![
                Field::text(NAME, "").required(),
                Field::secret(VALUE, "").required(),
            ])
            .label_width(FORM_LABEL_WIDTH),
            update: None,
            overwrites: false,
        }
    }

    fn update(name: &str) -> Self {
        Self {
            form: FormState::new(vec![
                Field::text(NAME, name).locked(),
                Field::secret(VALUE, "").required(),
            ])
            .label_width(FORM_LABEL_WIDTH),
            update: Some(name.to_string()),
            overwrites: false,
        }
    }

    fn name(&self) -> String {
        match (&self.update, self.form.value(NAME)) {
            (Some(name), _) => name.clone(),
            (None, Some(Value::Text(name))) => name.trim().to_string(),
            (None, _) => String::new(),
        }
    }

    /// Marks the name field while it names a secret the vault has. The
    /// mark is the field's error row, which editing the field clears, so
    /// it is set again after every key.
    fn mark_overwrite(&mut self, secrets: &[String]) {
        if self.update.is_some() {
            return;
        }
        let name = self.name();
        let overwrites = secrets.contains(&name);
        if overwrites {
            self.form.set_error(NAME, Some(OVERWRITE.to_string()));
        } else if self.overwrites {
            self.form.set_error(NAME, None);
        }
        self.overwrites = overwrites;
    }

    fn title(&self) -> String {
        match &self.update {
            Some(name) => format!("Update '{name}'"),
            None => "Add a secret".to_string(),
        }
    }

    fn command(&self) -> String {
        match &self.update {
            Some(name) => line(&format!("vault update {name}")),
            None => line("vault add"),
        }
    }
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut list = FilterList::new(vec![
            Column::fixed("Secret", NAME_COLUMNS),
            Column::flex("Used by"),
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
            revealed: None,
            revealing: None,
            blocked: None,
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        let rows = data
            .secrets
            .iter()
            .map(|name| {
                let used_by = used_by(data.references.get(name).map_or(&[], Vec::as_slice));
                ListItem::Row(ListRow {
                    key: name.clone(),
                    cells: vec![Span::raw(name.clone()), Span::raw(used_by)],
                    faded: false,
                })
            })
            .collect();
        let count = match data.secrets.len() {
            1 => "1 secret".to_string(),
            count => format!("{count} secrets"),
        };
        let list = self.list.get_mut();
        list.set_items(rows);
        list.set_footer(Line::raw(format!("{count} · {}", data.provider)));
        if self.revealed.as_ref().map(|(key, _)| key) != self.selected().as_ref() {
            self.revealed = None;
        }
        if self.revealing.is_some() && self.revealing != self.selected() {
            self.revealing = None;
        }
        self.data = Some(Box::new(data));
    }

    pub(crate) fn set_detail(&mut self, key: &str, detail: Detail) {
        if self.revealing.as_deref() == Some(key) && self.selected().as_deref() == Some(key) {
            self.revealing = None;
            self.revealed = Some((key.to_string(), detail.value));
        }
    }

    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.on_context(cx);
        match self.mode {
            Mode::List => self.list_key(key, cx.width),
            Mode::Form(_) => self.form_key(key),
            Mode::Delete { .. } => self.delete_key(key),
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        self.blocked = detached_blocked(cx);
        self.width = cx.width;
    }

    /// The banner sits in the detail pane, so a folded screen opens it in
    /// the list's place. The run may have changed the vault, so a value
    /// revealed before it is dropped; the reload that follows keeps one
    /// revealed after it.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        self.banner = result_banner(&result);
        self.revealed = None;
        if self.banner.is_some() && !side_by_side(self.width) {
            self.fold.detail_open = true;
        }
    }

    pub(crate) fn pane(&self) -> PopupPane {
        match self.mode {
            Mode::Form(_) => PopupPane::Form,
            Mode::Delete { .. } => PopupPane::Dialog,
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
        let whole_list = Rect {
            width: body.width.saturating_sub(1),
            ..body
        };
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
                    let selected = list.selected_key();
                    DetailView {
                        pane: &mut self.detail(selected, data),
                        actions: Some(&self.actions(selected)),
                        theme,
                    }
                    .render(pane, buf);
                }
            }
            Mode::Form(form) => {
                FilterListView {
                    list: &mut list,
                    theme,
                }
                .render(whole_list, buf);
                draw_form(form, area, buf, theme);
            }
            Mode::Delete { dialog, .. } => {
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
            Mode::Form(_) => "Esc cancel",
            Mode::Delete { .. } => "Esc keep",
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
                self.revealed = None;
                self.revealing = None;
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
        let selected = self.selected();
        if key == PopupKey::Act('c') {
            return selected.map_or(PopupOutcome::None, |name| {
                PopupOutcome::ToComposer(line(&format!("vault update {name}")))
            });
        }
        let Some(fired) = self
            .actions(selected.as_deref())
            .fire(key)
            .map(|action| action.key)
        else {
            return PopupOutcome::None;
        };
        match (fired, selected) {
            ("n", _) => {
                self.mode = Mode::Form(Box::new(SecretForm::add()));
                PopupOutcome::None
            }
            ("r", Some(_)) if self.revealed.is_some() => {
                self.revealed = None;
                PopupOutcome::None
            }
            ("r", Some(name)) => {
                self.revealing = Some(name.clone());
                PopupOutcome::LoadDetail(name)
            }
            ("u", Some(name)) => {
                self.mode = Mode::Form(Box::new(SecretForm::update(&name)));
                PopupOutcome::None
            }
            ("D", Some(name)) => {
                let references = self
                    .data
                    .as_ref()
                    .and_then(|data| data.references.get(&name))
                    .map_or(&[][..], Vec::as_slice);
                let dialog = Box::new(delete_dialog(&name, references));
                self.mode = Mode::Delete { name, dialog };
                PopupOutcome::None
            }
            _ => PopupOutcome::None,
        }
    }

    fn form_key(&mut self, key: PopupKey) -> PopupOutcome {
        let Mode::Form(form) = &mut self.mode else {
            return PopupOutcome::None;
        };
        match key {
            PopupKey::Esc => {
                self.mode = Mode::List;
                PopupOutcome::None
            }
            PopupKey::Text(event)
                if event.code == KeyCode::Char('s')
                    && event.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.save()
            }
            _ => {
                if form.form.handle(key) {
                    let secrets = self.data.as_ref().map_or(&[][..], |data| &data.secrets);
                    form.mark_overwrite(secrets);
                }
                PopupOutcome::None
            }
        }
    }

    /// Closes the form and runs its write, unless the form is not ready
    /// or another action is running, which the form then says.
    fn save(&mut self) -> PopupOutcome {
        let Mode::Form(form) = &mut self.mode else {
            return PopupOutcome::None;
        };
        if let Some(reason) = self.blocked {
            form.form.set_banner(Some(reason.to_string()));
            return PopupOutcome::None;
        }
        if !form.form.submit() {
            return PopupOutcome::None;
        }
        let name = form.name();
        if name.is_empty() {
            form.form.set_error(NAME, Some(REQUIRED.to_string()));
            return PopupOutcome::None;
        }
        let Some(Value::Secret(value)) = form.form.value(VALUE) else {
            return PopupOutcome::None;
        };
        let replace = form.update.is_some()
            || self
                .data
                .as_ref()
                .is_some_and(|data| data.secrets.contains(&name));
        self.mode = Mode::List;
        PopupOutcome::Run(save_job(name, value, replace))
    }

    /// Closes the dialog and runs the delete, unless another action is
    /// running, which the banner then says.
    fn delete_key(&mut self, key: PopupKey) -> PopupOutcome {
        let Mode::Delete { name, dialog } = &mut self.mode else {
            return PopupOutcome::None;
        };
        let outcome = match dialog.on_key(key) {
            None => return PopupOutcome::None,
            Some(DialogAnswer::Chose(DELETE)) => match self.blocked {
                Some(reason) => {
                    self.mode = Mode::List;
                    self.on_result(RunResult {
                        output: String::new(),
                        error: Some(reason.to_string()),
                        cancelled: false,
                    });
                    return PopupOutcome::None;
                }
                None => PopupOutcome::Run(delete_job(name.clone())),
            },
            Some(DialogAnswer::Chose(_) | DialogAnswer::Dismissed) => PopupOutcome::None,
        };
        self.mode = Mode::List;
        outcome
    }

    fn detail(&self, name: Option<&str>, data: &Data) -> DetailPane {
        let Some(name) = name else {
            let title = if data.secrets.is_empty() {
                "The vault is empty"
            } else {
                "No matches"
            };
            let mut pane = DetailPane::new(title);
            pane.set_banner(self.banner.clone());
            return pane;
        };
        let value = match &self.revealed {
            Some((key, value)) if key == name => value.0.clone(),
            _ => HIDDEN.to_string(),
        };
        let references = data.references.get(name).map_or(&[][..], Vec::as_slice);
        let used_by = if references.is_empty() {
            Section::new("Used by").text("nothing")
        } else {
            references
                .iter()
                .fold(Section::new("Used by"), |section, reference| {
                    section.text(reference_line(reference))
                })
        };
        let mut pane = DetailPane::new(name)
            .section(Section::new("Value").text(value))
            .section(used_by);
        pane.set_banner(self.banner.clone());
        pane
    }

    /// The actions on the highlighted secret, or only adding one when
    /// none is highlighted.
    fn actions(&self, name: Option<&str>) -> ActionList {
        let blocked = self.blocked.map(str::to_string);
        let mut actions = Vec::new();
        if let Some(name) = name {
            let shown = self
                .revealed
                .as_ref()
                .is_some_and(|(revealed, _)| revealed == name);
            actions.push(if shown {
                Action::new("r", "hide")
            } else {
                Action {
                    command: Some(format!(".vault get {name}")),
                    ..Action::new("r", "reveal")
                }
            });
            actions.push(Action {
                command: Some(format!(".vault update {name}")),
                disabled: blocked.clone(),
                ..Action::new("u", "update")
            });
        }
        actions.push(Action {
            command: Some(".vault add".to_string()),
            disabled: blocked.clone(),
            ..Action::new("n", "add a secret")
        });
        if let Some(name) = name {
            actions.push(Action {
                command: Some(format!(".vault delete {name}")),
                disabled: blocked,
                danger: true,
                ..Action::new("D", "delete")
            });
        }
        ActionList::new(actions)
    }
}

/// The delete dialog's option that deletes; the one before it keeps.
const DELETE: usize = 1;

/// `text` as the REPL takes it under the prefix in use.
fn line(text: &str) -> String {
    format!("{}{text}", live_prefix().display())
}

fn delete_dialog(name: &str, references: &[Reference]) -> Dialog {
    let mut body: Vec<String> = Vec::new();
    for reference in references {
        let sentence = consequence(name, reference);
        if !body.contains(&sentence) {
            body.push(sentence);
        }
    }
    if body.is_empty() {
        body.push("Nothing in the config or mcp.json refers to it.".to_string());
    }
    Dialog::new(
        format!("Delete '{name}'?"),
        body,
        vec![
            DialogOption {
                label: "Keep it".to_string(),
                danger: false,
            },
            DialogOption {
                label: format!("Delete '{name}'"),
                danger: true,
            },
        ],
        DIALOG_HINTS,
    )
}

/// What deleting the secret does to what refers to it.
fn consequence(name: &str, reference: &Reference) -> String {
    let at = match &reference.place {
        Place::Header(_) => "a header".to_string(),
        Place::Env(_) => "an environment variable".to_string(),
        Place::Argument => "an argument".to_string(),
        Place::Field(path) => format!("'{path}'"),
    };
    let placeholder = format!("{{{{{name}}}}}");
    match &reference.owner {
        Owner::McpServer(server) => format!(
            "MCP server '{server}' refers to it ({placeholder} in {at}) and won't start without it."
        ),
        Owner::Client(client) => format!(
            "Client '{client}' refers to it ({placeholder} in {at}) and won't work without it."
        ),
        Owner::Config => format!("The config refers to it ({placeholder} in {at})."),
    }
}

/// The list's "Used by" cell: each thing that refers to the secret once.
fn used_by(references: &[Reference]) -> String {
    let mut owners: Vec<String> = Vec::new();
    for reference in references {
        let owner = match &reference.owner {
            Owner::Client(client) => format!("client '{client}'"),
            Owner::McpServer(server) => {
                format!("MCP '{server}' ({})", place_kind(&reference.place))
            }
            Owner::Config => "config".to_string(),
        };
        if !owners.contains(&owner) {
            owners.push(owner);
        }
    }
    if owners.is_empty() {
        "nothing".to_string()
    } else {
        owners.join(", ")
    }
}

fn place_kind(place: &Place) -> &str {
    match place {
        Place::Header(_) => "header",
        Place::Env(_) => "env",
        Place::Argument => "argument",
        Place::Field(path) => path,
    }
}

/// A line of the detail's "Used by": the owner, then where the secret
/// sits in it and the configured text there.
fn reference_line(reference: &Reference) -> String {
    let owner = match &reference.owner {
        Owner::Client(client) => format!("client '{client}'"),
        Owner::McpServer(server) => format!("MCP server '{server}'"),
        Owner::Config => "config".to_string(),
    };
    let text = &reference.text;
    let place = match &reference.place {
        Place::Header(header) => format!("header {header}: {text}"),
        Place::Env(variable) => format!("env {variable}={text}"),
        Place::Argument => format!("argument {text}"),
        Place::Field(path) => format!("{path}: {text}"),
    };
    format!("{owner}: {place}")
}

/// Writes the form's value: over the old one when the vault has the
/// name, since the vault refuses to add a name it has.
fn save_job(name: String, value: Secret, replace: bool) -> PopupJob {
    PopupJob::Detached(Box::new(move |app, _| {
        if replace {
            app.vault.update_secret_value(&name, value.expose())?;
            Ok(format!("Secret '{name}' updated in the vault."))
        } else {
            app.vault.set_secret_value(&name, value.expose())?;
            Ok(format!("Secret '{name}' added to the vault."))
        }
    }))
}

fn delete_job(name: String) -> PopupJob {
    PopupJob::Detached(Box::new(move |app, _| {
        app.vault.delete_secret_value(&name)?;
        Ok(format!("Secret '{name}' deleted from the vault."))
    }))
}

/// The form boxed in the middle of `upper`, as tall as its rows need, on
/// a band of the chrome surface a column wider on each side.
fn draw_form(form: &SecretForm, upper: Rect, buf: &mut Buffer, theme: &Theme) {
    let room = upper.inner(MARGIN).intersection(*buf.area());
    let width = FORM_WIDTH.min(room.width.saturating_sub(2));
    if width <= FORM_CHROME || room.height <= FORM_CHROME {
        return;
    }
    let fits = |height| {
        let inner = Block::bordered().inner(Rect::new(0, 0, width, height));
        form.form.scroll_range(inner).is_none()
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
    let right: Vec<String> = [Some(form.command()), form.form.scroll_range(inner)]
        .into_iter()
        .flatten()
        .map(|text| format!(" {text} "))
        .collect();
    let block = Block::bordered()
        .title(Span::styled(format!(" {} ", form.title()), theme.heading))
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
    FormView {
        state: &form.form,
        theme,
    }
    .render(inner, buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, CommandPrefix, LivePrefix, WorkingMode, live_prefix_override};
    use crate::testing::{TempLocalVault, TestConfigDirGuard};
    use crate::tui::popups::run::{ANOTHER_RUN, BannerKind, DetachedJob, WAIT_FOR_REPLY};
    use crate::vault::Vault;
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::sync::Arc;

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const SECRETS: [&str; 4] = [
        "ANTHROPIC_API_KEY",
        "DOCS_TOKEN",
        "GITHUB_TOKEN",
        "OPENAI_API_KEY",
    ];
    const ODD: &str = "my 'odd' key";
    const SANDBOX_REFUSAL: &str = "Vault management is disabled in sandbox mode";

    fn reference(owner: Owner, place: Place, text: &str) -> Reference {
        Reference {
            owner,
            place,
            text: text.to_string(),
        }
    }

    fn state(secrets: &[&str]) -> State {
        let references = HashMap::from([
            (
                "ANTHROPIC_API_KEY".to_string(),
                vec![reference(
                    Owner::Client("claude".to_string()),
                    Place::Field("api_key".to_string()),
                    "{{ANTHROPIC_API_KEY}}",
                )],
            ),
            (
                "DOCS_TOKEN".to_string(),
                vec![reference(
                    Owner::McpServer("docs-search".to_string()),
                    Place::Header("Authorization".to_string()),
                    "Bearer {{DOCS_TOKEN}}",
                )],
            ),
            (
                "OPENAI_API_KEY".to_string(),
                vec![reference(
                    Owner::Client("openai".to_string()),
                    Place::Field("api_key".to_string()),
                    "{{OPENAI_API_KEY}}",
                )],
            ),
        ]);
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            secrets: secrets.iter().map(ToString::to_string).collect(),
            references,
            provider: "local vault",
        });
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

    fn type_text(state: &mut State, text: &str) {
        for c in text.chars() {
            press(state, PopupKey::Text(KeyEvent::from(KeyCode::Char(c))));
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
            PopupOutcome::Run(PopupJob::Line(line)) => panic!("the action ran a line: {line}"),
            PopupOutcome::Run(PopupJob::Call(_)) => panic!("the action needs the context"),
            _ => panic!("the action ran nothing"),
        }
    }

    /// Runs `outcome`'s job as the loop would, on `ctx`'s app state.
    fn run(outcome: PopupOutcome, ctx: &RequestContext) -> anyhow::Result<String> {
        detached(outcome)(&ctx.app, ctx.prompter.as_ref())
    }

    fn context(vault: Vault) -> RequestContext {
        let app = AppState {
            vault: Arc::new(vault),
            ..AppState::test_default()
        };
        RequestContext::new(Arc::new(app), WorkingMode::Repl)
    }

    #[test]
    fn the_list_shows_what_uses_each_secret_beside_the_highlighted_one() {
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("MCP 'docs-search' (header)"), "{wide}");
        assert!(
            wide.contains("MCP server 'docs-search': header Authorization: Bearer"),
            "{wide}"
        );
        insta::assert_snapshot!("vault_120x36", wide);
        insta::assert_snapshot!("vault_80x24", draw(&state, 80, 24));
        state.on_key(PopupKey::Enter, &cx(80));
        insta::assert_snapshot!("vault_opened_80x24", draw(&state, 80, 24));
    }

    #[test]
    fn r_reveals_the_value_until_the_highlight_moves() {
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        assert!(matches!(
            press(&mut state, PopupKey::Act('r')),
            PopupOutcome::LoadDetail(key) if key == "DOCS_TOKEN"
        ));
        let detail = Detail {
            value: Revealed("tok-123".to_string()),
        };
        assert_eq!(format!("{detail:?}"), "Detail { value: *** }");
        state.set_detail("DOCS_TOKEN", detail);
        let shown = draw(&state, 120, 36);
        assert!(shown.contains("tok-123"), "{shown}");
        assert!(!shown.contains("hidden: r to reveal"), "{shown}");

        press(&mut state, PopupKey::Down);
        assert!(!draw(&state, 120, 36).contains("tok-123"));
        press(&mut state, PopupKey::Up);
        let back = draw(&state, 120, 36);
        assert!(!back.contains("tok-123"), "{back}");
        assert!(back.contains("hidden: r to reveal"), "{back}");
    }

    #[test]
    fn a_value_that_arrives_after_the_highlight_moved_is_dropped() {
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Act('r'));
        press(&mut state, PopupKey::Down);
        state.set_detail(
            "ANTHROPIC_API_KEY",
            Detail {
                value: Revealed("sk-ant-123".to_string()),
            },
        );
        press(&mut state, PopupKey::Up);
        assert!(!draw(&state, 120, 36).contains("sk-ant-123"));
    }

    #[test]
    #[serial]
    fn c_puts_the_update_line_in_the_composer() {
        let mut empty = state(&[]);
        assert!(matches!(
            press(&mut empty, PopupKey::Act('c')),
            PopupOutcome::None
        ));
        let mut state = state(&SECRETS);
        assert!(matches!(
            press(&mut state, PopupKey::Act('c')),
            PopupOutcome::ToComposer(line) if line == ".vault update ANTHROPIC_API_KEY"
        ));

        let live = LivePrefix::default();
        live.store(CommandPrefix::Slash);
        let _prefix = live_prefix_override::install(live);
        assert!(matches!(
            press(&mut state, PopupKey::Act('c')),
            PopupOutcome::ToComposer(line) if line == "/vault update ANTHROPIC_API_KEY"
        ));
    }

    #[test]
    fn the_add_form_warns_before_replacing_a_secret() {
        let mut state = state(&SECRETS);
        assert!(matches!(
            press(&mut state, PopupKey::Act('n')),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Form);
        type_text(&mut state, "OPENAI_API_KEY");
        assert!(draw(&state, 120, 36).contains("Already in the vault."));
        press(&mut state, PopupKey::Tab);
        type_text(&mut state, "sk-xxxxxxxxx");
        let wide = draw(&state, 120, 36);
        assert!(!wide.contains("sk-x"), "{wide}");
        insta::assert_snapshot!("vault_add_120x36", wide);
        insta::assert_snapshot!("vault_add_80x24", draw(&state, 80, 24));

        press(&mut state, PopupKey::BackTab);
        type_text(&mut state, "_2");
        assert!(!draw(&state, 120, 36).contains("Already in the vault."));
        drop(detached(press(&mut state, save())));
        assert_eq!(state.pane(), PopupPane::List);
    }

    #[test]
    fn saving_with_an_empty_name_keeps_the_form_open() {
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Act('n'));
        assert!(matches!(press(&mut state, save()), PopupOutcome::None));
        assert_eq!(state.pane(), PopupPane::Form);
        assert!(draw(&state, 120, 36).contains("Required."));
        assert!(matches!(
            press(&mut state, PopupKey::Esc),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);
    }

    #[test]
    fn delete_asks_first_and_names_what_refers_to_the_secret() {
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('D'));
        assert_eq!(state.pane(), PopupPane::Dialog);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("Delete 'DOCS_TOKEN'?"), "{wide}");
        assert!(
            wide.contains("MCP server 'docs-search' refers to it"),
            "{wide}"
        );
        insta::assert_snapshot!("vault_delete_120x36", wide);
        insta::assert_snapshot!("vault_delete_80x24", draw(&state, 80, 24));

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

    /// While another action runs, the writes say why and open nothing;
    /// `r` only reads, so it stays.
    #[test]
    fn a_running_action_disables_the_writes() {
        let mut state = state(&SECRETS);
        let busy = PopupCx {
            run_in_flight: true,
            ..cx(120)
        };
        for key in ['u', 'n', 'D'] {
            assert!(matches!(
                state.on_key(PopupKey::Act(key), &busy),
                PopupOutcome::None
            ));
            assert_eq!(state.pane(), PopupPane::List, "{key}");
        }
        let shown = draw(&state, 120, 36);
        assert!(shown.contains(&format!("update: {ANOTHER_RUN}")), "{shown}");
        assert!(matches!(
            state.on_key(PopupKey::Act('r'), &busy),
            PopupOutcome::LoadDetail(_)
        ));

        press(&mut state, PopupKey::Act('n'));
        type_text(&mut state, "NEW");
        press(&mut state, PopupKey::Tab);
        type_text(&mut state, "value");
        assert!(matches!(state.on_key(save(), &busy), PopupOutcome::None));
        assert_eq!(state.pane(), PopupPane::Form);
        assert!(draw(&state, 120, 36).contains(ANOTHER_RUN));
    }

    /// A turn running leaves every write enabled: they touch only the
    /// vault, never the context the turn holds.
    #[test]
    fn a_running_turn_leaves_the_writes_enabled() {
        let mut state = state(&SECRETS);
        let turn = PopupCx {
            turn_running: true,
            ..cx(120)
        };
        state.on_context(&turn);
        let shown = draw(&state, 120, 36);
        assert!(!shown.contains(WAIT_FOR_REPLY), "{shown}");

        state.on_key(PopupKey::Act('u'), &turn);
        type_text(&mut state, "value");
        drop(detached(state.on_key(save(), &turn)));
        state.on_key(PopupKey::Act('n'), &turn);
        type_text(&mut state, "NEW");
        press(&mut state, PopupKey::Tab);
        type_text(&mut state, "value");
        drop(detached(state.on_key(save(), &turn)));
        state.on_key(PopupKey::Act('D'), &turn);
        state.on_key(PopupKey::Down, &turn);
        drop(detached(state.on_key(PopupKey::Enter, &turn)));
        assert!(state.banner.is_none());
    }

    #[test]
    fn the_end_of_a_run_lifts_the_block_it_set() {
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        let running = PopupCx {
            run_in_flight: true,
            ..cx(120)
        };
        state.on_context(&running);
        let blocked = draw(&state, 120, 36);
        assert!(blocked.contains(ANOTHER_RUN), "{blocked}");

        state.on_result(RunResult {
            output: "Secret 'DOCS_TOKEN' updated in the vault.".to_string(),
            error: None,
            cancelled: false,
        });
        state.on_context(&cx(120));
        let after = draw(&state, 120, 36);
        assert!(!after.contains(ANOTHER_RUN), "{after}");
    }

    #[test]
    fn delete_confirmed_while_another_action_runs_runs_nothing_and_says_why() {
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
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
    }

    #[test]
    fn a_reveal_asked_for_during_a_run_survives_the_reload_after_it() {
        let reloaded = state(&SECRETS);
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('r'));
        state.set_data(*reloaded.data.unwrap());
        state.set_detail(
            "DOCS_TOKEN",
            Detail {
                value: Revealed("tok-123".to_string()),
            },
        );
        let shown = draw(&state, 120, 36);
        assert!(shown.contains("tok-123"), "{shown}");
    }

    #[test]
    fn a_reveal_for_a_secret_the_reload_removed_is_dropped() {
        let reloaded = state(&["ANTHROPIC_API_KEY", "GITHUB_TOKEN"]);
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('r'));
        state.set_data(*reloaded.data.unwrap());
        state.set_detail(
            "DOCS_TOKEN",
            Detail {
                value: Revealed("tok-123".to_string()),
            },
        );
        assert!(state.revealed.is_none());
        assert!(!draw(&state, 120, 36).contains("tok-123"));
    }

    #[test]
    fn a_reveal_asked_for_after_a_save_survives_the_slower_reload() {
        let reloaded = state(&SECRETS);
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        state.on_result(RunResult {
            output: "Secret 'DOCS_TOKEN' updated in the vault.".to_string(),
            error: None,
            cancelled: false,
        });
        press(&mut state, PopupKey::Act('r'));
        state.set_detail(
            "DOCS_TOKEN",
            Detail {
                value: Revealed("tok-456".to_string()),
            },
        );
        state.set_data(*reloaded.data.unwrap());
        let shown = draw(&state, 120, 36);
        assert!(shown.contains("tok-456"), "{shown}");
        assert!(
            shown.contains("Secret 'DOCS_TOKEN' updated in the vault."),
            "{shown}"
        );
    }

    #[test]
    fn a_reveal_from_before_a_run_is_dropped_when_it_reports() {
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('r'));
        state.set_detail(
            "DOCS_TOKEN",
            Detail {
                value: Revealed("tok-123".to_string()),
            },
        );
        state.on_result(RunResult {
            output: "Secret 'DOCS_TOKEN' updated in the vault.".to_string(),
            error: None,
            cancelled: false,
        });
        let after = draw(&state, 120, 36);
        assert!(!after.contains("tok-123"), "{after}");
        assert!(after.contains("hidden: r to reveal"), "{after}");
    }

    #[test]
    fn a_shown_value_whose_secret_the_reload_removed_is_hidden() {
        let reloaded = state(&["ANTHROPIC_API_KEY", "GITHUB_TOKEN"]);
        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Down);
        press(&mut state, PopupKey::Act('r'));
        state.set_detail(
            "DOCS_TOKEN",
            Detail {
                value: Revealed("tok-123".to_string()),
            },
        );
        state.set_data(*reloaded.data.unwrap());
        assert!(state.revealed.is_none());
        assert!(!draw(&state, 120, 36).contains("tok-123"));
    }

    #[test]
    fn an_error_on_an_empty_vault_is_drawn() {
        let mut state = state(&[]);
        state.on_result(RunResult {
            output: String::new(),
            error: Some("provider 'local' configuration error".to_string()),
            cancelled: false,
        });
        let wide = draw(&state, 120, 36);
        assert!(
            wide.contains("provider 'local' configuration error"),
            "{wide}"
        );
        insta::assert_snapshot!("vault_empty_error_120x36", wide);
    }

    #[test]
    fn a_result_on_a_narrow_screen_shows_without_pressing_enter() {
        let mut state = state(&SECRETS);
        state.on_key(PopupKey::Down, &cx(80));
        state.on_result(RunResult {
            output: "Secret 'DOCS_TOKEN' updated in the vault.".to_string(),
            error: None,
            cancelled: false,
        });
        assert_eq!(state.pane(), PopupPane::Detail);
        let narrow = draw(&state, 80, 24);
        assert!(
            narrow.contains("Secret 'DOCS_TOKEN' updated in the vault."),
            "{narrow}"
        );
        insta::assert_snapshot!("vault_result_folded_80x24", narrow);

        state.on_key(PopupKey::Left, &cx(80));
        assert_eq!(state.pane(), PopupPane::List);
    }

    /// Every action on a name with a space and quotes runs a job on that
    /// exact name, never a REPL line, which would keep the quotes.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn every_action_on_an_odd_name_calls_the_vault_with_that_name() {
        let _config = TestConfigDirGuard::new("vault-popup-odd-name");
        let store = TempLocalVault::new("popup-odd-name");
        store.vault.set_secret_value(ODD, "one").unwrap();
        let ctx = context(store.vault.clone());
        let mut state = state(&[ODD]);

        assert!(matches!(
            press(&mut state, PopupKey::Act('r')),
            PopupOutcome::LoadDetail(key) if key == ODD
        ));
        assert_eq!(load_detail(&ctx, ODD).await.unwrap().value.0, "one");

        press(&mut state, PopupKey::Act('u'));
        type_text(&mut state, "two");
        let text = run(press(&mut state, save()), &ctx).unwrap();
        assert_eq!(text, "Secret 'my 'odd' key' updated in the vault.");
        assert_eq!(store.vault.get_secret(ODD, false).unwrap(), "two");

        press(&mut state, PopupKey::Act('n'));
        type_text(&mut state, ODD);
        press(&mut state, PopupKey::Tab);
        type_text(&mut state, "three");
        run(press(&mut state, save()), &ctx).unwrap();
        assert_eq!(store.vault.get_secret(ODD, false).unwrap(), "three");

        let new = "new 'odd' name";
        press(&mut state, PopupKey::Act('n'));
        type_text(&mut state, new);
        press(&mut state, PopupKey::Tab);
        type_text(&mut state, "four");
        let text = run(press(&mut state, save()), &ctx).unwrap();
        assert_eq!(text, "Secret 'new 'odd' name' added to the vault.");
        assert_eq!(store.vault.get_secret(new, false).unwrap(), "four");

        press(&mut state, PopupKey::Act('D'));
        press(&mut state, PopupKey::Down);
        let text = run(press(&mut state, PopupKey::Enter), &ctx).unwrap();
        assert_eq!(text, "Secret 'my 'odd' key' deleted from the vault.");
        assert_eq!(store.vault.list_secrets(false).unwrap(), [new]);
    }

    /// In sandbox mode the vault refuses: loading fails with the refusal,
    /// which the pop-up's failed-load view shows, and a write's refusal
    /// lands in the banner. A delete is refused the same way.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_sandbox_refusal_reaches_the_user() {
        let ctx = context(Vault::sandboxed());
        let err = load(&ctx).await.unwrap_err();
        assert!(err.to_string().contains(SANDBOX_REFUSAL), "{err}");

        let mut state = state(&SECRETS);
        press(&mut state, PopupKey::Act('n'));
        type_text(&mut state, "NEW");
        press(&mut state, PopupKey::Tab);
        type_text(&mut state, "value");
        let err = run(press(&mut state, save()), &ctx).unwrap_err();
        state.on_result(RunResult {
            output: String::new(),
            error: Some(err.to_string()),
            cancelled: false,
        });
        let banner = state.banner.as_ref().expect("the refusal shows");
        assert_eq!(banner.kind, BannerKind::Error);
        assert!(banner.paragraphs[0].contains(SANDBOX_REFUSAL), "{banner:?}");

        let mut list = self::state(&SECRETS);
        press(&mut list, PopupKey::Act('D'));
        press(&mut list, PopupKey::Down);
        let err = run(press(&mut list, PopupKey::Enter), &ctx).unwrap_err();
        assert!(err.to_string().contains(SANDBOX_REFUSAL), "{err}");
    }
}
