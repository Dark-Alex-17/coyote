//! The RAGs pop-up: your RAGs with their documents and settings, Enter to
//! use one or start a temporary one, and a form that builds a new one.

use super::kit::Banner;
use super::kit::actions::{Action, ActionList};
use super::kit::detail::{DetailPane, DetailView, Section};
use super::kit::dialog::{Dialog, DialogView};
use super::kit::form::{Field, FormState, FormView, Value};
use super::kit::frame::{Fold, HintLadder, HubFrame, hint_line, hub_frame, hub_panes};
use super::kit::list::{Column, FilterList, FilterListView, ListItem, ListRow};
use super::run::{PopupJob, TypedJob, result_banner, stay_blocked};
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::{RequestContext, TEMP_RAG_NAME, live_prefix};
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, input_default_text};
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::notice_center::side_by_side;
use crate::tui::plain_text;
use crate::tui::theme::Theme;
use crate::utils::create_abort_signal;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::cell::RefCell;
use std::sync::mpsc;
use unicode_width::UnicodeWidthStr;

const TITLE: &str = "RAGs";
const COMMAND: &str = "/rag · Alt+O g"; // debris-exempt: the dot is the separator the frame draws
/// Hint rows, widest first, their entries two spaces apart: with both
/// panes shown, with only the list, and with the detail opened in its
/// place.
const WIDE_HINTS: [&str; 2] = [
    "↑↓ move  / filter  Enter use  c to composer  ? keys  Esc close", // debris-exempt: the arrows are the keys
    "↑↓ move  Enter use  ? keys  Esc close", // debris-exempt: the arrows are the keys
];
const NARROW_HINTS: [&str; 2] = [
    "↑↓ move  / filter  Enter open  c to composer  ? keys  Esc close", // debris-exempt: the arrows are the keys
    "↑↓ move  Enter open  ? keys  Esc close", // debris-exempt: the arrows are the keys
];
const OPENED_HINTS: [&str; 2] = [
    "Enter use  c to composer  Esc back  ? keys",
    "Enter use  Esc back",
];
const FORM_HINTS: [&str; 3] = [
    "Tab next  Shift+Tab back  Ctrl+S build  Esc cancel",
    "Tab next  Ctrl+S build  Esc cancel",
    "Ctrl+S build  Esc cancel",
];
const ANSWER_HINTS: [&str; 1] = ["Enter answer  Esc cancel"];
const WAIT_HINTS: [&str; 1] = ["Esc back"];
const RESULT_HINTS: HintLadder = &[&["Enter ok"]];
const LIST_COLUMNS: u16 = 53;
const COLUMNS: [Column; 4] = [
    Column::fixed("", 1),
    Column::fixed("RAG", 15),
    Column::fixed("Docs", 4).right_aligned(),
    Column::flex("Embedding model"),
];
const ACTIVE_MARK: &str = "●"; // debris-exempt: the dot marks the RAG in use
const ACTIVE_STATUS: &str = "● active"; // debris-exempt: the dot marks the RAG in use
/// The temporary RAG's row key, which no RAG file name can be.
const TEMP_KEY: &str = "/temp";
const TEMP_LABEL: &str = "+ Start a temporary RAG";
const TEMP_TITLE: &str = "Temporary RAG";
const TEMP_ABOUT: &str = "Asks for an embedding model and documents, then builds a RAG \
                          you use until you stop. It is not saved.";
const UNREADABLE: &str = "?";
const ATTACHED: &str = "its documents live elsewhere";
const REBUILD: &str = ".rebuild rag";
const ATTACH: &str = ".rag attach";
const FORM_TITLE: &str = "New RAG";
const FORM_COMMAND: &str = ".rag";
const FORM_WIDTH: u16 = 76;
/// The borders and a blank inside each of them.
const FORM_CHROME: u16 = 4;
/// Wide enough for the questions the build asks, such as `Set graph
/// expansion hops:`.
const LABEL_WIDTH: u16 = 26;
const NAME: &str = "Name";
const EMBEDDING_MODEL: &str = "Embedding model";
const CHUNK_SIZE: &str = "Chunk size";
const CHUNK_OVERLAP: &str = "Chunk overlap";
const FROM_CONFIG: &str = "from config";
const COST_NOTE: &str =
    "Building embeds every document with the model above, which can cost money.";
/// What an answered secret shows, whatever its length.
const MASK: &str = "********";

#[derive(Debug, Default)]
pub(crate) struct Data {
    rags: Vec<RagEntry>,
    active: Option<Active>,
    presets: Presets,
}

#[derive(Debug)]
struct RagEntry {
    name: String,
    /// The RAG's file, home-relative.
    path: String,
    /// Why the file does not read, when it does not.
    settings: Result<Settings, String>,
}

#[derive(Debug)]
struct Settings {
    embedding_model: String,
    chunk_size: usize,
    chunk_overlap: usize,
    top_k: usize,
    reranker: Option<String>,
    documents: Vec<String>,
    files: usize,
}

/// The RAG in use; the temporary one has no name.
#[derive(Debug)]
struct Active {
    name: Option<String>,
    attached: bool,
}

