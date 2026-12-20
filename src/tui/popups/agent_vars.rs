//! The form that sets an agent's variables for a new session, and the
//! read-only view of the variables a saved session resumes with, both
//! opened over the agents pop-up.

use super::agents::{StartTarget, start_line, unstartable};
use super::kit::dialog::{Dialog, DialogView};
use super::kit::form::{Field, FormState, FormView, Value};
use super::kit::frame::{HintLadder, hint_line};
use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::config::{
    Agent, AgentVariable, AgentVariables, RequestContext, SessionSummary, list_agents, live_prefix,
    read_session_summary, saved_session_files, try_load_agent_variables,
};
use crate::tui::help::MARGIN;
use crate::tui::keys::PopupPane;
use crate::tui::notices::{age, cut};
use crate::tui::theme::Theme;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Widget};
use std::time::SystemTime;

const FORM_WIDTH: u16 = 76;
/// The borders and a blank inside each of them.
const FORM_CHROME: u16 = 4;
const SESSION_NAME: &str = "Session name";
const SESSION: &str = "Session";
const VARIABLES: &str = "Variables";
const MORE: &str = "…"; // debris-exempt: the ellipsis says the line goes on
const NOT_CARRIED: &str = "A value here can't hold both kinds of quote or a line break.";
const START_HINTS: HintLadder = &[
    &["Tab next", "Shift+Tab back", "Ctrl+S start", "Esc back"],
    &["Tab next", "Ctrl+S start", "Esc back"],
    &["Ctrl+S start", "Esc back"],
];
const RESUME_HINTS: HintLadder = &[&["Enter resume", "Esc back"]];
const UNAVAILABLE_HINTS: HintLadder = &[&["Esc back"]];

#[derive(Debug, Default)]
pub(crate) struct Data {
    /// `None` when the chosen agent is not installed.
    agent: Option<AgentEntry>,
}

#[derive(Debug)]
struct AgentEntry {
    /// The error when the agent's definition file does not read.
    variables: Result<Vec<AgentVariable>, String>,
    /// The saved session to resume, `None` when none is chosen or the
    /// chosen one is not saved.
    session: Option<SavedSession>,
}

#[derive(Debug)]
struct SavedSession {
    name: String,
    /// How long ago it was saved, `None` when that can't be read.
    age: Option<String>,
    /// `None` when the session file can't be read or parsed.
    contents: Option<SessionSummary>,
}

impl SavedSession {
    fn note(&self) -> String {
        let messages = self
            .contents
            .as_ref()
            .map(|contents| match contents.messages {
                1 => "1 message".to_string(),
                count => format!("{count} messages"),
            });
        let parts = [
            Some(self.name.as_str()),
            self.age.as_deref(),
            messages.as_deref(),
        ];
        let note: Vec<&str> = parts.into_iter().flatten().collect();
        note.join(" · ") // debris-exempt: the dot is the note's separator
    }
}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

