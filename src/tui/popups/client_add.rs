//! The pop-up that adds a client, opened over the clients pop-up: a
//! provider picked from a list, then a form that grows a field for each
//! question the provider's setup asks.

use super::kit::dialog::{Dialog, DialogView};
use super::kit::form::{Field, FormState, FormView, Value};
use super::kit::frame::{HintLadder, hint_line};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::run::{PopupJob, detached_blocked, result_banner};
use super::{OpenOpts, PopupCx, PopupId, PopupKey, PopupOutcome, RunResult};
use crate::client::list_client_types;
use crate::config::add_client::{
    AddClientDispatch, SANDBOX_REFUSAL, add_client_dispatch, add_client_with_provider,
    added_client_message,
};
use crate::config::{RequestContext, live_prefix, paths};
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, input_default_text};
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::plain_text;
use crate::tui::theme::Theme;
use crate::utils::home_relative;
use crate::vault::collecting_notices;
use anyhow::{anyhow, bail};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Rect};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::cell::RefCell;
use std::sync::mpsc;
use std::thread;

const COMMAND: &str = ".client add";
const PICK_TITLE: &str = "Add a client: provider";
const PROVIDER: &str = "Provider";
/// What an answered secret shows, whatever its length.
const MASK: &str = "********";
const LIST_WIDTH: u16 = 52;
const FORM_WIDTH: u16 = 76;
/// Wide enough for the labels the providers' questions use, such as
/// `Provider Name (required):`.
const LABEL_WIDTH: u16 = 26;
/// The borders and a blank inside each of them.
const CHROME: u16 = 4;
const MOVE: &str = "↑↓ move"; // debris-exempt: the arrows are the keys
const PICK_HINTS: HintLadder = &[
    &["type to filter", MOVE, "Enter next", "Esc cancel"],
    &[MOVE, "Enter next", "Esc cancel"],
    &["Enter next", "Esc cancel"],
];
const ANSWER_HINTS: HintLadder = &[&["Enter answer", "Esc cancel"]];
const WAIT_HINTS: HintLadder = &[&["Esc close"]];
const RESULT_HINTS: HintLadder = &[&["Enter ok"]];