/// The settings the config gives every new RAG, which the build does not
/// ask for.
#[derive(Debug, Default, Clone)]
struct Presets {
    embedding_model: Option<String>,
    chunk_size: Option<usize>,
    chunk_overlap: Option<usize>,
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(ctx: &RequestContext) -> anyhow::Result<Data> {
    let config = &ctx.app.config;
    Ok(Data {
        rags: ctx
            .rag_rows()
            .into_iter()
            .map(|row| RagEntry {
                name: row.name,
                path: row.path,
                settings: row.settings.map(|settings| Settings {
                    files: settings.file_count(),
                    embedding_model: settings.embedding_model,
                    chunk_size: settings.chunk_size,
                    chunk_overlap: settings.chunk_overlap,
                    top_k: settings.top_k,
                    reranker: settings.reranker_model,
                    documents: settings.document_paths,
                }),
            })
            .collect(),
        active: ctx.active_rag().map(|active| Active {
            name: active.name,
            attached: active.attached,
        }),
        presets: Presets {
            embedding_model: config.rag_embedding_model.clone(),
            chunk_size: config.rag_chunk_size,
            chunk_overlap: config.rag_chunk_overlap,
        },
    })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// A row of the list: the temporary RAG's, or a RAG's.
#[derive(Clone, Copy)]
enum Picked<'a> {
    Temp,
    Rag(&'a RagEntry),
}

impl Data {
    fn picked(&self, key: Option<&str>) -> Option<Picked<'_>> {
        let key = key?;
        if key == TEMP_KEY {
            return Some(Picked::Temp);
        }
        self.rags
            .iter()
            .find(|rag| rag.name == key)
            .map(Picked::Rag)
    }

    fn is_active(&self, picked: Picked) -> bool {
        let Some(active) = &self.active else {
            return false;
        };
        match picked {
            Picked::Temp => active.name.is_none(),
            Picked::Rag(rag) => active.name.as_deref() == Some(rag.name.as_str()),
        }
    }
}

/// The line that uses the row's RAG. `.rag` takes the rest of its line as
/// the name, so the name goes in unquoted.
fn use_line(picked: Picked) -> String {
    match picked {
        Picked::Temp => ".rag".to_string(),
        Picked::Rag(rag) => format!(".rag {}", rag.name),
    }
}

/// Builds and uses the RAG `name` as `.rag <name>` does, wizard and sync
/// hooks included. The `.rag` arm takes its argument as typed, so the job
/// calls what it calls instead of sending a line.
fn build_job(name: String) -> PopupJob {
    let call: TypedJob = Box::new(move |ctx| {
        Box::pin(async move {
            ctx.use_rag(Some(&name), create_abort_signal()).await?;
            Ok(String::new())
        })
    });
    PopupJob::Call(call)
}

pub(crate) struct State {
    /// Drawing records the list's page size and selection, and `render`
    /// only gets `&self`.
    list: Box<RefCell<FilterList>>,
    data: Option<Box<Data>>,
    fold: Fold,
    mode: Mode,
    /// The screen width as of the last key, which decides whether a run
    /// result needs the folded detail opened to show.
    width: u16,
    /// What the last run said, until the next key.
    banner: Option<Banner>,
    blocked: Option<&'static str>,
}

enum Mode {
    List,
    NewRag(Box<NewRag>),
    Built(Box<Dialog>),
}

/// The new-RAG form: the name, the settings the config presets, and each
/// question the build asks once it runs, answered ones locked.
struct NewRag {
    name: String,
    presets: Vec<(&'static str, String)>,
    /// Names a new RAG can't take: the RAGs listed.
    taken: Vec<String>,
    running: bool,
    answered: Vec<Answered>,
    question: Option<Question>,
    banner: Option<String>,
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
    req: Box<PromptRequest>,
    reply: mpsc::Sender<PromptAnswer>,
}

impl NewRag {
    fn new(data: &Data) -> Self {
        let presets = &data.presets;
        let presets = [
            (EMBEDDING_MODEL, presets.embedding_model.clone()),
            (CHUNK_SIZE, presets.chunk_size.map(|size| size.to_string())),
            (
                CHUNK_OVERLAP,
                presets.chunk_overlap.map(|overlap| overlap.to_string()),
            ),
        ]
        .into_iter()
        .filter_map(|(label, value)| value.map(|value| (label, value)))
        .collect();
        let mut new = Self {
            name: String::new(),
            presets,
            taken: data.rags.iter().map(|rag| rag.name.clone()).collect(),
            running: false,
            answered: Vec::new(),
            question: None,
            banner: None,
            form: FormState::new(Vec::new()),
        };
        new.rebuild();
        new
    }

    /// Builds the form again from what it holds; the name is locked while
    /// the build runs.
    fn rebuild(&mut self) {
        if !self.running
            && let Some(Value::Text(name)) = self.form.value(NAME)
        {
            self.name = name;
        }
        let mut name = Field::text(NAME, &self.name).required();
        if self.running {
            name = name.locked();
        }
        let presets = self
            .presets
            .iter()
            .map(|(label, value)| Field::text(label, value).locked().help(FROM_CONFIG));
        let answered = self.answered.iter().map(|answered| {
            let field = if answered.masked {
                Field::secret(&answered.label, &answered.shown)
            } else {
                Field::text(&answered.label, &answered.shown)
            };
            field.locked()
        });
        let fields = std::iter::once(name)
            .chain(presets)
            .chain(answered)
            .collect();
        let mut form = FormState::new(fields).label_width(LABEL_WIDTH);
        if let Some(question) = &self.question {
            form.append(question_field(question));
        }
        form.set_notes(&[COST_NOTE.to_string()]);
        form.set_banner(self.banner.clone());
        self.form = form;
    }

    /// Starts the build once the name is filled and free, unless the
    /// context is away, which the banner then says.
    fn save(&mut self, blocked: Option<&'static str>) -> PopupOutcome {
        if let Some(reason) = blocked {
            self.banner = Some(reason.to_string());
            self.form.set_banner(self.banner.clone());
            return PopupOutcome::None;
        }
        if !self.form.submit() {
            return PopupOutcome::None;
        }
        let name = match self.form.value(NAME) {
            Some(Value::Text(name)) => name.trim().to_string(),
            _ => String::new(),
        };
        if let Some(error) = self.name_error(&name) {
            self.form.set_error(NAME, Some(error));
            return PopupOutcome::None;
        }
        self.name = name.clone();
        self.running = true;
        self.answered.clear();
        self.banner = None;
        self.rebuild();
        PopupOutcome::Run(build_job(name))
    }

    fn name_error(&self, name: &str) -> Option<String> {
        if name.is_empty() {
            Some("Required.".to_string())
        } else if self.taken.iter().any(|taken| taken == name) {
            Some(format!("'{name}' already exists."))
        } else if name == TEMP_RAG_NAME {
            Some(format!("'{name}' is the temporary RAG's name."))
        } else if name.contains(['/', '\\']) {
            Some("A name can't hold '/' or '\\'.".to_string())
        } else if name.split(' ').next() == Some("attach") {
            Some("A name can't start with 'attach'.".to_string())
        } else {
            None
        }
    }

    /// A question asked again drops the answer it replaces, so each label
    /// shows once.
    fn ask(&mut self, req: Box<PromptRequest>, reply: mpsc::Sender<PromptAnswer>) {
        let label = plain_text(&req.question).trim().to_string();
        self.answered.retain(|answered| answered.label != label);
        self.question = Some(Question { label, req, reply });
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
        // A build that gave up has nothing left to tell.
        let _ = question.reply.send(PromptAnswer::Text(answer));
        self.rebuild();
    }

    fn cancel(&mut self) {
        if let Some(question) = self.question.take() {
            let _ = question.reply.send(PromptAnswer::Cancelled);
            self.rebuild();
        }
    }

    /// A failed or cancelled build leaves the form to fix and build again,
    /// under what went wrong.
    fn fail(&mut self, banner: Option<String>) {
        self.running = false;
        self.question = None;
        self.banner = banner;
        self.rebuild();
    }

    fn hints(&self) -> &'static [&'static str] {
        if self.question.is_some() {
            &ANSWER_HINTS
        } else if self.running {
            &WAIT_HINTS
        } else {
            &FORM_HINTS
        }
    }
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
    if let Some(help) = &req.help {
        field = field.help(help);
    }
    field
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        let mut list = FilterList::new(COLUMNS.to_vec());
        if let Some(filter) = opts.filter {
            list.set_query(filter);
        }
        Self {
            list: Box::new(RefCell::new(list)),
            data: None,
            fold: Fold::default(),
            mode: Mode::List,
            width: u16::MAX,
            banner: None,
            blocked: None,
        }
    }