/// The variables of the agent `filter` names, as `StartTarget::to_filter`
/// writes it, and the saved session it names, if any. No other agent and
/// no other session file is read.
pub(crate) async fn load(_ctx: &RequestContext, filter: Option<&str>) -> anyhow::Result<Data> {
    let Some(target) = filter.and_then(StartTarget::from_filter) else {
        return Ok(Data::default());
    };
    let agent = tokio::task::spawn_blocking(move || agent_entry(&target)).await?;
    Ok(Data { agent })
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// `target`'s agent, `None` when `.agent` would not find it installed.
fn agent_entry(target: &StartTarget) -> Option<AgentEntry> {
    let agent = &target.agent;
    if !list_agents().contains(agent) {
        return None;
    }
    Some(AgentEntry {
        variables: try_load_agent_variables(agent).map_err(|error| format!("{error:#}")),
        session: target
            .session
            .as_deref()
            .and_then(|session| saved_session(agent, session)),
    })
}

/// Agent `agent`'s saved session `session`, found as `.agent` finds it,
/// with its file read for the resume view.
fn saved_session(agent: &str, session: &str) -> Option<SavedSession> {
    let file = saved_session_files(agent)
        .into_iter()
        .find(|file| file.name == session)?;
    let now = SystemTime::now();
    Some(SavedSession {
        age: file.modified.map(|modified| {
            let secs = now.duration_since(modified).unwrap_or_default().as_secs();
            age(i64::try_from(secs).unwrap_or(i64::MAX), 0)
        }),
        contents: read_session_summary(&file.path),
        name: file.name,
    })
}

pub(crate) struct State {
    target: Option<StartTarget>,
    mode: Mode,
}

enum Mode {
    Loading,
    Start(Box<StartForm>),
    Resume(Box<ResumeView>),
    /// The agent or the session can't be shown, and why.
    Unavailable(Box<Dialog>),
}

/// A new session's name and the agent's variables, each filled with its
/// default.
struct StartForm {
    agent: String,
    variables: Vec<AgentVariable>,
    form: FormState,
}

/// A saved session's variables, which resuming it keeps as they are.
struct ResumeView {
    agent: String,
    session: String,
    form: FormState,
    /// `None` when the `.agent` line can't carry the names.
    line: Option<String>,
}

impl State {
    pub(crate) fn new(opts: OpenOpts) -> Self {
        Self {
            target: opts.filter.as_deref().and_then(StartTarget::from_filter),
            mode: Mode::Loading,
        }
    }

    /// The filter the load reads the chosen agent and session from.
    pub(crate) fn load_filter(&self) -> Option<String> {
        self.target.as_ref().map(StartTarget::to_filter)
    }

    /// Only the first load builds the view, so a later one keeps what the
    /// form holds.
    pub(crate) fn set_data(&mut self, data: Data) {
        if matches!(self.mode, Mode::Loading) {
            self.mode = mode(self.target.as_ref(), data);
        }
    }

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    /// Esc goes back to the agents pop-up. The form starts the agent on
    /// Ctrl+S and the resume view resumes the session on Enter, each by
    /// leaving with its `.agent` line; other keys scroll the resume view.
    pub(crate) fn on_key(&mut self, key: PopupKey, _cx: &PopupCx) -> PopupOutcome {
        match &mut self.mode {
            _ if key == PopupKey::Esc => PopupOutcome::Close,
            Mode::Loading | Mode::Unavailable(_) => PopupOutcome::None,
            Mode::Start(start) => start.on_key(key),
            Mode::Resume(resume) if key == PopupKey::Enter => resume
                .line
                .clone()
                .map_or(PopupOutcome::None, PopupOutcome::Leave),
            Mode::Resume(resume) => {
                resume.form.handle(key);
                PopupOutcome::None
            }
        }
    }

    /// This pop-up runs nothing itself, so no result comes back to it.
    pub(crate) fn on_result(&mut self, _result: RunResult) {}

    pub(crate) fn pane(&self) -> PopupPane {
        match self.mode {
            Mode::Loading => PopupPane::List,
            Mode::Start(_) => PopupPane::Form,
            Mode::Resume(_) | Mode::Unavailable(_) => PopupPane::Dialog,
        }
    }

    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        match &self.mode {
            Mode::Loading => super::draw_loading_strip(frame, area, theme),
            Mode::Start(start) => {
                let boxed = Boxed {
                    title: format!("Start {}: new session", start.agent),
                    command: live_prefix().spell(&format!(".agent {} {MORE}", start.agent)),
                    hints: START_HINTS,
                };
                draw_form(&start.form, &boxed, area, frame.buffer_mut(), theme);
            }
            Mode::Resume(resume) => {
                let boxed = Boxed {
                    title: format!("Resume {}: {}", resume.agent, resume.session),
                    command: resume.line.as_deref().map_or_else(
                        || live_prefix().spell(&format!(".agent {}", resume.agent)),
                        |line| live_prefix().spell(line),
                    ),
                    hints: RESUME_HINTS,
                };
                draw_form(&resume.form, &boxed, area, frame.buffer_mut(), theme);
            }
            Mode::Unavailable(dialog) => {
                DialogView { dialog, theme }.render(area, frame.buffer_mut());
            }
        }
    }

    pub(crate) fn hint(&self, _width: u16) -> &'static str {
        match self.mode {
            Mode::Loading => super::CLOSE_HINT,
            Mode::Start(_) => "Ctrl+S start  Esc back",
            Mode::Resume(_) => "Enter resume  Esc back",
            Mode::Unavailable(_) => "Esc back",
        }
    }
}