#[derive(Debug, Default)]
pub(crate) struct Data {
    providers: Vec<String>,
    config_path: String,
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(_ctx: &RequestContext) -> anyhow::Result<Data> {
    Ok(Data {
        providers: list_client_types()
            .into_iter()
            .map(str::to_string)
            .collect(),
        config_path: home_relative(&paths::config_file()),
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

pub(crate) struct State {
    /// Drawing records the list's page size and selection, and `render`
    /// only gets `&self`.
    list: Box<RefCell<FilterList>>,
    data: Option<Data>,
    mode: Mode,
    blocked: Option<&'static str>,
}

enum Mode {
    Pick { banner: Option<&'static str> },
    Ask(Box<Asking>),
    Result(Box<Dialog>),
}

/// The form for the provider picked: the questions answered so far,
/// locked, and the one the add waits on.
struct Asking {
    provider: String,
    config_path: String,
    /// Every label asked so far, so a question asked again can be told
    /// apart from its reason.
    asked: Vec<String>,
    answered: Vec<Answered>,
    question: Option<Question>,
    banner: Option<String>,
    failed: bool,
    form: FormState,
}

/// An answer as the form shows it; a secret keeps only whether it was
/// empty.
struct Answered {
    label: String,
    shown: String,
    masked: bool,
}

struct Question {
    label: String,
    reason: Option<String>,
    req: Box<PromptRequest>,
    reply: mpsc::Sender<PromptAnswer>,
}

impl Asking {
    fn new(provider: String, config_path: String) -> Self {
        let mut asking = Self {
            provider,
            config_path,
            asked: Vec::new(),
            answered: Vec::new(),
            question: None,
            banner: None,
            failed: false,
            form: FormState::new(Vec::new()),
        };
        asking.rebuild();
        asking
    }

    fn rebuild(&mut self) {
        self.form = self.form_skipping(0);
    }

    /// The form with its first `skip` locked fields left out.
    fn form_skipping(&self, skip: usize) -> FormState {
        let provider = Field::text(PROVIDER, &self.provider).locked();
        let answered = self.answered.iter().map(|answered| {
            let field = if answered.masked {
                Field::secret(&answered.label, &answered.shown)
            } else {
                Field::text(&answered.label, &answered.shown)
            };
            field.locked()
        });
        let fields = std::iter::once(provider)
            .chain(answered)
            .skip(skip)
            .collect();
        let mut form = FormState::new(fields).label_width(LABEL_WIDTH);
        if let Some(question) = &self.question {
            form.append(question_field(question));
        }
        // A failed or cancelled add saved nothing, even when its error has
        // no text to show as a banner.
        if !self.failed {
            form.set_notes(&[format!(
                "Saved to {} (with a backup). Restart coyote for the change to take effect.",
                self.config_path
            )]);
        }
        form.set_banner(self.banner.clone());
        form
    }

    /// With no question to focus the form shows its top, so when it does
    /// not fit in `inner` this leaves out the oldest answers until it
    /// does, keeping the note at its end in view. Gives back that form
    /// and the range of rows it shows.
    fn tail(&self, inner: Rect) -> Option<(FormState, String)> {
        if self.question.is_some() {
            return None;
        }
        let full = self.form.scroll_range(inner)?;
        let (_, total) = full.rsplit_once('/')?;
        let total: u16 = total.parse().ok()?;
        let form = (1..=self.answered.len())
            .map(|skip| self.form_skipping(skip))
            .find(|form| form.scroll_range(inner).is_none())?;
        // The form keeps a blank row above and below what it shows.
        let shown = (2..=inner.height)
            .find(|&height| form.scroll_range(Rect { height, ..inner }).is_none())?
            - 2;
        let first = total.saturating_sub(shown) + 1;
        Some((form, format!("{first}-{total}/{total}")))
    }

    /// A question asked again drops the answer it refused, so each label
    /// shows once and names one field.
    fn ask(&mut self, req: Box<PromptRequest>, reply: mpsc::Sender<PromptAnswer>) {
        let (asked, reason) = label_and_reason(&req.question, &self.asked);
        // The form finds a field by its label, and the locked provider
        // field already has this one.
        let label = if asked == PROVIDER {
            format!("{asked}:")
        } else {
            asked.clone()
        };
        if !self.asked.contains(&asked) {
            self.asked.push(asked);
        }
        self.answered.retain(|answered| answered.label != label);
        self.question = Some(Question {
            label,
            reason,
            req,
            reply,
        });
        self.rebuild();
    }

    /// Answers with what was typed, or an input's default when nothing was.
    fn answer(&mut self) {
        let Some(question) = self.question.take() else {
            return;
        };
        let (answer, shown, masked) = match self.form.value(&question.label) {
            Some(Value::Secret(secret)) => {
                let text = secret.expose().to_string();
                let shown = if text.is_empty() { "" } else { MASK };
                (text, shown.to_string(), true)
            }
            Some(Value::Text(text))
                if text.is_empty() && question.req.action == PromptAction::Input =>
            {
                let text = input_default_text(&question.req).unwrap_or_default();
                (text.clone(), text, false)
            }
            Some(Value::Text(text)) => (text.clone(), text, false),
            _ => {
                let _ = question.reply.send(PromptAnswer::Cancelled);
                self.rebuild();
                return;
            }
        };
        self.answered.push(Answered {
            label: question.label,
            shown,
            masked,
        });
        // The add dropped its receiver when it gave up, so a failed send is fine.
        let _ = question.reply.send(PromptAnswer::Text(answer));
        self.rebuild();
    }

    fn cancel(&mut self) {
        if let Some(question) = self.question.take() {
            let _ = question.reply.send(PromptAnswer::Cancelled);
            self.rebuild();
        }
    }

    fn hints(&self) -> HintLadder<'static> {
        if self.question.is_some() {
            ANSWER_HINTS
        } else {
            WAIT_HINTS
        }
    }
}

/// A question asked again leads with why, as `prompt::reask` puts it:
/// `{reason} {label}`, the reason ending in a full stop and the label one
/// asked before. Anything else is all label.
fn label_and_reason(question: &str, asked: &[String]) -> (String, Option<String>) {
    let question = plain_text(question);
    let question = question.trim();
    asked
        .iter()
        .filter_map(|label| {
            let reason = question.strip_suffix(label.as_str())?.strip_suffix(' ')?;
            reason.ends_with('.').then_some((label, reason))
        })
        .max_by_key(|(label, _)| label.len())
        .map_or_else(
            || (question.to_string(), None),
            |(label, reason)| (label.clone(), Some(reason.to_string())),
        )
}

fn question_field(question: &Question) -> Field {
    let req = &question.req;
    let mut field = if req.action == PromptAction::Password {
        Field::secret(&question.label, "")
    } else {
        Field::text(&question.label, "")
    };
    if req.action == PromptAction::Input
        && let Some(default) = input_default_text(req)
    {
        field = field.placeholder(&plain_text(&default).replace('\n', " "));
    }
    let help: Vec<&str> = [question.reason.as_deref(), req.help.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    if !help.is_empty() {
        field = field.help(&help.join(" "));
    }
    field
}

impl State {
    pub(crate) fn new(_opts: OpenOpts) -> Self {
        let mut list = FilterList::new(vec![Column::flex("")]).ranked();
        list.on_key(PopupKey::Filter);
        Self {
            list: Box::new(RefCell::new(list)),
            data: None,
            mode: Mode::Pick { banner: None },
            blocked: None,
        }
    }

    pub(crate) fn set_data(&mut self, data: Data) {
        let rows = data
            .providers
            .iter()
            .map(|provider| {
                ListItem::Row(ListRow {
                    key: provider.clone(),
                    cells: vec![Span::raw(provider.clone())],
                    faded: false,
                })
            })
            .collect();
        self.list.get_mut().set_items(rows);
        self.data = Some(data);
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    pub(crate) fn on_key(&mut self, key: PopupKey, _cx: &PopupCx) -> PopupOutcome {
        match &mut self.mode {
            Mode::Pick { .. } if key == PopupKey::Esc => PopupOutcome::Close,
            Mode::Pick { .. } if self.data.is_none() => PopupOutcome::None,
            Mode::Pick { .. } if key == PopupKey::Enter => self.pick(),
            Mode::Pick { .. } => {
                self.list.get_mut().on_key(key);
                PopupOutcome::None
            }
            Mode::Ask(asking) => match key {
                PopupKey::Esc if asking.question.is_none() => PopupOutcome::Close,
                PopupKey::Esc => {
                    asking.cancel();
                    PopupOutcome::None
                }
                PopupKey::Enter => {
                    asking.answer();
                    PopupOutcome::None
                }
                _ => {
                    if asking.question.is_some() {
                        asking.form.handle(key);
                    }
                    PopupOutcome::None
                }
            },
            // The App does not reload the clients pop-up when a pop-up over
            // it closes, so opening it again is what lists the new client.
            Mode::Result(_) if matches!(key, PopupKey::Enter | PopupKey::Esc) => {
                PopupOutcome::Open {
                    id: PopupId::Clients,
                    filter: None,
                }
            }
            Mode::Result(_) => PopupOutcome::None,
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        self.blocked = detached_blocked(cx);
        if self.blocked.is_none()
            && let Mode::Pick { banner } = &mut self.mode
        {
            *banner = None;
        }
    }

    /// Asks an input or a password the add asks as the form's next field;
    /// anything else, or a second question at once, is handed back.
    pub(crate) fn take_question(
        &mut self,
        req: Box<PromptRequest>,
        reply: mpsc::Sender<PromptAnswer>,
    ) -> Result<(), (Box<PromptRequest>, mpsc::Sender<PromptAnswer>)> {
        match &mut self.mode {
            Mode::Ask(asking)
                if asking.question.is_none()
                    && matches!(req.action, PromptAction::Input | PromptAction::Password) =>
            {
                asking.ask(req, reply);
                Ok(())
            }
            _ => Err((req, reply)),
        }
    }

    /// A failure stays in the form under its banner; a success shows what
    /// was written.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        let Mode::Ask(asking) = &mut self.mode else {
            return;
        };
        if result.error.is_some() || result.cancelled {
            asking.question = None;
            asking.failed = true;
            asking.banner = result_banner(&result).map(|banner| banner.paragraphs.join("\n"));
            asking.rebuild();
            return;
        }
        let body = result.output.lines().map(str::to_string).collect();
        self.mode = Mode::Result(Box::new(Dialog::new(
            "Client added",
            body,
            Vec::new(),
            RESULT_HINTS,
        )));
    }

    pub(crate) fn pane(&self) -> PopupPane {
        match self.mode {
            Mode::Pick { .. } if self.data.is_none() => PopupPane::List,
            Mode::Pick { .. } => PopupPane::Filter,
            Mode::Ask(_) => PopupPane::Form,
            Mode::Result(_) => PopupPane::Dialog,
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(data) = &self.data else {
            super::draw_loading_strip(frame, area, theme);
            return;
        };
        let buf = frame.buffer_mut();
        match &self.mode {
            Mode::Pick { banner } => {
                draw_pick(&mut self.list.borrow_mut(), data, *banner, area, buf, theme);
            }
            Mode::Ask(asking) => draw_form(asking, area, buf, theme),
            Mode::Result(dialog) => DialogView { dialog, theme }.render(area, buf),
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        match &self.mode {
            Mode::Pick { .. } => "Enter next  Esc cancel",
            Mode::Ask(asking) if asking.question.is_some() => "Enter answer  Esc cancel",
            Mode::Ask(_) => super::CLOSE_HINT,
            Mode::Result(_) => "Enter ok",
        }
    }

    /// Moves to the form for the highlighted provider and starts the add,
    /// unless another action is running, which the list then says.
    fn pick(&mut self) -> PopupOutcome {
        let Mode::Pick { banner } = &mut self.mode else {
            return PopupOutcome::None;
        };
        if let Some(reason) = self.blocked {
            *banner = Some(reason);
            return PopupOutcome::None;
        }
        let Some(provider) = self.list.get_mut().selected_key().map(str::to_string) else {
            return PopupOutcome::None;
        };
        let config_path = self
            .data
            .as_ref()
            .map(|data| data.config_path.clone())
            .unwrap_or_default();
        self.mode = Mode::Ask(Box::new(Asking::new(provider.clone(), config_path)));
        PopupOutcome::Run(add_job(provider))
    }
}

/// Adds the client as `.client add` does, the provider already picked.
/// The job runs on a thread already inside the runtime's `block_on`,
/// where no runtime can be entered, so the add gets a thread and a
/// runtime of its own. That runtime is multi-threaded because the vault
/// calls `block_in_place`, which a current-thread runtime refuses.
fn add_job(provider: String) -> PopupJob {
    PopupJob::Detached(Box::new(move |app, prompter| {
        let config_path = paths::config_file();
        match add_client_dispatch(&config_path) {
            AddClientDispatch::Refuse => bail!(SANDBOX_REFUSAL),
            AddClientDispatch::FirstRun => bail!(
                "There is no config file at {}; run `coyote --add-client` to create one",
                config_path.display()
            ),
            AddClientDispatch::AddClient => {}
        }
        let mut notices: Vec<String> = Vec::new();
        let (added, vault_notices) = thread::scope(|scope| {
            scope
                .spawn(|| {
                    let runtime = tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .enable_all()
                        .build()?;
                    anyhow::Ok(
                        runtime.block_on(collecting_notices(add_client_with_provider(
                            &config_path,
                            &app.vault,
                            prompter,
                            &app.config.clients,
                            &mut |text| notices.push(text.to_string()),
                            Some(provider),
                        ))),
                    )
                })
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })?;
        notices.extend(vault_notices);
        match added {
            Ok(added) => {
                notices.push(added_client_message(&added, &config_path));
                Ok(notices.join("\n"))
            }
            Err(err) if notices.is_empty() => Err(err),
            Err(err) => Err(anyhow!("{err:#}\n{}", notices.join("\n"))),
        }
    }))
}

/// The room inside the frame of the Clients pop-up drawn on `upper`, then
/// the room that pop-up takes up.
fn rooms(upper: Rect, buf: &Buffer) -> [Rect; 2] {
    let framed = upper.inner(MARGIN).intersection(*buf.area());
    [framed.inner(Margin::new(1, 1)), framed]
}

/// Where a box `width` wide goes: in the middle of the first of `rooms`
/// with a height whose inside `fits`, as tall as the first such height,
/// or as tall as the last room when none has. Gives back the box and the
/// room it sits in.
fn place(rooms: &[Rect], width: u16, fits: impl Fn(Rect) -> bool) -> Option<(Rect, Rect)> {
    let sized: Vec<(Rect, u16)> = rooms
        .iter()
        .map(|&room| (room, width.min(room.width.saturating_sub(2))))
        .filter(|&(room, width)| width > CHROME && room.height > CHROME)
        .collect();
    let fitting = |&(room, width): &(Rect, u16)| {
        (CHROME + 1..=room.height)
            .find(|&height| fits(Block::bordered().inner(Rect::new(0, 0, width, height))))
    };
    let ((room, width), height) = sized
        .iter()
        .find_map(|sized| Some((*sized, fitting(sized)?)))
        .or_else(|| sized.last().map(|&sized| (sized, sized.0.height)))?;
    let area = Rect {
        x: room.x + (room.width - width) / 2,
        y: room.y
            + ((room.height - height) / 2)
                .max(1)
                .min(room.height - height),
        width,
        height,
    };
    Some((area, room))
}

/// The box's border with `title`, the command and `extra` at the right
/// of its top, and `hints` along its bottom, on a band of the chrome
/// surface a column wider on each side.
fn draw_box(
    (area, room): (Rect, Rect),
    title: &str,
    extra: Option<String>,
    hints: HintLadder,
    buf: &mut Buffer,
    theme: &Theme,
) {
    let right: Vec<String> = [Some(live_prefix().spell(COMMAND)), extra]
        .into_iter()
        .flatten()
        .map(|text| format!(" {text} "))
        .collect();
    let block = Block::bordered()
        .title(Span::styled(format!(" {title} "), theme.heading))
        .title(Line::styled(right.join("─"), theme.faded).right_aligned())
        .title_bottom(hint_line(hints, area.width, theme));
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
}

/// The filter, the providers under it, and why the add cannot start when
/// it cannot, each a blank row and column in from the border.
fn draw_pick(
    list: &mut FilterList,
    data: &Data,
    banner: Option<&str>,
    upper: Rect,
    buf: &mut Buffer,
    theme: &Theme,
) {
    let banner_rows = if banner.is_some() { 2 } else { 0 };
    let rows = u16::try_from(data.providers.len()).unwrap_or(u16::MAX);
    let wanted = rows.saturating_add(3 + banner_rows);
    // The list scrolls, so the box keeps inside the frame however many
    // providers there are.
    let inside = &rooms(upper, buf)[..1];
    let Some(placed) = place(inside, LIST_WIDTH, |inner| inner.height >= wanted) else {
        return;
    };
    draw_box(placed, PICK_TITLE, None, PICK_HINTS, buf, theme);
    let mut body = Block::bordered().inner(placed.0).inner(Margin::new(1, 1));
    if let Some(banner) = banner
        && body.height > banner_rows
    {
        body.height -= banner_rows;
        let error = theme.thread_failed;
        let y = body.bottom() + 1;
        buf.set_stringn(body.x, y, banner, usize::from(body.width), error);
    }
    FilterListView { list, theme }.render(body, buf);
}

fn draw_form(asking: &Asking, upper: Rect, buf: &mut Buffer, theme: &Theme) {
    let form = &asking.form;
    let Some(placed) = place(&rooms(upper, buf), FORM_WIDTH, |inner| {
        form.scroll_range(inner).is_none()
    }) else {
        return;
    };
    let inner = Block::bordered().inner(placed.0);
    let title = format!("Add a client: {}", asking.provider);
    let tail = asking.tail(inner);
    let (form, range) = match &tail {
        Some((form, range)) => (form, Some(range.clone())),
        None => (form, form.scroll_range(inner)),
    };
    draw_box(placed, &title, range, asking.hints(), buf, theme);
    FormView { state: form, theme }.render(inner, buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::ALL_PROVIDER_MODELS;
    use crate::config::AppState;
    use crate::config::add_client::add_client_interactive;
    use crate::events::Origin;
    use crate::prompt::ScriptedPrompter;
    use crate::sandbox::SANDBOX_ENV_FLAG;
    use crate::testing::{EnvVarGuard, TempLocalVault, TestConfigDirGuard};
    use crate::tui::OwnerGuard;
    use crate::tui::control::spawn_work;
    use crate::tui::popups::run::{ANOTHER_RUN, DetachedJob};
    use crossterm::event::{KeyCode, KeyEvent};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::fs;
    use std::sync::Arc;

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const OFFLINE_API_BASE: &str = "http://127.0.0.1:1/v1";
    const MODELS_HELP: &str = "Fetch models failed: error sending request. \
                               Separated by commas, e.g. llama3.3,qwen2.5";
    const PROVIDERS: [&str; 5] = [
        "openai",
        "claude",
        "openai-compatible",
        "openrouter",
        "deepseek",
    ];
    const ADDED: &str = "Added client 'lab-box' to ~/.config/coyote/config.yaml.\n\
                         Restart coyote for the change to take effect.";
    const CONFIG_PATH: &str = "~/.config/coyote/config.yaml";
    const CONFIG: &str = "model: openai:gpt-4o\nclients:\n- type: openai\n  \
                          api_key: '{{OPENAI_API_KEY}}'\n";

    fn state() -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(Data {
            providers: PROVIDERS.iter().map(ToString::to_string).collect(),
            config_path: CONFIG_PATH.to_string(),
        });
        state
    }

    fn cx(turn_running: bool, run_in_flight: bool) -> PopupCx {
        PopupCx {
            width: 120,
            turn_running,
            run_in_flight,
        }
    }

    fn press(state: &mut State, key: PopupKey) -> PopupOutcome {
        state.on_key(key, &cx(false, false))
    }

    fn type_text(state: &mut State, text: &str) {
        for c in text.chars() {
            press(state, PopupKey::Text(KeyEvent::from(KeyCode::Char(c))));
        }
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
            PopupOutcome::Run(_) => panic!("the add needs the context"),
            _ => panic!("the add ran nothing"),
        }
    }

    /// The add of `openai-compatible`, picked from the list, and the
    /// state showing its form.
    fn picked() -> (State, DetachedJob) {
        let mut state = state();
        type_text(&mut state, "openai-comp");
        let job = detached(press(&mut state, PopupKey::Enter));
        (state, job)
    }

    fn asking() -> State {
        picked().0
    }

    fn job(provider: &str) -> DetachedJob {
        match add_job(provider.to_string()) {
            PopupJob::Detached(job) => job,
            _ => panic!("the add is not detached"),
        }
    }

    fn request(action: PromptAction, question: &str) -> Box<PromptRequest> {
        Box::new(PromptRequest::new(action, question, Origin::detached()))
    }

    /// Hands `state` the question as App does, giving back where its
    /// answer arrives.
    fn ask(state: &mut State, req: Box<PromptRequest>) -> mpsc::Receiver<PromptAnswer> {
        let (reply, answers) = mpsc::channel();
        assert!(state.take_question(req, reply).is_ok(), "not taken");
        answers
    }

    fn answered(state: &mut State, action: PromptAction, question: &str, typed: &str) {
        let answers = ask(state, request(action, question));
        type_text(state, typed);
        press(state, PopupKey::Enter);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text(typed.to_string()))
        );
    }

    /// The bottom border of the box, where its hints are.
    fn hint_row(screen: &str) -> &str {
        screen
            .lines()
            .find(|line| line.contains('└'))
            .expect("the box has a bottom border")
    }

    fn added(output: &str) -> RunResult {
        RunResult {
            output: output.to_string(),
            error: None,
            cancelled: false,
        }
    }

    #[test]
    fn the_provider_list_filters_as_typed() {
        let mut state = state();
        assert_eq!(state.pane(), PopupPane::Filter);
        type_text(&mut state, "op");
        for (width, height) in [(120, 36), (80, 24)] {
            let screen = draw(&state, width, height);
            assert!(screen.contains("Add a client: provider"), "{screen}");
            assert!(screen.contains(".client add"), "{screen}");
            assert!(screen.contains("/ op"), "{screen}");
            assert!(screen.contains("openrouter"), "{screen}");
            assert!(!screen.contains("claude"), "{screen}");
            assert!(
                hint_row(&screen)
                    .contains(&format!("type to filter  {MOVE}  Enter next  Esc cancel")),
                "{screen}"
            );
            insta::assert_snapshot!(format!("client_add_provider_{width}x{height}"), screen);
        }
    }

    #[test]
    fn esc_on_the_list_closes() {
        let mut state = state();
        type_text(&mut state, "op");
        assert!(matches!(
            press(&mut state, PopupKey::Esc),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn enter_on_a_provider_starts_the_add_with_its_form() {
        let state = asking();
        assert_eq!(state.pane(), PopupPane::Form);
        let screen = draw(&state, 120, 36);
        assert!(
            screen.contains("Add a client: openai-compatible"),
            "{screen}"
        );
        assert!(screen.contains("Provider"), "{screen}");
        assert!(hint_row(&screen).contains("Esc close"), "{screen}");
    }

    #[test]
    fn an_input_question_becomes_the_focused_field_and_enter_answers_it() {
        let mut state = asking();
        let answers = ask(
            &mut state,
            request(PromptAction::Input, "Provider Name (required):"),
        );
        let screen = draw(&state, 120, 36);
        assert!(screen.contains("Provider Name (required):"), "{screen}");
        assert!(screen.contains('▸'), "{screen}");
        assert!(
            hint_row(&screen).contains("Enter answer  Esc cancel"),
            "{screen}"
        );
        type_text(&mut state, "lab-box");
        assert!(draw(&state, 120, 36).contains("lab-box"));
        press(&mut state, PopupKey::Enter);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("lab-box".to_string()))
        );
        let screen = draw(&state, 120, 36);
        assert!(screen.contains("lab-box"), "{screen}");
        assert!(!screen.contains('▸'), "{screen}");
    }

    #[test]
    fn an_empty_input_answers_its_default() {
        let mut state = asking();
        let answers = ask(
            &mut state,
            Box::new(PromptRequest {
                default: Some(serde_json::json!("llama3.3")),
                ..*request(PromptAction::Input, "LLMs to add (required):")
            }),
        );
        assert!(draw(&state, 120, 36).contains("llama3.3"));
        press(&mut state, PopupKey::Enter);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("llama3.3".to_string()))
        );
    }

    #[test]
    fn a_password_stays_masked() {
        let mut state = asking();
        let answers = ask(
            &mut state,
            request(PromptAction::Password, "API Key (optional):"),
        );
        let key = "sk-lab-0123456789";
        let typed = "*".repeat(key.len());
        type_text(&mut state, key);
        let screen = draw(&state, 120, 36);
        assert!(!screen.contains(key), "{screen}");
        assert!(screen.contains(&typed), "{screen}");
        press(&mut state, PopupKey::Enter);
        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Text(key.to_string())));
        let screen = draw(&state, 120, 36);
        assert!(!screen.contains(key), "{screen}");
        assert!(screen.contains(MASK), "{screen}");
        assert!(!screen.contains(&typed), "{screen}");
    }

    #[test]
    fn answered_questions_stay_in_the_form_as_it_grows() {
        let mut state = asking();
        answered(
            &mut state,
            PromptAction::Input,
            "Provider Name (required):",
            "lab-box",
        );
        answered(
            &mut state,
            PromptAction::Input,
            "API Base (required):",
            OFFLINE_API_BASE,
        );
        answered(
            &mut state,
            PromptAction::Password,
            "API Key (optional):",
            "sk-lab",
        );
        let answers = ask(
            &mut state,
            Box::new(PromptRequest {
                help: Some(MODELS_HELP.to_string()),
                ..*request(PromptAction::Input, "LLMs to add (required):")
            }),
        );
        assert!(draw(&state, 120, 36).contains("Fetch models failed"));
        type_text(&mut state, "llama3.3");
        press(&mut state, PopupKey::Enter);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("llama3.3".to_string()))
        );
        for (width, height) in [(120, 36), (80, 24)] {
            let screen = draw(&state, width, height);
            for shown in ["Provider", "lab-box", OFFLINE_API_BASE, MASK, "llama3.3"] {
                assert!(screen.contains(shown), "{shown}: {screen}");
            }
            assert!(!screen.contains("sk-lab"), "{screen}");
            for note in [
                format!("Saved to {CONFIG_PATH} (with a backup)."),
                "for the change to take effect.".to_string(),
            ] {
                assert!(screen.contains(&note), "{note}: {screen}");
            }
            assert!(hint_row(&screen).contains("Esc close"), "{screen}");
            insta::assert_snapshot!(format!("client_add_questions_{width}x{height}"), screen);
        }
    }

    #[test]
    fn a_live_question_shows_its_default_and_help_with_the_answer_hints() {
        let mut state = asking();
        answered(
            &mut state,
            PromptAction::Input,
            "Provider Name (required):",
            "lab-box",
        );
        answered(
            &mut state,
            PromptAction::Input,
            "API Base (required):",
            OFFLINE_API_BASE,
        );
        let _answers = ask(
            &mut state,
            Box::new(PromptRequest {
                default: Some(serde_json::json!("llama3.3")),
                help: Some(MODELS_HELP.to_string()),
                ..*request(PromptAction::Input, "LLMs to add (required):")
            }),
        );
        for (width, height) in [(120, 36), (80, 24)] {
            let screen = draw(&state, width, height);
            for shown in ["llama3.3", "Fetch models failed", "▸"] {
                assert!(screen.contains(shown), "{shown}: {screen}");
            }
            assert!(
                screen.contains(&format!("Saved to {CONFIG_PATH} (with a backup).")),
                "{screen}"
            );
            let border = hint_row(&screen).split(['└', '┘']).nth(1).unwrap_or("");
            assert_eq!(
                border.trim_matches(['─', ' ']),
                "Enter answer  Esc cancel",
                "{screen}"
            );
            insta::assert_snapshot!(format!("client_add_live_question_{width}x{height}"), screen);
        }
    }

    #[test]
    fn a_question_asked_again_shows_why_in_place_of_the_refused_answer() {
        let mut state = asking();
        answered(
            &mut state,
            PromptAction::Input,
            "Provider Name (required):",
            "openai",
        );
        let answers = ask(
            &mut state,
            request(
                PromptAction::Input,
                "The name clashes with the existing client 'openai'. Provider Name (required):",
            ),
        );
        let screen = draw(&state, 120, 36);
        assert_eq!(screen.matches("Provider Name").count(), 1, "{screen}");
        assert!(
            screen.contains("The name clashes with the existing client"),
            "{screen}"
        );
        assert!(screen.contains("'openai'."), "{screen}");
        type_text(&mut state, "lab-box");
        press(&mut state, PopupKey::Enter);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("lab-box".to_string()))
        );
    }

    #[test]
    fn a_label_with_a_full_stop_stays_whole() {
        let mut state = asking();
        let answers = ask(
            &mut state,
            request(PromptAction::Input, "Org. ID (optional):"),
        );
        let screen = draw(&state, 120, 36);
        assert!(screen.contains("Org. ID (optional):"), "{screen}");
        type_text(&mut state, "acme");
        press(&mut state, PopupKey::Enter);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("acme".to_string()))
        );
    }

    #[test]
    fn a_question_labelled_provider_is_not_the_provider_field() {
        let mut state = asking();
        let answers = ask(&mut state, request(PromptAction::Input, PROVIDER));
        type_text(&mut state, "acme");
        press(&mut state, PopupKey::Enter);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("acme".to_string()))
        );
        let screen = draw(&state, 120, 36);
        assert!(screen.contains("openai-compatible"), "{screen}");
        assert!(screen.contains("acme"), "{screen}");
    }

    #[test]
    fn an_answer_with_no_field_to_read_cancels() {
        let mut asking = Asking::new("openai".to_string(), CONFIG_PATH.to_string());
        let (reply, answers) = mpsc::channel();
        asking.question = Some(Question {
            label: "Missing".to_string(),
            reason: None,
            req: request(PromptAction::Input, "Missing"),
            reply,
        });
        asking.answer();
        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Cancelled));
        assert!(asking.answered.is_empty());
    }

    #[test]
    fn esc_cancels_the_question_and_keeps_the_form() {
        let mut state = asking();
        let answers = ask(
            &mut state,
            request(PromptAction::Input, "API Base (required):"),
        );
        assert!(matches!(
            press(&mut state, PopupKey::Esc),
            PopupOutcome::None
        ));
        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Cancelled));
        assert_eq!(state.pane(), PopupPane::Form);
        assert!(matches!(
            press(&mut state, PopupKey::Esc),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn a_closed_popup_leaves_its_question_unanswered() {
        let mut state = asking();
        let answers = ask(
            &mut state,
            request(PromptAction::Input, "API Base (required):"),
        );
        drop(state);
        assert_eq!(answers.recv(), Err(mpsc::RecvError));
    }

    #[test]
    fn confirms_selects_and_questions_before_the_form_are_handed_back() {
        let (reply, _answers) = mpsc::channel();
        let mut picking = state();
        assert!(
            picking
                .take_question(request(PromptAction::Input, "Name"), reply.clone())
                .is_err()
        );
        let mut state = asking();
        for action in [PromptAction::Confirm, PromptAction::Select] {
            assert!(
                state
                    .take_question(request(action, "Set as default?"), reply.clone())
                    .is_err()
            );
        }
        let _first = ask(
            &mut state,
            request(PromptAction::Input, "API Base (required):"),
        );
        assert!(
            state
                .take_question(request(PromptAction::Input, "Second"), reply)
                .is_err()
        );
    }

    #[test]
    fn a_pick_while_another_action_runs_says_why_and_runs_nothing() {
        let mut state = state();
        state.on_context(&cx(false, true));
        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Filter);
        for (width, height) in [(120, 36), (80, 24)] {
            let screen = draw(&state, width, height);
            assert!(screen.contains(ANOTHER_RUN), "{screen}");
            assert!(
                hint_row(&screen)
                    .contains(&format!("type to filter  {MOVE}  Enter next  Esc cancel")),
                "{screen}"
            );
            insta::assert_snapshot!(format!("client_add_busy_{width}x{height}"), screen);
        }

        state.on_context(&cx(true, false));
        drop(detached(press(&mut state, PopupKey::Enter)));
        assert_eq!(state.pane(), PopupPane::Form);
    }

    #[test]
    fn the_busy_banner_clears_once_nothing_else_runs() {
        let mut state = state();
        state.on_context(&cx(false, true));
        press(&mut state, PopupKey::Enter);
        assert!(draw(&state, 120, 36).contains(ANOTHER_RUN));
        state.on_context(&cx(false, false));
        let screen = draw(&state, 120, 36);
        assert!(!screen.contains(ANOTHER_RUN), "{screen}");
        assert_eq!(state.pane(), PopupPane::Filter);
    }

    #[test]
    fn the_result_says_to_restart_and_enter_reopens_the_clients() {
        let mut state = asking();
        state.on_result(added(ADDED));
        assert_eq!(state.pane(), PopupPane::Dialog);
        for (width, height) in [(120, 36), (80, 24)] {
            let screen = draw(&state, width, height);
            assert!(screen.contains("Client added"), "{screen}");
            assert!(
                screen.contains("Restart coyote for the change to take effect."),
                "{screen}"
            );
            assert!(hint_row(&screen).contains("Enter ok"), "{screen}");
            insta::assert_snapshot!(format!("client_add_result_{width}x{height}"), screen);
        }
        assert!(matches!(
            press(&mut state, PopupKey::Enter),
            PopupOutcome::Open {
                id: PopupId::Clients,
                filter: None
            }
        ));
    }

    #[test]
    fn a_failed_add_shows_its_error_in_the_form() {
        let mut state = asking();
        answered(
            &mut state,
            PromptAction::Input,
            "Provider Name (required):",
            "lab-box",
        );
        let _answers = ask(
            &mut state,
            request(PromptAction::Input, "API Base (required):"),
        );
        press(&mut state, PopupKey::Esc);
        state.on_result(RunResult {
            output: String::new(),
            error: Some("No client added.".to_string()),
            cancelled: false,
        });
        assert_eq!(state.pane(), PopupPane::Form);
        for (width, height) in [(120, 36), (80, 24)] {
            let screen = draw(&state, width, height);
            assert!(screen.contains("No client added."), "{screen}");
            for saved in ["Saved to", "Restart coyote"] {
                assert!(!screen.contains(saved), "{saved}: {screen}");
            }
            assert!(hint_row(&screen).contains("Esc close"), "{screen}");
            insta::assert_snapshot!(format!("client_add_failed_{width}x{height}"), screen);
        }
        assert!(matches!(
            press(&mut state, PopupKey::Esc),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn a_failed_add_without_error_text_drops_the_restart_note() {
        let mut state = asking();
        state.on_result(RunResult {
            output: String::new(),
            error: Some("  ".to_string()),
            cancelled: false,
        });
        let screen = draw(&state, 120, 36);
        for saved in ["Saved to", "Restart coyote"] {
            assert!(!screen.contains(saved), "{saved}: {screen}");
        }
    }

    #[test]
    #[serial]
    fn the_add_refuses_in_a_sandbox_and_without_a_config_file() {
        let _config = TestConfigDirGuard::new("client-add-refusals");
        let app = AppState::test_default();
        let prompter = ScriptedPrompter::refusing();

        let sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let error = job("openai")(&app, &prompter).unwrap_err().to_string();
        assert_eq!(error, SANDBOX_REFUSAL);
        drop(sandbox);

        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let error = job("openai")(&app, &prompter).unwrap_err().to_string();
        assert!(error.starts_with("There is no config file at "), "{error}");
        assert!(prompter.requests().is_empty());
    }

    /// The pop-up's add, run where the loop runs it, writes the config
    /// `.client add` writes for the same answers.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_popup_writes_what_client_add_writes() {
        let _tui_on = OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let guard = TestConfigDirGuard::new("client-add-popup");
        let answers = || {
            vec![
                PromptAnswer::Text("lab box".to_string()),
                PromptAnswer::Text(OFFLINE_API_BASE.to_string()),
                PromptAnswer::Text("sk-lab".to_string()),
                PromptAnswer::Text("llama3.3".to_string()),
                PromptAnswer::Confirmed(true),
            ]
        };

        let repl_path = guard.path.join("repl.yaml");
        fs::write(&repl_path, CONFIG).unwrap();
        let repl_vault = TempLocalVault::new("client-add-repl");
        let mut script = vec![PromptAnswer::Selected("openai-compatible".to_string())];
        script.extend(answers());
        add_client_interactive(
            &repl_path,
            &repl_vault.vault,
            &ScriptedPrompter::new(script),
            &[],
            &mut |_| {},
        )
        .await
        .unwrap();

        let path = paths::config_file();
        fs::write(&path, CONFIG).unwrap();
        let store = TempLocalVault::new("client-add-popup");
        let app = Arc::new(AppState {
            vault: Arc::new(store.vault.clone()),
            ..AppState::test_default()
        });
        let (_, job) = picked();
        let prompter = ScriptedPrompter::new(answers());
        let output = spawn_work(async move { job(&app, &prompter) })
            .await
            .unwrap()
            .unwrap();

        assert!(
            output.ends_with("Restart coyote for the change to take effect."),
            "{output}"
        );
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            fs::read_to_string(&repl_path).unwrap()
        );
        assert_eq!(
            store.vault.get_secret("LAB_BOX_API_KEY", false).unwrap(),
            "sk-lab"
        );
    }

    /// The vault's confirmation of a stored key reaches the job's output,
    /// which the vault only collects in place of printing it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_vault_confirmation_lands_in_the_output() {
        let _tui_on = OwnerGuard::tui_for_test();
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let _guard = TestConfigDirGuard::new("client-add-vault-notice");
        fs::write(paths::config_file(), CONFIG).unwrap();
        let store = TempLocalVault::new("client-add-vault-notice");
        let app = Arc::new(AppState {
            vault: Arc::new(store.vault.clone()),
            ..AppState::test_default()
        });
        let model = ALL_PROVIDER_MODELS
            .iter()
            .find(|provider| provider.provider == "cohere")
            .and_then(|provider| provider.models.iter().find(|m| m.model_type == "chat"))
            .map(|m| m.name.clone())
            .unwrap();
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Text("lab-box".to_string()),
            PromptAnswer::Text("sk-lab".to_string()),
            PromptAnswer::Selected(model),
            PromptAnswer::Confirmed(false),
        ]);
        let job = job("cohere");

        let output = spawn_work(async move { job(&app, &prompter) })
            .await
            .unwrap()
            .unwrap();

        assert!(
            output.contains("Secret 'LAB-BOX-API-KEY' added to the vault."),
            "{output}"
        );
        assert!(
            output.ends_with("Restart coyote for the change to take effect."),
            "{output}"
        );
    }
}