    /// Lists the temporary RAG first, so a bare `/rag` then Enter starts
    /// one, then your RAGs.
    pub(crate) fn set_data(&mut self, data: Data) {
        let temp = ListItem::Row(temp_row(data.is_active(Picked::Temp)));
        let rags = data
            .rags
            .iter()
            .map(|rag| ListItem::Row(rag_row(rag, data.is_active(Picked::Rag(rag)))));
        let count = match data.rags.len() {
            1 => "1 RAG".to_string(),
            count => format!("{count} RAGs"),
        };
        let active = match &data.active {
            Some(Active {
                name: Some(name), ..
            }) => format!("'{name}' active"),
            Some(Active { name: None, .. }) => "temporary RAG active".to_string(),
            None => "none active".to_string(),
        };
        let list = self.list.get_mut();
        list.set_items(std::iter::once(temp).chain(rags).collect());
        list.set_footer(Line::raw(format!("{count} · {active}"))); // debris-exempt: the dot is the footer's separator
        self.data = Some(Box::new(data));
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    /// Enter uses the highlighted RAG or starts a temporary one, `c` puts
    /// that line in the composer, `n` opens the new-RAG form and the other
    /// letters act on the RAG in use; while the filter has the keys they go
    /// to it.
    pub(crate) fn on_key(&mut self, key: PopupKey, cx: &PopupCx) -> PopupOutcome {
        self.width = cx.width;
        match self.mode {
            Mode::NewRag(_) => return self.form_key(key),
            Mode::Built(_) => {
                return match key {
                    PopupKey::Enter | PopupKey::Esc => PopupOutcome::Close,
                    _ => PopupOutcome::None,
                };
            }
            Mode::List => {}
        }
        self.banner = None;
        let Some(data) = self.data.as_deref() else {
            return match key {
                PopupKey::Esc => PopupOutcome::Close,
                _ => PopupOutcome::None,
            };
        };
        let list = self.list.get_mut();
        if list.filtering() {
            list.on_key(key);
            return PopupOutcome::None;
        }
        if self.fold.on_key(key, cx.width) {
            return PopupOutcome::None;
        }
        let picked = data.picked(list.selected_key());
        match key {
            PopupKey::Enter => picked.map_or(PopupOutcome::None, |picked| {
                PopupOutcome::Leave(use_line(picked))
            }),
            PopupKey::Act('c') => picked.map_or(PopupOutcome::None, |picked| {
                PopupOutcome::ToComposer(use_line(picked))
            }),
            PopupKey::Act(_) => {
                let actions = ActionList::new(actions(picked, data, self.blocked));
                let Some(action) = actions.fire(key) else {
                    return PopupOutcome::None;
                };
                match (action.key, action.command.clone()) {
                    ("R", Some(line)) => PopupOutcome::Run(PopupJob::Line(line)),
                    ("n", _) => {
                        self.mode = Mode::NewRag(Box::new(NewRag::new(data)));
                        PopupOutcome::None
                    }
                    ("a", _) => PopupOutcome::ToComposer(format!("{ATTACH} ")),
                    (_, Some(line)) => PopupOutcome::Leave(line),
                    _ => PopupOutcome::None,
                }
            }
            PopupKey::Esc if !list.on_key(key) => PopupOutcome::Close,
            _ => {
                list.on_key(key);
                PopupOutcome::None
            }
        }
    }

    pub(crate) fn on_context(&mut self, cx: &PopupCx) {
        self.blocked = stay_blocked(cx);
        self.width = cx.width;
    }

    /// Asks an input or a password the build asks as the form's next
    /// field; anything else, or a second question at once, is handed back.
    pub(crate) fn take_question(
        &mut self,
        req: Box<PromptRequest>,
        reply: mpsc::Sender<PromptAnswer>,
    ) -> Result<(), (Box<PromptRequest>, mpsc::Sender<PromptAnswer>)> {
        match &mut self.mode {
            Mode::NewRag(new)
                if new.running
                    && new.question.is_none()
                    && matches!(req.action, PromptAction::Input | PromptAction::Password) =>
            {
                new.ask(req, reply);
                Ok(())
            }
            _ => Err((req, reply)),
        }
    }

    /// A build that failed stays in the form under its banner and one that
    /// worked says the RAG is in use. Any other result shows in the detail
    /// pane, which a folded screen opens in the list's place.
    pub(crate) fn on_result(&mut self, result: RunResult) {
        let shown = result_banner(&result);
        if let Mode::NewRag(new) = &mut self.mode
            && new.running
        {
            if result.error.is_some() || result.cancelled {
                new.fail(shown.map(|banner| banner.paragraphs.join("\n")));
                return;
            }
            let mut body = vec![format!("'{}' is active.", new.name)];
            if let Some(banner) = shown {
                body.push(String::new());
                body.extend(banner.paragraphs);
            }
            self.mode = Mode::Built(Box::new(Dialog::new(
                FORM_TITLE,
                body,
                Vec::new(),
                RESULT_HINTS,
            )));
            return;
        }
        self.banner = shown;
        if self.banner.is_some() && !side_by_side(self.width) {
            self.fold.detail_open = true;
        }
    }

    pub(crate) fn pane(&self) -> PopupPane {
        match self.mode {
            Mode::NewRag(_) => PopupPane::Form,
            Mode::Built(_) => PopupPane::Dialog,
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
        let entries = ladder(self.list_hints(area.width));
        let hints: Vec<&[&'static str]> = entries.iter().map(Vec::as_slice).collect();
        let buf = frame.buffer_mut();
        let hub = HubFrame {
            title: TITLE,
            command: COMMAND,
            hints: &hints,
        };
        let body = hub_frame(area, buf, &hub, theme);
        let mut list = self.list.borrow_mut();
        let whole_list = Rect {
            width: body.width.saturating_sub(1),
            ..body
        };
        match &self.mode {
            Mode::NewRag(new) => {
                FilterListView {
                    list: &mut list,
                    theme,
                }
                .render(whole_list, buf);
                draw_form(new, area, buf, theme);
            }
            Mode::Built(dialog) => {
                FilterListView {
                    list: &mut list,
                    theme,
                }
                .render(whole_list, buf);
                DialogView { dialog, theme }.render(area, buf);
            }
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
                    let picked = data.picked(list.selected_key());
                    DetailView {
                        pane: &mut self.detail(picked, data),
                        actions: Some(&ActionList::new(actions(picked, data, self.blocked))),
                        theme,
                    }
                    .render(pane, buf);
                }
            }
        }
    }

    pub(crate) fn hint(&self, width: u16) -> &'static str {
        match &self.mode {
            Mode::NewRag(new) => fit(new.hints(), width),
            Mode::Built(_) => "Enter ok",
            Mode::List => fit(self.list_hints(width), width),
        }
    }