/// The view `target` asks for out of `data`: the resume view for a saved
/// session, else the form for a new one.
fn mode(target: Option<&StartTarget>, data: Data) -> Mode {
    let Some(target) = target else {
        return unavailable("Start an agent", "No agent was chosen.".to_string());
    };
    let agent = &target.agent;
    let Some(entry) = data.agent else {
        return unavailable(
            &format!("Start {agent}"),
            format!("Agent '{agent}' is not installed."),
        );
    };
    match &target.session {
        Some(session) => match entry.session {
            Some(saved) => Mode::Resume(Box::new(ResumeView::new(agent, saved))),
            None => unavailable(
                &format!("Resume {agent}: {session}"),
                format!("Agent '{agent}' has no saved session '{session}'."),
            ),
        },
        None => match entry.variables {
            Ok(variables) => Mode::Start(Box::new(StartForm::new(agent, variables))),
            Err(error) => unavailable(
                &format!("Start {agent}"),
                format!("The definition of agent '{agent}' can't be read: {error}"),
            ),
        },
    }
}

fn unavailable(title: &str, reason: String) -> Mode {
    Mode::Unavailable(Box::new(Dialog::new(
        title,
        vec![reason],
        Vec::new(),
        UNAVAILABLE_HINTS,
    )))
}

impl StartForm {
    fn new(agent: &str, variables: Vec<AgentVariable>) -> Self {
        let mut fields = vec![
            Field::text(SESSION_NAME, "").placeholder("(none: don't save)"),
            Field::section(VARIABLES),
        ];
        fields.extend(variables.iter().map(variable_field));
        Self {
            agent: agent.to_string(),
            variables,
            form: FormState::new(fields),
        }
    }

    fn on_key(&mut self, key: PopupKey) -> PopupOutcome {
        match key {
            PopupKey::Text(event)
                if event.code == KeyCode::Char('s')
                    && event.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.save()
            }
            _ => {
                self.form.handle(key);
                PopupOutcome::None
            }
        }
    }

    fn text(&self, label: &str) -> String {
        match self.form.value(label) {
            Some(Value::Text(text)) => text,
            _ => String::new(),
        }
    }

    /// Leaves with the `.agent` line for what the form holds. A blank
    /// field gives no value, so `.agent` takes the variable's default, as
    /// it does for a value left at its default. A required variable left
    /// empty takes the focus, and a value the line can't carry is marked.
    fn save(&mut self) -> PopupOutcome {
        let typed: Vec<(&AgentVariable, String)> = self
            .variables
            .iter()
            .map(|variable| (variable, self.text(&variable.name)))
            .collect();
        let provided: AgentVariables = typed
            .iter()
            .filter(|(_, value)| !value.is_empty())
            .map(|(variable, value)| (variable.name.clone(), value.clone()))
            .collect();
        let unset = Agent::required_unset(&self.variables, Some(&provided));
        if !unset.is_empty() {
            self.form.submit();
            for variable in &unset {
                self.form
                    .set_error(&variable.name, Some(required_error(variable)));
            }
            self.form.set_banner(Some(unset_banner(&unset)));
            return PopupOutcome::None;
        }
        let pairs: Vec<(&str, &str)> = typed
            .iter()
            .filter(|(variable, value)| {
                !value.is_empty() && variable.default.as_deref() != Some(value.as_str())
            })
            .map(|(variable, value)| (variable.name.as_str(), value.as_str()))
            .collect();
        let session = self.text(SESSION_NAME);
        let session = Some(session.trim()).filter(|session| !session.is_empty());
        if let Some(line) = start_line(&self.agent, session, &pairs) {
            return PopupOutcome::Leave(line);
        }
        let banner = if start_line(&self.agent, None, &[]).is_none() {
            unstartable(&self.agent, None)
        } else {
            format!(
                "'{}' can't carry the values marked below.",
                live_prefix().spell(".agent")
            )
        };
        if let Some(session) = session
            && start_line(&self.agent, Some(session), &[]).is_none()
        {
            let error = "A session name here can't hold '=', both kinds of quote or a line break.";
            self.form.set_error(SESSION_NAME, Some(error.to_string()));
        }
        for (name, value) in &pairs {
            if start_line(&self.agent, None, &[(name, value)]).is_none() {
                self.form.set_error(name, Some(NOT_CARRIED.to_string()));
            }
        }
        self.form.set_banner(Some(banner));
        PopupOutcome::None
    }
}

