//! The Sign in pop-up, opened over the pop-up that asked for it. It draws
//! the steps of an OAuth sign-in and sends the user's paste back to it.

use super::{OpenOpts, PopupCx, PopupKey, PopupOutcome, RunResult};
use crate::client::oauth::{CaptureMode, SignInEvent};
use crate::config::{RequestContext, live_prefix};
use crate::tui::cells::elapsed_text;
use crate::tui::help::MARGIN;
use crate::tui::hint_spans;
use crate::tui::keys::PopupPane;
use crate::tui::notices::cut;
use crate::tui::sink::{SignInLink, SignInMsg, UiMsg};
use crate::tui::theme::Theme;
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Padding, Paragraph};
use std::time::{Duration, Instant};
use unicode_width::UnicodeWidthStr;

const WIDTH: u16 = 84;
/// The borders and a blank inside each of them.
const CHROME: u16 = 4;
/// The columns a field's label gets before its value.
const LABEL_WIDTH: usize = 16;
/// What `McpOAuthProvider` names as its provider.
const MCP_PROVIDER: &str = "MCP";

const OPENED: &str =
    "Your browser should have opened the sign-in page. If it didn't, open this link:";
const SANDBOX_LINK: &str = "Sign-in link:";
const PASTE_STEP: &str = "After you approve, the page shows a code. Copy it and paste it here.";
const LISTENER_WAIT: &str = "Waiting for your browser to send you back to coyote";
const DEVICE_WAIT: &str = "Waiting for you to approve the sign-in";
const WAIT_MARK: &str = "⟳ "; // debris-exempt: the glyph the wait line draws
const CODE_LABEL: &str = "Code or URL";
const CODE_HELP: &str = "The code, code#state, or the callback URL.";
const CALLBACK_LABEL: &str = "Callback URL";
const CALLBACK_HELP: &str = "The URL your browser was sent to after you approve.";
const REQUIRED_MARK: &str = " *";
const MARK: &str = "▸ ";
const CURSOR: &str = "▏";
const ERROR: &str = "✗ ";
const ERROR_INDENT: &str = "  ";

/// Hint rows, widest first; the narrowest is cut entry by entry when even
/// it does not fit.
type Hints = &'static [&'static str];

const LISTENER_HINTS: Hints = &[
    "y copy link  o open again  p paste instead  Ctrl+C cancel",
    "y copy link  p paste instead  Ctrl+C cancel",
];
const LISTENER_FIELD_HINTS: Hints = &["Enter sign in  Esc back  Ctrl+C cancel"];
const PASTE_HINTS: Hints = &[
    "y copy link  o open again  p paste  Ctrl+C cancel",
    "y copy link  p paste  Ctrl+C cancel",
];
const PASTE_FIELD_HINTS: Hints = &[
    "Enter sign in  Esc copy or open the link  Ctrl+C cancel",
    "Enter sign in  Ctrl+C cancel",
];
const DEVICE_HINTS: Hints = &[
    "y copy link  o open again  Ctrl+C cancel",
    "y copy link  Ctrl+C cancel",
];
const WAITING_HINTS: Hints = &[super::CLOSE_HINT];

#[derive(Debug, Default)]
pub(crate) struct Data {}

#[derive(Debug, Default)]
pub(crate) struct Detail {}

pub(crate) async fn load(_ctx: &RequestContext) -> anyhow::Result<Data> {
    Ok(Data::default())
}

pub(crate) async fn load_detail(_ctx: &RequestContext, _key: &str) -> anyhow::Result<Detail> {
    Ok(Detail::default())
}

/// Where the keys go: the link's own keys, or the paste field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Link,
    Field,
}

/// The sign-in shown. Closing it while its flow still waits cancels the
/// flow, unless `finish` disarmed it first.
pub(crate) struct State {
    provider: String,
    client: String,
    url: String,
    /// Boxed, with `link`, to keep `Popup` small.
    mode: Option<Box<CaptureMode>>,
    link: Option<Box<SignInLink>>,
    focus: Focus,
    /// The paste being typed; a credential, so it is never logged.
    field: String,
    error: Option<String>,
    notes: Vec<String>,
    started: Instant,
    /// Stands in for the live wait so snapshots do not depend on timing.
    #[cfg(test)]
    frozen_wait: Option<Duration>,
}