    fn list_hints(&self, width: u16) -> &'static [&'static str] {
        if side_by_side(width) {
            &WIDE_HINTS
        } else if self.fold.detail_open {
            &OPENED_HINTS
        } else {
            &NARROW_HINTS
        }
    }

    /// The Ctrl+S, Esc and Enter keys of the form, and every other key for
    /// its fields.
    fn form_key(&mut self, key: PopupKey) -> PopupOutcome {
        let Mode::NewRag(new) = &mut self.mode else {
            return PopupOutcome::None;
        };
        match key {
            PopupKey::Text(event)
                if event.code == KeyCode::Char('s')
                    && event.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                new.save(self.blocked)
            }
            PopupKey::Esc if new.question.is_some() => {
                new.cancel();
                PopupOutcome::None
            }
            PopupKey::Esc => {
                self.mode = Mode::List;
                PopupOutcome::None
            }
            PopupKey::Enter if new.question.is_some() => {
                new.answer();
                PopupOutcome::None
            }
            _ => {
                new.form.handle(key);
                PopupOutcome::None
            }
        }
    }

    /// The highlighted RAG's file, documents and settings, under the last
    /// result.
    fn detail(&self, picked: Option<Picked>, data: &Data) -> DetailPane {
        let mut pane = match picked {
            None => DetailPane::new("No matches"),
            Some(Picked::Temp) => {
                DetailPane::new(TEMP_TITLE).section(Section::new("About").text(TEMP_ABOUT))
            }
            Some(Picked::Rag(rag)) => rag_detail(rag),
        };
        if picked.is_some_and(|picked| data.is_active(picked)) {
            pane = pane.status(Span::raw(ACTIVE_STATUS));
        }
        pane.set_banner(self.banner.clone());
        pane
    }
}

fn rag_detail(rag: &RagEntry) -> DetailPane {
    let pane = DetailPane::new(rag.name.clone()).subtitle(rag.path.clone());
    match &rag.settings {
        Ok(settings) => {
            let documents = settings.documents.iter().fold(
                Section::new(format!("Documents ({})", settings.files)),
                |section, document| section.text(document.clone()),
            );
            let chunks = format!(
                "{} / overlap {}",
                settings.chunk_size, settings.chunk_overlap
            );
            let reranker = settings.reranker.as_deref().unwrap_or("none");
            pane.section(documents).section(
                Section::new("Settings")
                    .field("chunks", chunks)
                    .field("top k", settings.top_k.to_string())
                    .field("reranker", reranker),
            )
        }
        Err(error) => {
            pane.section(Section::new("Settings").text(format!("Its file can't be read: {error}")))
        }
    }
}

/// The actions on the RAG in use, which only its row offers, then making
/// and attaching a RAG, which every row offers.
fn actions(picked: Option<Picked>, data: &Data, blocked: Option<&'static str>) -> Vec<Action> {
    let leave = |key, label, command: &str| Action {
        command: Some(command.to_string()),
        ..Action::new(key, label)
    };
    let mut actions = Vec::new();
    let active = picked
        .filter(|picked| data.is_active(*picked))
        .and(data.active.as_ref());
    if let Some(active) = active {
        let attached = active.attached.then_some(ATTACHED);
        actions.extend([
            leave("x", "stop using it", ".exit rag"),
            Action {
                disabled: attached.or(blocked).map(str::to_string),
                ..leave("R", "rebuild (re-embeds every document)", REBUILD)
            },
            Action {
                disabled: attached.map(str::to_string),
                ..leave("e", "edit documents", ".edit rag-docs")
            },
            leave("s", "sources of last answer", ".sources rag"),
            leave("i", "info", ".info rag"),
        ]);
    }
    actions.extend([
        Action {
            disabled: blocked.map(str::to_string),
            ..leave("n", "new RAG", FORM_COMMAND)
        },
        leave("a", "attach one", ATTACH),
    ]);
    actions
}

fn temp_row(active: bool) -> ListRow {
    let mark = if active { ACTIVE_MARK } else { "" };
    let command = live_prefix().spell(FORM_COMMAND);
    let cells = [mark, TEMP_LABEL, "", &command];
    ListRow {
        key: TEMP_KEY.to_string(),
        cells: cells
            .into_iter()
            .map(|cell| Span::raw(cell.to_string()))
            .collect(),
        faded: false,
    }
}

fn rag_row(rag: &RagEntry, active: bool) -> ListRow {
    let mark = if active { ACTIVE_MARK } else { "" };
    let (docs, model) = match &rag.settings {
        Ok(settings) => (settings.files.to_string(), settings.embedding_model.clone()),
        Err(_) => (UNREADABLE.to_string(), UNREADABLE.to_string()),
    };
    let cells = [mark.to_string(), rag.name.clone(), docs, model];
    ListRow {
        key: rag.name.clone(),
        cells: cells.into_iter().map(Span::raw).collect(),
        faded: false,
    }
}

/// The first of `hints` that fits `width` whole, else the last.
fn fit(hints: &'static [&'static str], width: u16) -> &'static str {
    hints
        .iter()
        .find(|hint| hint.width() <= usize::from(width))
        .unwrap_or(&hints[hints.len() - 1])
}