/// A variable's field, filled with its default; one without a default is
/// required.
fn variable_field(variable: &AgentVariable) -> Field {
    let description = variable.description.trim();
    match variable.default.as_deref() {
        None => Field::text(&variable.name, "").required(),
        Some("") if description.is_empty() => Field::text(&variable.name, "")
            .placeholder("(blank)")
            .help("Optional."),
        Some("") => Field::text(&variable.name, "")
            .placeholder("(blank)")
            .help(&format!("Optional. {description}")),
        Some(default) => Field::text(&variable.name, default).help(&format!("default {default}")),
    }
}

fn required_error(variable: &AgentVariable) -> String {
    match variable.description.trim() {
        "" => "Required.".to_string(),
        description => format!("Required: {description}"),
    }
}

/// `1 required variable is empty: 'a'`, `2 required variables are empty:
/// 'a' and 'b'`.
fn unset_banner(unset: &[&AgentVariable]) -> String {
    let quoted: Vec<String> = unset
        .iter()
        .map(|variable| format!("'{}'", variable.name))
        .collect();
    let names = match quoted.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last}", rest.join(", ")),
        _ => quoted.concat(),
    };
    match unset.len() {
        1 => format!("1 required variable is empty: {names}"),
        count => format!("{count} required variables are empty: {names}"),
    }
}

impl ResumeView {
    fn new(agent: &str, saved: SavedSession) -> Self {
        let mut fields = vec![
            Field::text(SESSION, &saved.note()).locked(),
            Field::section(VARIABLES),
        ];
        match &saved.contents {
            Some(contents) => {
                fields.push(Field::note("Set when the session started."));
                if contents.agent_variables.is_empty() {
                    fields.push(Field::note("The session has none."));
                }
                fields.extend(
                    contents
                        .agent_variables
                        .iter()
                        .map(|(name, value)| Field::text(name, value).locked()),
                );
                fields.push(Field::note("To change them, start a new session instead."));
            }
            None => fields.push(Field::note("The session file can't be read.")),
        }
        let mut form = FormState::new(fields);
        let line = start_line(agent, Some(&saved.name), &[]);
        if line.is_none() {
            form.set_banner(Some(unstartable(agent, Some(&saved.name))));
        }
        Self {
            agent: agent.to_string(),
            session: saved.name,
            form,
            line,
        }
    }
}

/// What frames a form: its title, the command it stands for and its hints.
struct Boxed {
    title: String,
    command: String,
    hints: HintLadder<'static>,
}