impl State {
    pub(crate) fn new(_opts: OpenOpts) -> Self {
        Self {
            provider: String::new(),
            client: String::new(),
            url: String::new(),
            mode: None,
            link: None,
            focus: Focus::Link,
            field: String::new(),
            error: None,
            notes: Vec::new(),
            started: Instant::now(),
            #[cfg(test)]
            frozen_wait: None,
        }
    }

    pub(crate) fn set_data(&mut self, _data: Data) {}

    pub(crate) fn set_detail(&mut self, _key: &str, _detail: Detail) {}

    /// Takes a step of the flow. `Opened` starts the sign-in over, with
    /// the way back to its flow.
    pub(crate) fn show(&mut self, event: SignInEvent, link: Option<SignInLink>) {
        match event {
            SignInEvent::Opened {
                provider,
                client,
                url,
                mode,
            } => {
                self.focus = match mode {
                    CaptureMode::Paste | CaptureMode::SandboxPaste => Focus::Field,
                    CaptureMode::Listener | CaptureMode::DeviceCode { .. } => Focus::Link,
                };
                self.provider = provider;
                self.client = client;
                self.url = url;
                self.mode = Some(Box::new(mode));
                self.link = link.map(Box::new);
                self.field.clear();
                self.error = None;
                self.notes.clear();
                self.started = Instant::now();
            }
            SignInEvent::PasteRejected(reason) => {
                self.error = Some(reason);
                self.focus = Focus::Field;
            }
            SignInEvent::Note(note) => self.notes.push(note),
        }
    }

    /// The flow has ended, so closing the pop-up has nothing to cancel.
    pub(crate) fn finish(&mut self) {
        self.link = None;
    }

    pub(crate) fn on_key(&mut self, key: PopupKey, _cx: &PopupCx) -> PopupOutcome {
        match self.focus {
            Focus::Link => self.link_key(key),
            Focus::Field => {
                self.field_key(key);
                PopupOutcome::None
            }
        }
    }

    fn link_key(&mut self, key: PopupKey) -> PopupOutcome {
        match key {
            PopupKey::Act('y') => {
                if let Some(link) = &self.link {
                    let _ = link
                        .tx
                        .send(UiMsg::SignIn(SignInMsg::Copy(self.url.clone())));
                }
            }
            PopupKey::Act('o') => open_link(&self.url),
            PopupKey::Act('p') if self.takes_pastes() => self.focus = Focus::Field,
            PopupKey::Esc => return PopupOutcome::Close,
            _ => {}
        }
        PopupOutcome::None
    }