/// Each hint row as the entries the frame drops from its end.
fn ladder(hints: &[&'static str]) -> Vec<Vec<&'static str>> {
    hints
        .iter()
        .map(|hint| hint.split("  ").collect())
        .collect()
}

/// The form boxed in the middle of `upper`, as tall as its rows need, on
/// a band of the chrome surface a column wider on each side.
fn draw_form(new: &NewRag, upper: Rect, buf: &mut Buffer, theme: &Theme) {
    let form = &new.form;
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
    let right: Vec<String> = [
        Some(live_prefix().spell(FORM_COMMAND)),
        form.scroll_range(inner),
    ]
    .into_iter()
    .flatten()
    .map(|text| format!(" {text} "))
    .collect();
    let entries = ladder(new.hints());
    let hints: Vec<&[&'static str]> = entries.iter().map(Vec::as_slice).collect();
    let block = Block::bordered()
        .title(Span::styled(format!(" {FORM_TITLE} "), theme.heading))
        .title(Line::styled(right.join("─"), theme.faded).right_aligned())
        .title_bottom(hint_line(&hints, width, theme));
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
    use crate::config::{AppConfig, AppState, CommandPrefix, WorkingMode};
    use crate::events::Origin;
    use crate::hooks::{HookDef, HooksMap, test_sink};
    use crate::prompt::{PromptMemory, ScriptedPrompter};
    use crate::testing::TestConfigDirGuard;
    use crate::tui::events::{Clock, ManualClock};
    use crate::tui::popups::run::{ANOTHER_RUN, RunId, WAIT_FOR_REPLY};
    use crate::tui::popups::{Popup, PopupId};
    use crate::tui::rewind::rewind_barrier;
    use crate::tui::sink::UiMsg;
    use crate::tui::{App, Command, FooterInfo};
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::fs;
    use std::sync::Arc;

    const SIZES: [(u16, u16); 2] = [(120, 36), (80, 24)];
    const WIDE: PopupCx = PopupCx {
        width: 120,
        turn_running: false,
        run_in_flight: false,
    };
    const NARROW: PopupCx = PopupCx { width: 80, ..WIDE };
    const ODD_NAME: &str = "it's \"my\" rag";

    fn app() -> App {
        let config = Arc::new(AppConfig {
            highlight: false,
            save_shell_history: false,
            ..Default::default()
        });
        let footer = FooterInfo {
            model: "openai:gpt-4.1".to_string(),
            ..FooterInfo::default()
        };
        let clock = Arc::new(ManualClock::new()) as Arc<dyn Clock>;
        let mut app = App::new(clock, config, Arc::new(PromptMemory::default()), footer).unwrap();
        app.set_no_color(true);
        app.control = Some(Arc::new(RequestContext::new(
            Arc::new(AppState::test_default()),
            WorkingMode::Repl,
        )));
        app
    }

    fn rag(name: &str, files: usize, model: &str, documents: &[&str]) -> RagEntry {
        RagEntry {
            name: name.to_string(),
            path: format!("~/.config/coyote/rags/{name}.yaml"),
            settings: Ok(Settings {
                embedding_model: model.to_string(),
                chunk_size: 1500,
                chunk_overlap: 75,
                top_k: 4,
                reranker: None,
                documents: documents.iter().map(ToString::to_string).collect(),
                files,
            }),
        }
    }

    /// Three RAGs, `project-docs` in use.
    fn data() -> Data {
        Data {
            rags: vec![
                rag(
                    "project-docs",
                    12,
                    "openai:text-embedding-3-small",
                    &["docs/**/*.md", "README.md", "https://example.com/guide"],
                ),
                rag(
                    "api-reference",
                    48,
                    "openai:text-embedding-3-small",
                    &["api/"],
                ),
                rag("handbook", 6, "local:nomic-embed-text", &["handbook/"]),
            ],
            active: Some(Active {
                name: Some("project-docs".to_string()),
                attached: false,
            }),
            presets: Presets {
                embedding_model: Some("openai:text-embedding-3-small".to_string()),
                chunk_size: Some(1500),
                chunk_overlap: None,
            },
        }
    }

    fn loaded(data: Data) -> State {
        let mut state = State::new(OpenOpts { filter: None });
        state.set_data(data);
        state
    }

    /// `data` with the RAG in use highlighted.
    fn on_active(data: Data) -> State {
        let mut state = loaded(data);
        state.on_key(PopupKey::Down, &WIDE);
        state
    }

    fn type_text(state: &mut State, text: &str) {
        for c in text.chars() {
            state.on_key(PopupKey::Text(KeyEvent::from(KeyCode::Char(c))), &WIDE);
        }
    }

    fn ctrl_s() -> PopupKey {
        PopupKey::Text(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL))
    }

    /// The new-RAG form with `name` typed.
    fn form_with(name: &str) -> State {
        let mut state = loaded(data());
        assert!(matches!(
            state.on_key(PopupKey::Act('n'), &WIDE),
            PopupOutcome::None
        ));
        type_text(&mut state, name);
        state
    }

    /// The form with the build of `meeting-notes` running.
    fn building() -> State {
        let mut state = form_with("meeting-notes");
        assert!(matches!(
            state.on_key(ctrl_s(), &WIDE),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
        state
    }

    fn new_rag(state: &State) -> &NewRag {
        match &state.mode {
            Mode::NewRag(new) => new,
            _ => panic!("the form is not open"),
        }
    }

    fn request(action: PromptAction, question: &str) -> Box<PromptRequest> {
        Box::new(PromptRequest::new(action, question, Origin::detached()))
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
        app.handle_key(KeyEvent::new(code, modifiers))
    }

    fn type_keys(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    /// Asks `req` as running action `run` would, handing back where the
    /// answer arrives.
    fn ask(app: &mut App, run: RunId, req: Box<PromptRequest>) -> mpsc::Receiver<PromptAnswer> {
        let (reply, answers) = mpsc::channel();
        app.handle_msg(UiMsg::PopupPrompt { run, req, reply });
        answers
    }

    fn app_screen(app: &mut App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        terminal.backend().to_string()
    }

    fn draw(state: &State, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| state.render(frame, frame.area(), &Theme::fallback(true)))
            .unwrap();
        terminal.backend().to_string()
    }

    /// Snapshots the pop-up at each size, checking its frame shows its hint
    /// for that width whole.
    fn assert_screens(state: &mut State, name: &str) {
        for (width, height) in SIZES {
            state.on_context(&PopupCx { width, ..WIDE });
            let screen = draw(state, width, height);
            let hint = state.hint(width);
            assert!(screen.contains(&format!(" {hint} ")), "{screen}");
            insta::assert_snapshot!(format!("{name}_{width}x{height}"), screen);
        }
    }

    fn left(outcome: PopupOutcome) -> String {
        match outcome {
            PopupOutcome::Leave(line) => line,
            _ => panic!("the key did not leave with a line"),
        }
    }

    fn result(output: &str, error: Option<&str>) -> RunResult {
        RunResult {
            output: output.to_string(),
            error: error.map(str::to_string),
            cancelled: false,
        }
    }

    #[test]
    fn a_bare_rag_command_opens_the_popup_and_enter_starts_a_temporary_rag() {
        let mut app = app();
        app.set_composer_text(".rag");
        assert!(
            app.handle_key(KeyEvent::from(KeyCode::Enter)).is_none(),
            "the bare line reached the REPL"
        );
        assert_eq!(app.top_popup(), Some(PopupId::Rags));
        match app.open_popup_mut(PopupId::Rags) {
            Some(Popup::Rags(state)) => state.set_data(data()),
            _ => panic!("the RAGs pop-up is not open"),
        }
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        assert_eq!(
            app.handle_key(KeyEvent::from(KeyCode::Enter)),
            Some(Command::RunLine(".rag".to_string()))
        );
    }

    /// Under the slash prefix Enter still runs the RAG's line as a `.`
    /// command.
    #[test]
    fn enter_runs_the_rag_as_a_dot_command_under_the_slash_prefix() {
        let mut app = app();
        app.config = Arc::new(AppConfig {
            command_prefix: CommandPrefix::Slash,
            ..AppConfig::clone(&app.config)
        });
        app.open_popup(PopupId::Rags, None);
        match app.open_popup_mut(PopupId::Rags) {
            Some(Popup::Rags(state)) => state.set_data(data()),
            _ => panic!("the RAGs pop-up is not open"),
        }
        app_screen(&mut app, 120, 36);
        app.handle_key(KeyEvent::from(KeyCode::Down));
        assert_eq!(
            app.handle_key(KeyEvent::from(KeyCode::Enter)),
            Some(Command::RunLine(".rag project-docs".to_string()))
        );
        assert!(app.overlay.is_none());
    }

    #[test]
    fn the_rags_build_asks_its_inputs_in_its_form_through_the_app() {
        let mut app = app();
        app.open_popup(PopupId::Rags, None);
        match app.open_popup_mut(PopupId::Rags) {
            Some(Popup::Rags(state)) => state.set_data(data()),
            _ => panic!("the RAGs pop-up is not open"),
        }
        press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
        type_keys(&mut app, "meeting-notes");
        let run = match press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL) {
            Some(Command::RunPopup(run)) if matches!(run.job, PopupJob::Call(_)) => run.id,
            _ => panic!("Ctrl+S did not start the build"),
        };
        app.begin_popup_run();

        let answers = ask(
            &mut app,
            run,
            request(PromptAction::Input, "Add documents:"),
        );
        assert!(app.popup_question.is_none());
        assert!(app.prompts.is_empty());
        type_keys(&mut app, "notes/");
        let screen = app_screen(&mut app, 120, 36);
        assert!(screen.contains("Add documents:"), "{screen}");
        assert!(screen.contains("notes/"), "{screen}");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("notes/".to_string()))
        );

        let mut driver = request(PromptAction::Select, "RAG storage driver:");
        driver.options = vec!["yaml".to_string(), "sqlite".to_string()];
        let answers = ask(&mut app, run, driver);
        assert!(app.popup_question.is_some());
        assert!(app.prompts.is_empty());
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Selected("yaml".to_string()))
        );
    }

    #[test]
    fn rags_snapshots() {
        let mut state = on_active(data());
        assert_screens(&mut state, "rags");
        let screen = draw(&state, 120, 36);
        let footer = "3 RAGs · 'project-docs' active"; // debris-exempt: the dot is the footer's separator
        assert!(screen.contains(footer), "{screen}");
        assert!(screen.contains("● project-docs"), "{screen}"); // debris-exempt: the dot marks the RAG in use
    }

    #[test]
    fn rags_new_snapshots() {
        let mut state = form_with("meeting-notes");
        assert_eq!(state.pane(), PopupPane::Form);
        assert_screens(&mut state, "rags_new");
        let screen = draw(&state, 120, 36);
        for shown in ["New RAG", "meeting-notes", FROM_CONFIG, "can cost"] {
            assert!(screen.contains(shown), "{screen}");
        }
        assert!(!screen.contains(CHUNK_OVERLAP), "{screen}");
    }

    /// The pop-up opens on the temporary RAG, whose Enter and `c` carry a
    /// bare `.rag`; a RAG's carry its name as typed, since `.rag` takes the
    /// rest of its line.
    #[test]
    fn enter_and_c_carry_the_rag_line() {
        let mut state = loaded(data());
        assert_eq!(left(state.on_key(PopupKey::Enter, &WIDE)), ".rag");
        assert!(matches!(
            state.on_key(PopupKey::Act('c'), &WIDE),
            PopupOutcome::ToComposer(line) if line == ".rag"
        ));

        let mut odd = data();
        odd.rags.insert(0, rag(ODD_NAME, 1, "m", &[]));
        let mut state = on_active(odd);
        assert_eq!(
            left(state.on_key(PopupKey::Enter, &WIDE)),
            format!(".rag {ODD_NAME}")
        );
        assert!(matches!(
            state.on_key(PopupKey::Act('c'), &WIDE),
            PopupOutcome::ToComposer(line) if line == format!(".rag {ODD_NAME}")
        ));
    }

    /// Each action's job: the RAG in use's lines leave, except rebuild,
    /// which runs its fixed line in the pop-up; `n` opens the form and `a`
    /// puts the attach line in the composer for the name.
    #[test]
    fn every_action_has_its_job() {
        for (key, line) in [
            ('x', ".exit rag"),
            ('e', ".edit rag-docs"),
            ('s', ".sources rag"),
            ('i', ".info rag"),
        ] {
            let mut state = on_active(data());
            assert_eq!(left(state.on_key(PopupKey::Act(key), &WIDE)), line);
        }

        let mut state = on_active(data());
        match state.on_key(PopupKey::Act('R'), &WIDE) {
            PopupOutcome::Run(PopupJob::Line(line)) => {
                assert_eq!(line, REBUILD);
                assert_eq!(rewind_barrier(&line, CommandPrefix::Dot, &[], true), None);
            }
            _ => panic!("rebuild did not run its line"),
        }

        let mut state = on_active(data());
        assert!(matches!(
            state.on_key(PopupKey::Act('a'), &WIDE),
            PopupOutcome::ToComposer(line) if line == ".rag attach "
        ));

        let mut state = on_active(data());
        assert!(matches!(
            state.on_key(PopupKey::Act('n'), &WIDE),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::Form);
    }

    /// Only the RAG in use offers its actions; every row offers new and
    /// attach.
    #[test]
    fn only_the_rag_in_use_offers_its_actions() {
        let data = data();
        let keys = |picked| -> Vec<&str> {
            actions(picked, &data, None)
                .iter()
                .map(|action| action.key)
                .collect()
        };
        assert_eq!(
            keys(data.picked(Some("project-docs"))),
            ["x", "R", "e", "s", "i", "n", "a"]
        );
        assert_eq!(keys(data.picked(Some("handbook"))), ["n", "a"]);
        assert_eq!(keys(data.picked(Some(TEMP_KEY))), ["n", "a"]);

        let temp = Data {
            active: Some(Active {
                name: None,
                attached: false,
            }),
            ..Data::default()
        };
        let keys: Vec<&str> = actions(temp.picked(Some(TEMP_KEY)), &temp, None)
            .iter()
            .map(|action| action.key)
            .collect();
        assert_eq!(keys, ["x", "R", "e", "s", "i", "n", "a"]);
    }

    /// An attached RAG can't be rebuilt or have its documents edited.
    #[test]
    fn an_attached_rag_disables_rebuild_and_edit() {
        let mut attached = data();
        attached.active = Some(Active {
            name: Some("project-docs".to_string()),
            attached: true,
        });
        let mut state = on_active(attached);
        for key in ['R', 'e'] {
            assert!(matches!(
                state.on_key(PopupKey::Act(key), &WIDE),
                PopupOutcome::None
            ));
        }
        let data = state.data.as_deref().unwrap();
        let disabled: Vec<(&str, String)> = actions(data.picked(Some("project-docs")), data, None)
            .into_iter()
            .filter_map(|action| Some((action.key, action.disabled?)))
            .collect();
        assert_eq!(
            disabled,
            [("R", ATTACHED.to_string()), ("e", ATTACHED.to_string())]
        );
    }

    /// The Stay actions take their reason from the context as `on_context`
    /// hands it, with no key pressed, and fire nothing while it holds.
    #[test]
    fn the_stay_actions_follow_the_context() {
        let mut state = on_active(data());
        for (cx, reason) in [
            (
                PopupCx {
                    turn_running: true,
                    ..WIDE
                },
                Some(WAIT_FOR_REPLY),
            ),
            (
                PopupCx {
                    run_in_flight: true,
                    ..WIDE
                },
                Some(ANOTHER_RUN),
            ),
            (WIDE, None),
        ] {
            state.on_context(&cx);
            let screen = draw(&state, 120, 36);
            let shown = match reason {
                Some(reason) => format!("new RAG: {reason}"),
                None => "new RAG (.rag)".to_string(),
            };
            assert!(screen.contains(&shown), "{screen}");
            let data = state.data.as_deref().unwrap();
            let disabled: Vec<(&str, Option<String>)> =
                actions(data.picked(Some("project-docs")), data, state.blocked)
                    .into_iter()
                    .filter(|action| matches!(action.key, "R" | "n"))
                    .map(|action| (action.key, action.disabled))
                    .collect();
            let reason = reason.map(str::to_string);
            assert_eq!(disabled, [("R", reason.clone()), ("n", reason.clone())]);
            if reason.is_some() {
                for key in ['R', 'n'] {
                    assert!(matches!(
                        state.on_key(PopupKey::Act(key), &WIDE),
                        PopupOutcome::None
                    ));
                    assert_eq!(state.pane(), PopupPane::List);
                }
            }
        }
    }

    #[test]
    fn a_result_shows_in_the_detail_and_goes_with_the_next_key() {
        let mut state = on_active(data());
        state.on_key(PopupKey::Down, &NARROW);
        state.on_result(result("", Some("No RAG")));
        assert_eq!(state.pane(), PopupPane::Detail);
        assert!(draw(&state, 80, 24).contains("No RAG"));
        state.on_key(PopupKey::Left, &NARROW);
        assert!(state.banner.is_none());
    }

    #[test]
    fn the_form_wants_a_free_name() {
        let mut state = form_with("");
        assert!(matches!(state.on_key(ctrl_s(), &WIDE), PopupOutcome::None));
        assert!(draw(&state, 120, 36).contains("Required."));

        for (name, error) in [
            ("handbook", "'handbook' already exists."),
            ("temp", "'temp' is the temporary RAG's name."),
            ("a/b", "A name can't hold '/' or '\\'."),
            ("attach", "A name can't start with 'attach'."),
            ("attach docs", "A name can't start with 'attach'."),
        ] {
            let mut state = form_with(name);
            assert!(matches!(state.on_key(ctrl_s(), &WIDE), PopupOutcome::None));
            assert!(draw(&state, 120, 36).contains(error), "{name}");
            assert!(!new_rag(&state).running);
        }
    }

    /// A name with a space and a quote reaches the build whole, as a call
    /// rather than a `.rag` line, and is locked while it runs.
    #[test]
    fn ctrl_s_builds_the_rag_as_a_call() {
        let mut state = form_with(&format!(" {ODD_NAME} "));
        assert!(matches!(
            state.on_key(ctrl_s(), &WIDE),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
        let new = new_rag(&state);
        assert!(new.running);
        assert_eq!(new.name, ODD_NAME);
        assert_eq!(
            new.form.value(NAME),
            Some(Value::Text(ODD_NAME.to_string()))
        );
        type_text(&mut state, "x");
        assert_eq!(new_rag(&state).name, ODD_NAME);
    }

    /// The build job and the rebuild line both fire the `rag.sync.*`
    /// hooks: the job builds through the wizard, answered here, and the
    /// line runs through the REPL's own dispatch.
    #[test]
    #[serial]
    fn the_build_and_the_rebuild_fire_the_sync_hooks() {
        let guard = TestConfigDirGuard::new("rags-popup-sync-hooks");
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let _sink = test_sink::install();
        test_sink::drain();
        let marker = "rags-popup-sync-q7m";
        let mut hooks = HooksMap::default();
        for event in ["started", "completed", "failed"] {
            hooks.insert(
                format!("rag.sync.{event}"),
                vec![HookDef {
                    name: format!("{marker}-{event}"),
                    command: "true".to_string(),
                }],
            );
        }
        let mut client = crate::client::ClientConfig::default();
        if let crate::client::ClientConfig::OpenAIConfig(config) = &mut client {
            config.name = Some("test-seeded".to_string());
            let mut embedder = crate::client::ModelData::new("test-embedder");
            embedder.model_type = "embedding".to_string();
            config.models = vec![embedder];
        }
        let mut app_state = AppState::test_default();
        app_state.config = Arc::new(AppConfig {
            clients: vec![client],
            hooks,
            rag_embedding_model: Some("test-seeded:test-embedder".to_string()),
            rag_chunk_size: Some(1000),
            rag_chunk_overlap: Some(100),
            ..Default::default()
        });
        let mut ctx = RequestContext::new(Arc::new(app_state), WorkingMode::Repl);
        // Empty, so the sync embeds nothing and needs no network.
        let doc = guard.path.join("notes.md");
        fs::write(&doc, "").unwrap();
        let mut answers = Vec::new();
        if cfg!(not(target_env = "musl")) {
            let yaml_row = "yaml:   portable, in-memory HNSW; usable from several Coyote processes at once (default)";
            answers.push(PromptAnswer::Selected(yaml_row.to_string()));
        }
        answers.push(PromptAnswer::Text(doc.display().to_string()));
        ctx.prompter = Arc::new(ScriptedPrompter::new(answers));
        let fired = || -> Vec<String> {
            test_sink::drain()
                .into_iter()
                .map(|capture| capture.hook_name)
                .filter(|hook| hook.starts_with(marker))
                .collect()
        };
        let synced = [format!("{marker}-started"), format!("{marker}-completed")];

        let mut state = form_with("meeting-notes");
        let PopupOutcome::Run(PopupJob::Call(build)) = state.on_key(ctrl_s(), &WIDE) else {
            panic!("Ctrl+S did not start the build");
        };
        run_with_headroom(async {
            build(&mut ctx).await.unwrap();
            assert_eq!(fired(), synced);
            assert!(ctx.rag.is_some());

            Box::pin(crate::repl::run_repl_command(
                &mut ctx,
                create_abort_signal(),
                REBUILD,
            ))
            .await
            .unwrap();
            assert_eq!(fired(), synced);
        });
    }

    /// Drives `f` on threads with room for its poll frames: the build and
    /// the REPL dispatch poll deep in debug builds, and a test thread's
    /// default stack, smallest on Windows, overflows.
    fn run_with_headroom<F: Future + Send>(f: F) -> F::Output
    where
        F::Output: Send,
    {
        const STACK: usize = 8 * 1024 * 1024;
        std::thread::scope(|scope| {
            std::thread::Builder::new()
                .stack_size(STACK)
                .spawn_scoped(scope, || {
                    tokio::runtime::Builder::new_multi_thread()
                        .worker_threads(1)
                        .thread_stack_size(STACK)
                        .enable_all()
                        .build()
                        .unwrap()
                        .block_on(f)
                })
                .unwrap()
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
        })
    }

    #[test]
    fn ctrl_s_while_the_context_is_away_says_why() {
        let mut state = form_with("meeting-notes");
        state.on_context(&PopupCx {
            turn_running: true,
            ..WIDE
        });
        assert!(matches!(state.on_key(ctrl_s(), &WIDE), PopupOutcome::None));
        assert!(!new_rag(&state).running);
        assert!(draw(&state, 120, 36).contains(WAIT_FOR_REPLY));
    }

    /// The build's inputs become the form's next field, answered with
    /// Enter, the default when left empty; a select is handed back, as is
    /// a question before the build runs.
    #[test]
    fn the_builds_inputs_are_asked_in_the_form() {
        let (reply, _answers) = mpsc::channel();
        let mut idle = form_with("meeting-notes");
        assert!(
            idle.take_question(request(PromptAction::Input, "Add documents:"), reply)
                .is_err()
        );

        let mut state = building();
        let (reply, _answers) = mpsc::channel();
        assert!(
            state
                .take_question(request(PromptAction::Select, "RAG storage driver:"), reply)
                .is_err()
        );

        let (reply, answers) = mpsc::channel();
        let mut req = request(PromptAction::Input, "Set chunk overlay:");
        req.default = Some(serde_json::json!("75"));
        assert!(state.take_question(req, reply).is_ok());
        assert_eq!(state.hint(120), ANSWER_HINTS[0]);
        let (second, _answers) = mpsc::channel();
        assert!(
            state
                .take_question(request(PromptAction::Input, "Second"), second)
                .is_err()
        );
        state.on_key(PopupKey::Enter, &WIDE);
        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Text("75".to_string())));

        let (reply, answers) = mpsc::channel();
        assert!(
            state
                .take_question(request(PromptAction::Input, "Add documents:"), reply)
                .is_ok()
        );
        type_text(&mut state, "~/notes/**/*.md");
        state.on_key(PopupKey::Enter, &WIDE);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("~/notes/**/*.md".to_string()))
        );
        let screen = draw(&state, 120, 36);
        assert!(screen.contains("Set chunk overlay:"), "{screen}");
        assert!(screen.contains("~/notes/**/*.md"), "{screen}");
    }

    /// The answered mask is a fixed width, so it hides the length too.
    #[test]
    fn a_password_the_build_asks_is_masked_in_the_form() {
        let mut state = building();
        let (reply, answers) = mpsc::channel();
        assert!(
            state
                .take_question(request(PromptAction::Password, "Enter the API key:"), reply)
                .is_ok()
        );
        assert!(matches!(
            new_rag(&state).form.value("Enter the API key:"),
            Some(Value::Secret(_))
        ));

        type_text(&mut state, "pw-42");
        let screen = draw(&state, 120, 36);
        assert!(screen.contains("*****"), "{screen}");
        assert!(!screen.contains("pw-42"), "{screen}");

        state.on_key(PopupKey::Enter, &WIDE);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text("pw-42".to_string()))
        );
        let screen = draw(&state, 120, 36);
        assert!(screen.contains(MASK), "{screen}");
        assert!(!screen.contains("pw-42"), "{screen}");
    }

    #[test]
    fn esc_cancels_a_question_then_goes_back_to_the_list() {
        let mut state = building();
        let (reply, answers) = mpsc::channel();
        assert!(
            state
                .take_question(request(PromptAction::Input, "Add documents:"), reply)
                .is_ok()
        );
        assert!(matches!(
            state.on_key(PopupKey::Esc, &WIDE),
            PopupOutcome::None
        ));
        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Cancelled));
        assert_eq!(state.pane(), PopupPane::Form);
        assert!(matches!(
            state.on_key(PopupKey::Esc, &WIDE),
            PopupOutcome::None
        ));
        assert_eq!(state.pane(), PopupPane::List);
    }

    /// A failure stays in the form under its error, the name free to fix.
    #[test]
    fn a_failed_build_stays_in_the_form() {
        let mut state = building();
        state.on_result(result("", Some("No available embedding model")));
        let new = new_rag(&state);
        assert!(!new.running);
        assert_eq!(state.hint(120), FORM_HINTS[0]);
        assert!(draw(&state, 120, 36).contains("No available embedding model"));
    }

    /// A build that worked says the RAG is in use, over what it printed,
    /// and Enter closes the pop-up.
    #[test]
    fn a_built_rag_is_active_and_enter_closes() {
        let mut state = building();
        state.on_result(result("Saved RAG to '/x/meeting-notes.yaml'.\n", None));
        assert_eq!(state.pane(), PopupPane::Dialog);
        let screen = draw(&state, 120, 36);
        assert!(screen.contains("'meeting-notes' is active."), "{screen}");
        assert!(screen.contains("Saved RAG to"), "{screen}");
        state.set_data(data());
        assert_eq!(state.pane(), PopupPane::Dialog);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &WIDE),
            PopupOutcome::Close
        ));
    }

    #[test]
    fn the_hint_narrows_with_the_screen() {
        let state = loaded(data());
        assert_eq!(state.hint(120), WIDE_HINTS[0]);
        assert_eq!(state.hint(80), NARROW_HINTS[0]);
        assert_eq!(state.hint(40), NARROW_HINTS[1]);
        let form = form_with("x");
        assert_eq!(form.hint(80), FORM_HINTS[0]);
        assert_eq!(form.hint(40), FORM_HINTS[1]);
        assert_eq!(form.hint(30), FORM_HINTS[2]);
    }

    #[test]
    fn the_footer_names_the_temporary_rag_in_use() {
        let mut temp = data();
        temp.active = Some(Active {
            name: None,
            attached: false,
        });
        let state = loaded(temp);
        let screen = draw(&state, 120, 36);
        assert!(screen.contains("3 RAGs · temporary RAG active"), "{screen}"); // debris-exempt: the dot is the footer's separator
        assert!(screen.contains("● + Start a temp"), "{screen}"); // debris-exempt: the dot marks the RAG in use
    }
}