/// The form boxed in the middle of `upper`, as tall as its rows need, on
/// a band of the chrome surface a column wider on each side.
fn draw_form(form: &FormState, boxed: &Boxed, upper: Rect, buf: &mut Buffer, theme: &Theme) {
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
    let command = cut(&boxed.command, usize::from(width / 2));
    let right: Vec<String> = [Some(command), form.scroll_range(inner)]
        .into_iter()
        .flatten()
        .map(|text| format!(" {text} "))
        .collect();
    let block = Block::bordered()
        .title(Span::styled(format!(" {} ", boxed.title), theme.heading))
        .title(Line::styled(right.join("─"), theme.faded).right_aligned())
        .title_bottom(hint_line(boxed.hints, width, theme));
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
    use crate::config::paths;
    use crate::testing::TestConfigDirGuard;
    use crate::tui::popups::agents::tests::{load_within_timeout, read_back};
    use crossterm::event::KeyEvent;
    use indexmap::IndexMap;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::fs;

    /// Rows under the pop-up's area: the hint row, the composer and the
    /// status line of the screen it is drawn over.
    const BELOW_UPPER: u16 = 8;
    const CX: PopupCx = PopupCx {
        width: 120,
        turn_running: false,
        run_in_flight: false,
    };

    fn variable(name: &str, description: &str, default: Option<&str>) -> AgentVariable {
        AgentVariable {
            name: name.to_string(),
            description: description.to_string(),
            default: default.map(str::to_string),
            value: String::new(),
        }
    }

    /// Agent `writer` as the load reads it for `session`, of which only
    /// `launch-blog` is saved.
    fn writer(session: Option<&str>) -> AgentEntry {
        let saved = [
            ("audience", "developers new to the product"),
            ("tone", "friendly"),
            ("max_words", "1200"),
            ("output_dir", "~/drafts/launch"),
        ];
        AgentEntry {
            variables: Ok(vec![
                variable("audience", "who the piece is for.", None),
                variable("tone", "How it reads.", Some("friendly")),
                variable("max_words", "The longest draft.", Some("800")),
                variable("output_dir", "Where drafts go.", Some("~/drafts")),
                variable("language", "The draft's language.", Some("en")),
                variable("brand_voice", "Style notes to follow.", Some("")),
                variable("references", "Links to draw from.", Some("")),
                variable("deadline", "", Some("")),
            ]),
            session: (session == Some("launch-blog")).then(|| SavedSession {
                name: "launch-blog".to_string(),
                age: Some("3d".to_string()),
                contents: Some(SessionSummary {
                    messages: 24,
                    agent_variables: saved
                        .iter()
                        .map(|(name, value)| (name.to_string(), value.to_string()))
                        .collect(),
                }),
            }),
        }
    }

    fn opened(session: Option<&str>) -> State {
        let target = StartTarget {
            agent: "writer".to_string(),
            session: session.map(str::to_string),
        };
        let mut state = State::new(OpenOpts {
            filter: Some(target.to_filter()),
        });
        state.set_data(Data {
            agent: Some(writer(session)),
        });
        state
    }

    fn press(state: &mut State, key: PopupKey) -> PopupOutcome {
        state.on_key(key, &CX)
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

    fn save(state: &mut State) -> PopupOutcome {
        press(
            state,
            PopupKey::Text(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL)),
        )
    }

    fn left(outcome: PopupOutcome) -> String {
        match outcome {
            PopupOutcome::Leave(line) => line,
            _ => panic!("the pop-up did not leave with a line"),
        }
    }

    fn form_value(state: &State, label: &str) -> Option<Value> {
        match &state.mode {
            Mode::Start(start) => start.form.value(label),
            _ => panic!("the form is not open"),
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

    #[test]
    fn saving_with_a_required_variable_empty_marks_it() {
        let mut state = opened(None);
        assert_eq!(state.pane(), PopupPane::Form);
        type_text(&mut state, "spring-launch");
        assert!(matches!(save(&mut state), PopupOutcome::None));
        let wide = draw(&state, 120, 36);
        assert!(
            wide.contains("✗ 1 required variable is empty: 'audience'"),
            "{wide}"
        );
        assert!(wide.contains("✗ Required: who the piece is for."), "{wide}");
        assert!(wide.contains("audience *"), "{wide}");
        insta::assert_snapshot!("agent_vars_form_120x36", wide);
        insta::assert_snapshot!("agent_vars_form_80x24", draw(&state, 80, 24));
    }

    #[test]
    fn saving_with_a_required_variable_empty_focuses_it() {
        let mut state = opened(None);
        tab(&mut state, 3);
        assert!(matches!(save(&mut state), PopupOutcome::None));
        type_text(&mut state, "devs");
        assert_eq!(
            form_value(&state, "audience"),
            Some(Value::Text("devs".to_string()))
        );
        assert_eq!(left(save(&mut state)), ".agent writer audience=devs");
    }

    /// The line the form leaves with is read back by the `.agent` arm to
    /// the typed session and values; a value left at its default stays off
    /// the line, for `.agent` to fill in.
    #[test]
    fn the_built_line_reads_back_to_the_typed_form() {
        let mut state = opened(None);
        type_text(&mut state, "launch notes");
        tab(&mut state, 1);
        type_text(&mut state, "devs = \"new\" readers");
        tab(&mut state, 2);
        type_text(&mut state, "0");
        tab(&mut state, 3);
        type_text(&mut state, "a=b c\\d");
        let line = left(save(&mut state));
        let words = vec![
            "audience=devs = \"new\" readers".to_string(),
            "max_words=8000".to_string(),
            "brand_voice=a=b c\\d".to_string(),
        ];
        for is_win in [false, true] {
            let (agent, session, read) = read_back(&line, is_win);
            assert_eq!(
                (agent.as_str(), session.as_deref(), &read),
                ("writer", Some("launch notes"), &words),
                "{line}"
            );
            let variables: IndexMap<&str, &str> = read
                .iter()
                .filter_map(|word| word.split_once('='))
                .collect();
            assert_eq!(
                variables,
                IndexMap::from([
                    ("audience", "devs = \"new\" readers"),
                    ("max_words", "8000"),
                    ("brand_voice", "a=b c\\d"),
                ])
            );
        }
    }

    #[test]
    fn a_value_the_line_cannot_carry_is_marked_and_nothing_starts() {
        let mut state = opened(None);
        type_text(&mut state, "notes=1");
        tab(&mut state, 1);
        type_text(&mut state, "it's \"both\"");
        assert!(matches!(save(&mut state), PopupOutcome::None));
        let wide = draw(&state, 120, 36);
        assert!(
            wide.contains("'.agent' can't carry the values marked below."),
            "{wide}"
        );
        assert!(
            wide.contains("A session name here can't hold '='"),
            "{wide}"
        );
        assert!(
            wide.contains("A value here can't hold both kinds"),
            "{wide}"
        );
    }

    #[test]
    fn the_resume_view_shows_the_saved_variables_and_resumes_on_enter() {
        let mut state = opened(Some("launch-blog"));
        assert_eq!(state.pane(), PopupPane::Dialog);
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("launch-blog · 3d · 24 messages"), "{wide}"); // debris-exempt: the note's separators
        assert!(wide.contains("developers new to the product"), "{wide}");
        insta::assert_snapshot!("agent_vars_resume_120x36", wide);
        insta::assert_snapshot!("agent_vars_resume_80x24", draw(&state, 80, 24));
        type_text(&mut state, "x");
        assert_eq!(
            left(press(&mut state, PopupKey::Enter)),
            ".agent writer launch-blog"
        );
    }

    #[test]
    fn the_resume_view_scrolls_to_its_last_row_and_back() {
        let mut state = opened(Some("launch-blog"));
        let top = draw(&state, 80, 24);
        assert!(!top.contains("output_dir"), "{top}");
        for _ in 0..20 {
            assert!(matches!(
                press(&mut state, PopupKey::Down),
                PopupOutcome::None
            ));
        }
        let bottom = draw(&state, 80, 24);
        assert!(bottom.contains("output_dir"), "{bottom}");
        assert!(
            bottom.contains("To change them, start a new session instead."),
            "{bottom}"
        );
        press(&mut state, PopupKey::PageUp);
        press(&mut state, PopupKey::Up);
        assert_eq!(draw(&state, 80, 24), top);
    }

    #[test]
    fn esc_goes_back_from_either_view() {
        for session in [None, Some("launch-blog"), Some("gone")] {
            let mut state = opened(session);
            assert!(matches!(
                press(&mut state, PopupKey::Esc),
                PopupOutcome::Close
            ));
        }
    }

    #[test]
    fn a_session_no_longer_saved_says_so() {
        let state = opened(Some("gone"));
        let wide = draw(&state, 120, 36);
        assert!(
            wide.contains("Agent 'writer' has no saved session 'gone'."),
            "{wide}"
        );
    }

    /// Agent `writer` with a saved session `good` and one that does not
    /// parse, and agent `other`, whose definition and session file are
    /// both broken.
    fn agents_on_disk() {
        for agent in ["writer", "other"] {
            fs::create_dir_all(paths::agent_sessions_dir(agent)).unwrap();
        }
        fs::write(
            paths::agent_config_file("writer"),
            "name: writer\ninstructions: hi\n\
             variables:\n  - name: audience\n    description: who reads it\n",
        )
        .unwrap();
        let sessions = paths::agent_sessions_dir("writer");
        fs::write(
            sessions.join("good.yaml"),
            "model: dryrun:dry-model\nagent_variables:\n  audience: devs\n\
             messages:\n  - role: user\n    content: a\n  - role: assistant\n    content: b\n",
        )
        .unwrap();
        fs::write(sessions.join("broken.yaml"), "messages: [unclosed\n").unwrap();
        fs::write(paths::agent_config_file("other"), "variables: [unclosed\n").unwrap();
        fs::write(
            paths::agent_sessions_dir("other").join("broken.yaml"),
            "messages: [unclosed\n",
        )
        .unwrap();
    }

    async fn loaded(agent: &str, session: Option<&str>) -> State {
        let target = StartTarget {
            agent: agent.to_string(),
            session: session.map(str::to_string),
        };
        let mut state = State::new(OpenOpts {
            filter: Some(target.to_filter()),
        });
        let filter = state.load_filter();
        let data =
            load_within_timeout(move |ctx| async move { load(&ctx, filter.as_deref()).await })
                .await;
        state.set_data(data);
        state
    }

    /// The load reads the chosen agent alone: another agent's broken files
    /// leave it untouched, and each view says what it found.
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_load_reads_only_the_chosen_agent() {
        let _guard = TestConfigDirGuard::new("agent-vars-chosen");
        agents_on_disk();

        let start = loaded("writer", None).await;
        let Mode::Start(form) = &start.mode else {
            panic!("the form is not open");
        };
        assert_eq!(form.agent, "writer");
        let names: Vec<&str> = form
            .variables
            .iter()
            .map(|declared| declared.name.as_str())
            .collect();
        assert_eq!(names, ["audience"]);

        let wide = draw(&loaded("writer", Some("good")).await, 120, 36);
        assert!(wide.contains("good · now · 2 messages"), "{wide}"); // debris-exempt: the note's separators
        assert!(wide.contains("devs"), "{wide}");

        let wide = draw(&loaded("writer", Some("gone")).await, 120, 36);
        assert!(
            wide.contains("Agent 'writer' has no saved session 'gone'."),
            "{wide}"
        );
        let wide = draw(&loaded("missing", None).await, 120, 36);
        assert!(wide.contains("Agent 'missing' is not installed."), "{wide}");
        let wide = draw(&loaded("other", None).await, 120, 36);
        let joined: String = wide
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '│' | '"'))
            .collect();
        assert!(
            joined.contains("Thedefinitionofagent'other'can'tberead"),
            "{wide}"
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn a_session_file_that_does_not_parse_says_so() {
        let _guard = TestConfigDirGuard::new("agent-vars-unparsed");
        agents_on_disk();
        let state = loaded("writer", Some("broken")).await;
        let wide = draw(&state, 120, 36);
        assert!(wide.contains("The session file can't be read."), "{wide}");
        assert!(!wide.contains("The session has none."), "{wide}");
        assert!(!wide.contains("0 messages"), "{wide}");
    }

    /// Twenty other agents whose definitions do not parse and whose saved
    /// sessions are named pipes, and pipes among writer's own sessions: the
    /// start form and the resume view load all the same, as each opens
    /// writer's definition and at most the session it resumes.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    #[serial]
    async fn the_load_opens_no_other_agent_or_session() {
        use crate::tui::popups::agents::tests::mkfifo;

        let _guard = TestConfigDirGuard::new("agent-vars-pipes");
        agents_on_disk();
        for n in 0..20 {
            let agent = format!("agent-{n:02}");
            let sessions = paths::agent_sessions_dir(&agent);
            fs::create_dir_all(&sessions).unwrap();
            fs::write(paths::agent_config_file(&agent), "variables: [unclosed\n").unwrap();
            for pipe in 0..10 {
                mkfifo(&sessions.join(format!("pipe-{pipe}.yaml")));
            }
        }
        for pipe in 0..10 {
            mkfifo(&paths::agent_sessions_dir("writer").join(format!("pipe-{pipe}.yaml")));
        }

        let start = loaded("writer", None).await;
        let Mode::Start(form) = &start.mode else {
            panic!("the form is not open");
        };
        let names: Vec<&str> = form
            .variables
            .iter()
            .map(|declared| declared.name.as_str())
            .collect();
        assert_eq!(names, ["audience"]);

        let resume = loaded("writer", Some("good")).await;
        assert!(matches!(resume.mode, Mode::Resume(_)));
        let wide = draw(&resume, 120, 36);
        assert!(wide.contains("good · now · 2 messages"), "{wide}"); // debris-exempt: the note's separators
        assert!(wide.contains("devs"), "{wide}");
    }
}
