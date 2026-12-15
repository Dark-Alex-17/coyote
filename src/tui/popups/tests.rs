use super::*;
use crate::config::AppConfig;
use crate::prompt::PromptMemory;
use crate::tui::events::{Clock, ManualClock};
use crate::tui::{App, Command, FooterInfo, Overlay};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::sync::Arc;

const AREAS: [PopupId; 10] = [
    PopupId::Mcp,
    PopupId::Tools,
    PopupId::Skills,
    PopupId::Vault,
    PopupId::Clients,
    PopupId::Models,
    PopupId::Roles,
    PopupId::Rags,
    PopupId::Sessions,
    PopupId::Agents,
];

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
    app
}

fn press(app: &mut App, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
    app.handle_key(KeyEvent::new(code, modifiers))
}

fn send(app: &mut App, line: &str) -> Option<Command> {
    app.set_composer_text(line);
    press(app, KeyCode::Enter, KeyModifiers::NONE)
}

fn submitted(line: &str) -> Option<Command> {
    Some(Command::Submit(line.to_string(), Vec::new()))
}

/// The pop-ups open, the top one first.
fn open_popups(app: &App) -> Vec<PopupId> {
    app.overlay
        .iter()
        .chain(app.overlay_stack.iter().rev())
        .filter_map(|overlay| match overlay {
            Overlay::Popup(popup) | Overlay::SignIn(popup) => Some(popup.id()),
            _ => None,
        })
        .collect()
}

fn rows(terminal: &Terminal<TestBackend>) -> Vec<String> {
    let buffer = terminal.backend().buffer();
    (0..buffer.area.height)
        .map(|y| {
            (0..buffer.area.width)
                .map(|x| buffer[(x, y)].symbol())
                .collect()
        })
        .collect()
}

fn row_with(rows: &[String], text: &str) -> usize {
    rows.iter()
        .position(|row| row.contains(text))
        .unwrap_or_else(|| panic!("no row shows {text:?}:\n{}", rows.join("\n")))
}

#[test]
fn each_area_command_names_its_popup() {
    let names = [
        "mcp", "tool", "skill", "vault", "client", "model", "role", "rag", "session", "agent",
    ];
    for (name, id) in names.into_iter().zip(AREAS) {
        assert_eq!(PopupId::from_command(name), Some(id), "{name}");
    }
    for name in ["", "keys", "threads", "sessions", "mcp enable x", "MCP"] {
        assert_eq!(PopupId::from_command(name), None, "{name:?}");
    }
}

/// With every switch off a bare area command reaches the REPL, so
/// `.session` still starts a temporary session there.
#[test]
fn with_every_switch_off_a_bare_command_is_sent() {
    for id in AREAS {
        assert!(!id.opens_on_bare_command(), "{id:?}");
    }
    let mut app = app();
    assert_eq!(send(&mut app, ".session"), submitted(".session"));
    assert!(app.overlay.is_none());
}

#[test]
fn a_bare_command_with_its_switch_on_opens_the_popup() {
    let _forced = force_open_on_bare_command(PopupId::Mcp);
    let mut app = app();
    assert_eq!(send(&mut app, " .mcp "), None);
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
    assert_eq!(app.composer_text(), "");
    assert_eq!(press(&mut app, KeyCode::Esc, KeyModifiers::NONE), None);
    assert_eq!(press(&mut app, KeyCode::Up, KeyModifiers::NONE), None);
    assert_eq!(
        app.composer_text().trim(),
        ".mcp",
        "the line is in the history"
    );
}

#[test]
fn only_a_bare_line_opens_the_popup() {
    let _forced = force_open_on_bare_command(PopupId::Mcp);
    let mut app = app();
    assert_eq!(send(&mut app, ".mcp enable x"), submitted(".mcp enable x"));
    assert!(app.overlay.is_none());
    assert_eq!(send(&mut app, ".tool"), submitted(".tool"));
    assert!(app.overlay.is_none(), "the switch of another area is off");
}

#[test]
fn a_macro_named_like_the_command_runs_instead() {
    let _forced = force_open_on_bare_command(PopupId::Mcp);
    let mut app = app();
    app.macros = vec![("mcp".to_string(), String::new())];
    assert_eq!(send(&mut app, ".mcp"), submitted(".mcp"));
    assert!(app.overlay.is_none());
}

#[test]
fn every_close_key_closes_the_popup_back_to_the_composer() {
    let _forced = force_open_on_bare_command(PopupId::Sessions);
    let closes = [
        (KeyCode::Esc, KeyModifiers::NONE),
        (KeyCode::Char('q'), KeyModifiers::NONE),
        (KeyCode::Char('q'), KeyModifiers::ALT),
        (KeyCode::Char('c'), KeyModifiers::CONTROL),
    ];
    for (code, modifiers) in closes {
        let mut app = app();
        assert_eq!(send(&mut app, ".session"), None);
        assert_eq!(open_popups(&app), [PopupId::Sessions]);
        assert_eq!(press(&mut app, code, modifiers), None, "{code:?}");
        assert!(app.overlay.is_none(), "{code:?} {modifiers:?}");
        press(&mut app, KeyCode::Char('x'), KeyModifiers::NONE);
        assert_eq!(app.composer_text(), "x", "{code:?} {modifiers:?}");
    }
}

/// Esc closes a pop-up only when the pop-up answers it with `Close`.
#[test]
fn a_popup_that_keeps_esc_stays_open() {
    let _forced = force_open_on_bare_command(PopupId::Sessions);
    let _ignored = ignore_esc();
    let mut app = app();
    assert_eq!(send(&mut app, ".session"), None);
    assert_eq!(press(&mut app, KeyCode::Esc, KeyModifiers::NONE), None);
    assert_eq!(open_popups(&app), [PopupId::Sessions]);
}

/// A sub-pop-up opens over its opener and closing it gives the opener
/// back; an area replaces whatever pop-ups are open.
#[test]
fn a_sub_popup_stacks_and_an_area_replaces() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.open_popup(PopupId::McpAdd, None);
    assert_eq!(open_popups(&app), [PopupId::McpAdd, PopupId::Mcp]);
    app.open_popup(PopupId::SignIn, None);
    assert!(matches!(app.overlay, Some(Overlay::SignIn(_))));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(open_popups(&app), [PopupId::McpAdd, PopupId::Mcp]);
    app.open_popup(PopupId::Tools, None);
    assert_eq!(open_popups(&app), [PopupId::Tools]);
    assert!(app.overlay_stack.is_empty());
}

/// The pop-up covers the transcript's rows only: the hint row, the
/// composer and the footer are drawn under it as usual.
#[test]
fn the_popup_covers_only_the_transcript() {
    let _forced = force_open_on_bare_command(PopupId::Mcp);
    let mut app = app();
    assert_eq!(send(&mut app, ".mcp"), None);
    app.set_composer_text("a draft");
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    let rows = rows(&terminal);
    let loading = row_with(&rows, LOADING);
    let hint = row_with(&rows, "Alt+T = tasks");
    let composer = row_with(&rows, "a draft");
    let footer = row_with(&rows, "openai:test-model");
    assert!(
        loading < hint && hint < composer && composer < footer && footer == rows.len() - 1,
        "{}",
        rows.join("\n")
    );
}