    fn field_key(&mut self, key: PopupKey) {
        match key {
            PopupKey::Enter => {
                let paste = self.field.trim();
                if !paste.is_empty()
                    && let Some(link) = &self.link
                {
                    let _ = link.pastes.send(paste.to_string());
                }
            }
            PopupKey::Esc => self.focus = Focus::Link,
            PopupKey::Text(event) => match event.code {
                KeyCode::Char(c) if !event.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.field.push(c);
                    self.error = None;
                }
                KeyCode::Backspace => {
                    self.field.pop();
                    self.error = None;
                }
                _ => {}
            },
            _ => {}
        }
    }

    fn takes_pastes(&self) -> bool {
        matches!(
            self.mode.as_deref(),
            Some(CaptureMode::Listener | CaptureMode::Paste | CaptureMode::SandboxPaste)
        )
    }

    pub(crate) fn on_result(&mut self, _result: RunResult) {}

    pub(crate) fn pane(&self) -> PopupPane {
        match self.focus {
            Focus::Link => PopupPane::Dialog,
            Focus::Field => PopupPane::Form,
        }
    }

    pub(crate) fn hint(&self, width: u16) -> &'static str {
        fitting(self.hints(), usize::from(width))
    }

    fn hints(&self) -> Hints {
        match (self.mode.as_deref(), self.focus) {
            (None, _) => WAITING_HINTS,
            (Some(CaptureMode::DeviceCode { .. }), _) => DEVICE_HINTS,
            (Some(CaptureMode::Listener), Focus::Link) => LISTENER_HINTS,
            (Some(CaptureMode::Listener), Focus::Field) => LISTENER_FIELD_HINTS,
            (Some(_), Focus::Link) => PASTE_HINTS,
            (Some(_), Focus::Field) => PASTE_FIELD_HINTS,
        }
    }

    /// The field shown, with its label and help: a paste flow always has
    /// it, a listener flow once `p` asked for it.
    fn field_spec(&self) -> Option<(&'static str, Option<&'static str>)> {
        match self.mode.as_deref()? {
            CaptureMode::Paste => Some((CODE_LABEL, Some(CODE_HELP))),
            CaptureMode::SandboxPaste => Some((CALLBACK_LABEL, None)),
            CaptureMode::Listener if self.focus == Focus::Field => {
                Some((CALLBACK_LABEL, Some(CALLBACK_HELP)))
            }
            CaptureMode::Listener | CaptureMode::DeviceCode { .. } => None,
        }
    }

    fn command(&self) -> String {
        if self.provider == MCP_PROVIDER {
            format!(".mcp auth {}", self.client)
        } else {
            format!(".authenticate {}", self.client)
        }
    }

    /// The body `width` columns wide: how to reach the sign-in page, what
    /// the flow waits for, its notes, then the paste field.
    fn lines(&self, mode: &CaptureMode, width: usize, theme: &Theme) -> Vec<Line<'static>> {
        let mut lines = Vec::new();
        let intro = match mode {
            CaptureMode::SandboxPaste => SANDBOX_LINK,
            _ => OPENED,
        };
        push_wrapped(&mut lines, intro, width, Style::new());
        lines.push(Line::styled(cut(&self.url, width), theme.option_highlight));
        match mode {
            CaptureMode::Listener => {
                lines.push(Line::default());
                lines.push(self.wait_line(LISTENER_WAIT, theme));
            }
            CaptureMode::DeviceCode { code, .. } => {
                lines.push(Line::default());
                lines.push(Line::from(vec![
                    Span::raw("Enter this code on the page: "),
                    Span::styled(code.clone(), theme.heading),
                ]));
                lines.push(Line::default());
                lines.push(self.wait_line(DEVICE_WAIT, theme));
            }
            CaptureMode::Paste => push_wrapped(&mut lines, PASTE_STEP, width, Style::new()),
            CaptureMode::SandboxPaste => {}
        }
        for note in &self.notes {
            push_wrapped(&mut lines, note, width, Style::new());
        }
        if let Some((label, help)) = self.field_spec() {
            lines.push(Line::default());
            self.push_field(&mut lines, label, help, width, theme);
        }
        lines
    }

    fn wait_line(&self, text: &'static str, theme: &Theme) -> Line<'static> {
        Line::from(vec![
            Span::styled(WAIT_MARK, theme.throbber.add_modifier(Modifier::BOLD)),
            Span::raw(text),
            Span::styled(format!("  {}", elapsed_text(self.waited())), theme.faded),
        ])
    }

    fn waited(&self) -> Duration {
        #[cfg(test)]
        if let Some(waited) = self.frozen_wait {
            return waited;
        }
        self.started.elapsed()
    }

    /// The field's row, the label padded to its column and the end of
    /// the text kept in view, then its error or else its help under the
    /// value.
    fn push_field(
        &self,
        lines: &mut Vec<Line<'static>>,
        label: &'static str,
        help: Option<&'static str>,
        width: usize,
        theme: &Theme,
    ) {
        let focused = self.focus == Focus::Field;
        let label_style = if focused {
            theme.option_highlight
        } else {
            Style::new()
        };
        let pad = LABEL_WIDTH.saturating_sub(label.width() + REQUIRED_MARK.width());
        let mut row = vec![
            Span::styled(label, label_style),
            Span::styled(
                REQUIRED_MARK,
                theme.thread_running.add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(pad)),
        ];
        let indent = LABEL_WIDTH + MARK.width();
        let room = width.saturating_sub(indent + CURSOR.width());
        let mut shown = self.field.as_str();
        while shown.width() > room {
            let mut chars = shown.chars();
            chars.next();
            shown = chars.as_str();
        }
        if focused {
            row.push(Span::styled(MARK, theme.option_highlight));
            row.push(Span::raw(shown.to_string()));
            row.push(Span::styled(CURSOR, theme.option_highlight));
        } else {
            row.push(Span::raw(" ".repeat(MARK.width())));
            row.push(Span::raw(shown.to_string()));
        }
        lines.push(Line::from(row));
        let under = " ".repeat(indent);
        let room = width.saturating_sub(indent);
        if let Some(error) = &self.error {
            let style = theme.thread_failed.add_modifier(Modifier::BOLD);
            let pieces = textwrap::wrap(error, room.saturating_sub(ERROR.width()).max(1));
            for (at, piece) in pieces.into_iter().enumerate() {
                let prefix = if at == 0 { ERROR } else { ERROR_INDENT };
                lines.push(Line::styled(format!("{under}{prefix}{piece}"), style));
            }
        } else if let Some(help) = help {
            for piece in textwrap::wrap(help, room.max(1)) {
                lines.push(Line::styled(format!("{under}{piece}"), theme.faded));
            }
        }
    }

    /// The sign-in boxed in the middle of `area`, the pop-up's rows, its
    /// first rows dropped when it does not fit so the field stays in view.
    pub(crate) fn render(&self, frame: &mut Frame, area: Rect, theme: &Theme) {
        let Some(mode) = self.mode.as_deref() else {
            super::draw_loading(frame, area, theme);
            return;
        };
        let room = area.inner(MARGIN);
        let width = WIDTH.min(room.width.saturating_sub(2));
        if width <= CHROME || room.height <= CHROME {
            return;
        }
        let mut lines = self.lines(mode, usize::from(width - CHROME), theme);
        let skipped = lines
            .len()
            .saturating_sub(usize::from(room.height - CHROME));
        lines.drain(..skipped);
        let height = u16::try_from(lines.len()).unwrap_or(u16::MAX) + CHROME;
        let boxed = Rect {
            x: area.x + (area.width - width) / 2,
            y: room.y + (room.height - height) / 2,
            width,
            height,
        };
        let title = format!(" Sign in to '{}' ", self.client);
        let command = format!(" {} ", live_prefix().spell(&self.command()));
        let fits_command =
            title.width() + command.width() + usize::from(CHROME) <= usize::from(width);
        let room = usize::from(width).saturating_sub(CHROME.into());
        let mut hint = vec![Span::raw(" ")];
        hint.extend(hint_spans(
            &fitting(self.hints(), room).split("  ").collect::<Vec<_>>(),
            room,
            theme,
        ));
        hint.push(Span::raw(" "));
        let mut block = Block::bordered()
            .title(Span::styled(title, theme.heading))
            .title_bottom(Line::from(hint))
            .padding(Padding::uniform(1));
        if fits_command {
            block = block.title(Line::styled(command, theme.faded).right_aligned());
        }
        frame.render_widget(Clear, boxed);
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .style(theme.surface_raised),
            boxed,
        );
    }
}

impl Drop for State {
    /// A flow that stopped reading pastes has dropped their receiver, and
    /// so has nothing left to cancel.
    fn drop(&mut self) {
        if let Some(link) = &self.link
            && !link.pastes.is_closed()
            && let Some(abort) = &link.abort
        {
            abort.set_ctrlc();
        }
    }
}

/// The first of `hints` that fits `room` columns, else the narrowest.
fn fitting(hints: Hints, room: usize) -> &'static str {
    hints
        .iter()
        .find(|hint| hint.width() <= room)
        .or(hints.last())
        .copied()
        .unwrap_or_default()
}

fn push_wrapped(lines: &mut Vec<Line<'static>>, text: &str, width: usize, style: Style) {
    for piece in textwrap::wrap(text, width.max(1)) {
        lines.push(Line::styled(piece.into_owned(), style));
    }
}

/// Opens `url` off the UI thread, as the browser may take a while to
/// start. Tests never start a real browser.
#[cfg(not(test))]
fn open_link(url: &str) {
    drop(open::that_in_background(url));
}

#[cfg(test)]
fn open_link(_url: &str) {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::oauth::SignInCancelled;
    use crate::config::{AppConfig, AppState, CommandPrefix, WorkingMode};
    use crate::prompt::PromptMemory;
    use crate::testing::TestConfigDirGuard;
    use crate::tui::control::spawn_popup_run;
    use crate::tui::events::{Clock, ManualClock, TermInput};
    use crate::tui::keys::OverlayKind;
    use crate::tui::popups::run::PopupJob;
    use crate::tui::popups::{self, Popup, PopupId};
    use crate::tui::run_loop::close_sign_in;
    use crate::tui::sink::TuiPrompter;
    use crate::tui::{App, Command, FooterInfo, Overlay};
    use crate::utils::{AbortSignal, create_abort_signal};
    use crossterm::event::KeyEvent;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;
    use tokio::sync::mpsc::{UnboundedReceiver, unbounded_channel};

    const GEMINI_URL: &str =
        "https://accounts.example.com/o/oauth2/auth?client_id=coyote&state=9f2c4e1a7b3d5f60";
    const CLAUDE_URL: &str =
        "https://claude.example.com/oauth/authorize?client_id=coyote&state=4b1e8c2d9a7f3e10";
    const SIZES: [(u16, u16); 2] = [(120, 36), (80, 24)];

    fn app() -> App {
        let config = Arc::new(AppConfig {
            highlight: false,
            save_shell_history: false,
            ..Default::default()
        });
        let footer = FooterInfo {
            model: "openai:test-model".to_string(),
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

    /// The flow's side of an open sign-in.
    struct Flow {
        link: Option<SignInLink>,
        pastes: UnboundedReceiver<String>,
        ui: UnboundedReceiver<UiMsg>,
        abort: AbortSignal,
    }

    fn flow() -> Flow {
        let (pastes_tx, pastes) = unbounded_channel();
        let (tx, ui) = unbounded_channel();
        let abort = create_abort_signal();
        Flow {
            link: Some(SignInLink {
                pastes: pastes_tx,
                abort: Some(abort.clone()),
                tx,
            }),
            pastes,
            ui,
            abort,
        }
    }

    fn opened(provider: &str, client: &str, url: &str, mode: CaptureMode) -> SignInEvent {
        SignInEvent::Opened {
            provider: provider.to_string(),
            client: client.to_string(),
            url: url.to_string(),
            mode,
        }
    }

    fn show(app: &mut App, event: SignInEvent, link: Option<SignInLink>) {
        app.handle_msg(UiMsg::SignIn(SignInMsg::Show(event, link)));
    }

    /// The sign-in `event` opens over `opener`, its wait twelve seconds
    /// old.
    fn sign_in_over(opener: PopupId, event: SignInEvent, flow: &mut Flow) -> App {
        let mut app = app();
        app.open_popup(opener, None);
        show(&mut app, event, flow.link.take());
        state(&mut app).frozen_wait = Some(Duration::from_secs(12));
        app
    }

    fn state(app: &mut App) -> &mut State {
        match app.open_popup_mut(PopupId::SignIn) {
            Some(Popup::SignIn(state)) => state,
            _ => panic!("the sign-in is not open"),
        }
    }

    fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
        app.handle_key(KeyEvent::new(code, modifiers))
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c), KeyModifiers::NONE);
        }
    }

    fn ctrl_c(app: &mut App) {
        press(app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    }

    fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect()
            })
            .collect()
    }

    /// Snapshots the screen at both sizes, checking the pop-up's border
    /// and the status row show `hint` whole.
    fn assert_screens(app: &mut App, name: &str, hint: &str) {
        for (width, height) in SIZES {
            let rows = screen(app, width, height);
            let framed = format!(" {hint} ");
            assert!(
                rows.iter().any(|row| row.contains(&framed)),
                "the frame's hint is cut:\n{}",
                rows.join("\n")
            );
            assert!(
                rows.iter().any(|row| row.trim() == hint),
                "the status row's hint is cut:\n{}",
                rows.join("\n")
            );
            insta::assert_snapshot!(format!("{name}_{width}x{height}"), rows.join("\n"));
        }
    }

    #[test]
    fn the_listener_wait_shows_the_link_and_how_long_it_has_waited() {
        let mut flow = flow();
        let event = opened("gemini", "gemini", GEMINI_URL, CaptureMode::Listener);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        assert!(matches!(app.overlay, Some(Overlay::SignIn(_))));
        assert_screens(&mut app, "sign_in_listener", LISTENER_HINTS[0]);
        let rows = screen(&mut app, 120, 36);
        assert!(
            rows.iter()
                .any(|row| row.contains(" .authenticate gemini "))
        );
        assert!(
            rows.iter()
                .any(|row| row.contains(&format!("{LISTENER_WAIT}  12s")))
        );
    }

    #[test]
    fn the_paste_flow_starts_in_its_field() {
        let mut flow = flow();
        let event = opened("claude", "claude", CLAUDE_URL, CaptureMode::Paste);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        type_text(&mut app, "x7Kp2Qa9#4b1e");
        assert_screens(&mut app, "sign_in_paste", PASTE_FIELD_HINTS[0]);
    }

    #[test]
    fn a_sandbox_paste_shows_why_the_browser_cannot_come_back() {
        let mut flow = flow();
        let event = opened("gemini", "gemini", GEMINI_URL, CaptureMode::SandboxPaste);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        show(
            &mut app,
            SignInEvent::Note(
                "Coyote is running inside a sandbox, so your browser cannot reach its callback \
                 at http://127.0.0.1:63066/callback. After you approve, the browser shows a \
                 connection error page: copy the full URL from its address bar and paste it \
                 below."
                    .to_string(),
            ),
            None,
        );
        assert_screens(&mut app, "sign_in_sandbox_paste", PASTE_FIELD_HINTS[0]);
    }

    /// Enter sends the field's text to the flow; a paste it cannot read
    /// comes back as the field's error, with the text kept to fix.
    #[test]
    fn a_rejected_paste_shows_why_on_the_field_and_keeps_it() {
        let mut flow = flow();
        let event = opened("claude", "claude", CLAUDE_URL, CaptureMode::Paste);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        type_text(&mut app, " https://claude.example.com/callback ");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        assert_eq!(
            flow.pastes.try_recv().unwrap(),
            "https://claude.example.com/callback"
        );
        show(
            &mut app,
            SignInEvent::PasteRejected(
                "Pasted URL is missing the ?code= parameter. Paste the URL you were \
                 redirected to after approving."
                    .to_string(),
            ),
            None,
        );
        assert_screens(&mut app, "sign_in_rejected", PASTE_FIELD_HINTS[0]);
    }

    /// A terminal paste fills the field as typing would, its first line
    /// only, and Enter hands the flow exactly that text.
    #[test]
    fn a_terminal_paste_fills_the_field_and_enter_sends_it() {
        let mut flow = flow();
        let event = opened("claude", "claude", CLAUDE_URL, CaptureMode::Paste);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        let pasted = "https://claude.example.com/callback?code=Qx7-p2&state=4b1e8c2d9a7f3e10";
        let command = app.handle_input(TermInput::Paste(format!("\r\n{pasted}\r\nsecond line")));
        assert!(command.is_none());
        assert_eq!(app.composer_text(), "", "the paste reached the composer");
        press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
        let sent = flow.pastes.try_recv().expect("Enter sent no paste");
        assert!(sent == pasted, "the flow got other text than the paste");
        assert!(
            flow.pastes.try_recv().is_err(),
            "the flow got a second paste"
        );
    }

    /// A list pane has no field, so a paste reaches neither it nor the
    /// composer under it.
    #[test]
    fn a_paste_into_a_list_pane_reaches_nothing() {
        let mut app = app();
        app.open_popup(PopupId::Mcp, None);
        assert!(matches!(
            app.overlay.as_ref().map(Overlay::kind),
            Some(OverlayKind::Popup(PopupPane::List))
        ));
        let before = screen(&mut app, 80, 24);

        let command = app.handle_input(TermInput::Paste("qx/ y\nz".to_string()));

        assert_eq!(command, None);
        assert!(matches!(
            &app.overlay,
            Some(Overlay::Popup(popup)) if popup.id() == PopupId::Mcp
        ));
        assert!(app.overlay_stack.is_empty());
        assert_eq!(app.composer_text(), "");
        assert_eq!(screen(&mut app, 80, 24), before);
    }

    #[test]
    fn an_mcp_sign_in_opens_over_the_mcp_pop_up_with_its_command() {
        let mut flow = flow();
        let event = opened(
            MCP_PROVIDER,
            "github",
            "https://auth.example.com/authorize?client_id=coyote&state=9f2c4e1a7b3d5f60",
            CaptureMode::Listener,
        );
        let mut app = sign_in_over(PopupId::Mcp, event, &mut flow);
        assert_eq!(app.overlay_stack.len(), 1);
        assert_screens(&mut app, "sign_in_mcp", LISTENER_HINTS[0]);
        let rows = screen(&mut app, 120, 36);
        assert!(rows.iter().any(|row| row.contains(" .mcp auth github ")));
    }

    #[test]
    fn the_device_code_shows_its_code_and_takes_no_paste() {
        let mut flow = flow();
        let mode = CaptureMode::DeviceCode {
            code: "WDJB-MJHT".to_string(),
            uri: "https://github.com/login/device".to_string(),
        };
        let event = opened("github", "copilot", "https://github.com/login/device", mode);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
        assert_eq!(state(&mut app).pane(), PopupPane::Dialog);
        let rows = screen(&mut app, 80, 24);
        assert!(
            rows.iter()
                .any(|row| row.contains("Enter this code on the page: WDJB-MJHT"))
        );
        assert!(rows.iter().any(|row| row.contains(DEVICE_HINTS[0])));
    }

    /// `y` asks the loop to copy the link, `p` moves to the field, which
    /// types every letter, and Esc backs out of the field, then closes
    /// the pop-up, which cancels the flow.
    #[test]
    fn the_link_keys_copy_switch_to_the_field_and_close() {
        let mut flow = flow();
        let event = opened("gemini", "gemini", GEMINI_URL, CaptureMode::Listener);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        press(&mut app, KeyCode::Char('y'), KeyModifiers::NONE);
        assert!(matches!(
            flow.ui.try_recv(),
            Ok(UiMsg::SignIn(SignInMsg::Copy(url))) if url == GEMINI_URL
        ));
        press(&mut app, KeyCode::Char('o'), KeyModifiers::NONE);
        press(&mut app, KeyCode::Char('p'), KeyModifiers::NONE);
        assert_eq!(state(&mut app).pane(), PopupPane::Form);
        type_text(&mut app, "yop");
        assert_eq!(state(&mut app).field, "yop");
        assert!(flow.ui.try_recv().is_err());
        let rows = screen(&mut app, 80, 24);
        assert!(
            rows.iter()
                .any(|row| row.contains("Callback URL *  ▸ yop▏"))
        );

        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert_eq!(state(&mut app).pane(), PopupPane::Dialog);
        assert!(!flow.abort.aborted());
        press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
        assert!(!app.popup_open(PopupId::SignIn));
        assert!(app.popup_open(PopupId::Clients));
        assert!(flow.abort.aborted());
    }

    #[test]
    fn ctrl_c_closes_the_sign_in_and_cancels_its_flow() {
        let mut flow = flow();
        let event = opened("claude", "claude", CLAUDE_URL, CaptureMode::Paste);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        ctrl_c(&mut app);
        assert!(!app.popup_open(PopupId::SignIn));
        assert!(flow.abort.aborted());
    }

    /// A finished flow takes its pop-up down without cancelling anything,
    /// leaving its opener on top for the result.
    #[test]
    fn closing_a_finished_sign_in_cancels_nothing() {
        let mut flow = flow();
        let event = opened("gemini", "gemini", GEMINI_URL, CaptureMode::Listener);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        close_sign_in(&mut app);
        assert!(!app.popup_open(PopupId::SignIn));
        assert_eq!(app.top_popup(), Some(PopupId::Clients));
        assert!(!flow.abort.aborted());
    }

    #[test]
    fn a_flow_no_longer_reading_pastes_is_not_cancelled() {
        let mut flow = flow();
        let event = opened("gemini", "gemini", GEMINI_URL, CaptureMode::Listener);
        let mut app = sign_in_over(PopupId::Clients, event, &mut flow);
        flow.pastes.close();
        ctrl_c(&mut app);
        assert!(!app.popup_open(PopupId::SignIn));
        assert!(!flow.abort.aborted());
    }

    fn demo_ctx() -> RequestContext {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);
        let mut config = (*ctx.app.config).clone();
        config.clients = serde_yaml::from_str(
            "- type: openai-compatible\n  name: demo\n  auth: oauth\n  oauth:\n    \
             client_id: demo-id\n    token_url: http://127.0.0.1:1/token\n    \
             authorize_url: http://127.0.0.1:1/authorize\n",
        )
        .unwrap();
        let mut state = (*ctx.app).clone();
        state.config = Arc::new(config);
        ctx.app = Arc::new(state);
        ctx
    }

    /// A typed `.authenticate demo` runs on the TUI's prompter, whose
    /// sign-in opens the pop-up; Ctrl+C there ends the command with the
    /// typed cancel and leaves the UI taking keys.
    #[test]
    #[serial]
    fn a_typed_authenticate_opens_the_sign_in_and_ctrl_c_cancels_it() {
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        let (tx, mut rx) = unbounded_channel();
        let abort = create_abort_signal();
        let mut ctx = demo_ctx();
        ctx.prompter = Arc::new(
            TuiPrompter::new(tx, Arc::new(AtomicBool::new(false))).with_abort(abort.clone()),
        );
        let mut app = app();
        app.set_composer_text(".authenticate demo");
        let Some(Command::Submit(line, _)) = press(&mut app, KeyCode::Enter, KeyModifiers::NONE)
        else {
            panic!("the line was not sent");
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let command = crate::repl::run_repl_command(&mut ctx, abort.clone(), &line);
            tokio::pin!(command);
            loop {
                let msg = tokio::select! {
                    msg = rx.recv() => msg.expect("the prompter still sends"),
                    result = &mut command => panic!("the command ended first: {result:?}"),
                };
                let sign_in = matches!(msg, UiMsg::SignIn(_));
                app.handle_msg(msg);
                if sign_in {
                    break;
                }
            }
            assert!(matches!(app.overlay, Some(Overlay::SignIn(_))));
            let rows = screen(&mut app, 120, 36);
            assert!(rows.iter().any(|row| row.contains("Sign in to 'demo'")));

            ctrl_c(&mut app);
            assert!(app.overlay.is_none());
            type_text(&mut app, "x");
            assert_eq!(app.composer_text(), "x");

            let err = tokio::time::timeout(Duration::from_secs(5), command)
                .await
                .expect("the cancel must end the command")
                .unwrap_err();
            assert!(err.is::<SignInCancelled>(), "{err:?}");
            assert_eq!(err.to_string(), "Sign-in cancelled. Nothing was saved.");
        });
    }

    /// Clients `a` under the slash prefix runs its `.authenticate` line as
    /// a command, so the sign-in pop-up opens over Clients instead of the
    /// line going to the model as a prompt.
    #[test]
    #[serial]
    fn clients_sign_in_opens_the_sign_in_under_the_slash_prefix() {
        let _sandbox = crate::testing::EnvVarGuard::unset(crate::sandbox::SANDBOX_ENV_FLAG);
        let _config_dir = TestConfigDirGuard::new("clients-sign-in-slash");
        let (tx, mut rx) = unbounded_channel();
        let abort = create_abort_signal();
        let mut ctx = demo_ctx();
        let config = AppConfig {
            command_prefix: CommandPrefix::Slash,
            ..AppConfig::clone(&ctx.app.config)
        };
        let mut state = (*ctx.app).clone();
        state.config = Arc::new(config);
        ctx.app = Arc::new(state);
        ctx.prompter = Arc::new(
            TuiPrompter::new(tx.clone(), Arc::new(AtomicBool::new(false)))
                .with_abort(abort.clone()),
        );
        let mut app = app();
        app.config = Arc::clone(&ctx.app.config);
        // The run's blocking thread carries the whole REPL dispatch, which
        // overflows the default stack in a debug build.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_stack_size(8 * 1024 * 1024)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            app.open_popup(PopupId::Clients, None);
            let data = popups::load(PopupId::Clients, &ctx, None).await.unwrap();
            app.open_popup_mut(PopupId::Clients)
                .expect("the clients pop-up is open")
                .set_data(data);
            screen(&mut app, 120, 36);
            let Some(Command::RunPopup(run)) =
                press(&mut app, KeyCode::Char('a'), KeyModifiers::NONE)
            else {
                panic!("sign in did not run");
            };
            assert!(matches!(&run.job, PopupJob::Line(line) if line == ".authenticate demo"));
            app.begin_popup_run();
            let run = spawn_popup_run(ctx, abort.clone(), run, tx);
            tokio::pin!(run);
            loop {
                let msg = tokio::select! {
                    msg = rx.recv() => msg.expect("the prompter still sends"),
                    result = &mut run => {
                        let error = result.map(|(_, outcome)| outcome.error);
                        panic!("the run ended first: {error:?}")
                    }
                };
                let sign_in = matches!(msg, UiMsg::SignIn(_));
                app.handle_msg(msg);
                if sign_in {
                    break;
                }
            }
            assert!(matches!(app.overlay, Some(Overlay::SignIn(_))));
            let rows = screen(&mut app, 120, 36);
            assert!(rows.iter().any(|row| row.contains("Sign in to 'demo'")));

            ctrl_c(&mut app);
            assert!(!app.popup_open(PopupId::SignIn));
            let (_, outcome) = tokio::time::timeout(Duration::from_secs(5), run)
                .await
                .expect("the cancel must end the run")
                .unwrap();
            let error = outcome.error.expect("the cancelled sign-in reports it");
            assert!(
                error.contains("Sign-in cancelled. Nothing was saved."),
                "{error}"
            );
        });
    }
}
