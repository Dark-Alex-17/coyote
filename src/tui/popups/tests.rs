use super::*;
use crate::config::{AppConfig, AppState, WorkingMode};
use crate::prompt::PromptMemory;
use crate::tui::cells::Cell;
use crate::tui::control::{ControlRequest, catch_popup_load, spawn_control_request};
use crate::tui::events::{Clock, ManualClock};
use crate::tui::sink::UiMsg;
use crate::tui::{App, Command, FooterInfo, Overlay};
use crossterm::event::{KeyCode, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use std::sync::Arc;
use tokio::sync::mpsc::unbounded_channel;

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
    app.control = Some(Arc::new(RequestContext::new(
        Arc::new(AppState::test_default()),
        WorkingMode::Repl,
    )));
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

fn notices(app: &App) -> Vec<String> {
    app.transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Notice { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Runs `request` the way the loop does and hands back what it reports.
fn run_request(app: &mut App, request: ControlRequest) -> UiMsg {
    let control = app.control.clone().expect("a control context");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let (tx, mut rx) = unbounded_channel();
        spawn_control_request(request, control, tx, &mut app.control_tasks);
        rx.recv().await.expect("the load reports back")
    })
}

fn mcp_loaded(generation: u64, result: Result<(), &str>) -> UiMsg {
    UiMsg::PopupLoaded {
        id: PopupId::Mcp,
        generation,
        result: result
            .map(|()| PopupData::Mcp(mcp::Data::default()))
            .map_err(str::to_string),
    }
}

fn load(id: PopupId, generation: u64) -> ControlRequest {
    ControlRequest::LoadPopup { id, generation }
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
    let hint = row_with(&rows, CLOSE_HINT);
    let composer = row_with(&rows, "a draft");
    let footer = row_with(&rows, "openai:test-model");
    assert!(
        loading < hint && hint < composer && composer < footer && footer == rows.len() - 1,
        "{}",
        rows.join("\n")
    );
}

/// The pop-up draws "Loading..." while its load runs on the control
/// context, and the data the load reports is handed to it.
#[test]
fn an_opened_popup_shows_loading_until_its_data_is_handed_over() {
    let _forced = force_open_on_bare_command(PopupId::Mcp);
    let mut app = app();
    assert_eq!(send(&mut app, ".mcp"), None);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    row_with(&rows(&terminal), LOADING);
    let mut requests = app.take_control_requests();
    assert_eq!(requests, [load(PopupId::Mcp, 1)]);

    let msg = run_request(&mut app, requests.remove(0));
    assert!(
        matches!(
            msg,
            UiMsg::PopupLoaded {
                id: PopupId::Mcp,
                generation: 1,
                result: Ok(PopupData::Mcp(_)),
            }
        ),
        "{msg:?}"
    );
    assert!(app.popup_deliveries.is_empty());
    app.handle_msg(msg);
    assert_eq!(app.popup_deliveries, [(PopupId::Mcp, 1)]);
}

/// Of two loads for one pop-up only the newer is handed over, whichever
/// lands last; a stale failure is dropped as quietly as stale data.
#[test]
fn a_stale_load_that_lands_last_is_dropped() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.open_popup(PopupId::Mcp, None);
    assert_eq!(
        app.take_control_requests(),
        [load(PopupId::Mcp, 1), load(PopupId::Mcp, 2)]
    );
    app.handle_msg(mcp_loaded(2, Ok(())));
    app.handle_msg(mcp_loaded(1, Ok(())));
    app.handle_msg(mcp_loaded(1, Err("too slow")));
    assert_eq!(app.popup_deliveries, [(PopupId::Mcp, 2)]);
    assert!(notices(&app).is_empty(), "{:?}", notices(&app));
}

/// A sub-pop-up's load does not make its opener's stale, and data for a
/// pop-up no longer open is dropped.
#[test]
fn loads_are_kept_per_popup_and_dropped_once_it_closes() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.open_popup(PopupId::McpAdd, None);
    app.handle_msg(UiMsg::PopupLoaded {
        id: PopupId::McpAdd,
        generation: 2,
        result: Ok(PopupData::McpAdd(mcp_add::Data::default())),
    });
    app.handle_msg(mcp_loaded(1, Ok(())));
    assert_eq!(
        app.popup_deliveries,
        [(PopupId::McpAdd, 2), (PopupId::Mcp, 1)]
    );

    app.open_popup(PopupId::Tools, None);
    app.handle_msg(mcp_loaded(1, Ok(())));
    assert_eq!(app.popup_deliveries.len(), 2);
}

#[test]
fn a_failed_load_says_why() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.handle_msg(mcp_loaded(1, Err("no config")));
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
    assert_eq!(notices(&app), ["Cannot load the MCP servers: no config"]);
}

/// A loader that panics is reported like one that failed, so the
/// pop-up is not left loading with nothing said.
#[test]
fn a_load_that_panics_says_why() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let result = runtime.block_on(catch_popup_load::<PopupData>(async {
        panic!("the loader broke p4l")
    }));
    assert_eq!(
        result.as_ref().map(|_| ()),
        Err(&"pop-up load panicked: the loader broke p4l".to_string())
    );
    app.handle_msg(UiMsg::PopupLoaded {
        id: PopupId::Mcp,
        generation: 1,
        result,
    });
    assert_eq!(
        notices(&app),
        ["Cannot load the MCP servers: pop-up load panicked: the loader broke p4l"]
    );
}

/// Once the exit has begun there is no context to load from, so no
/// opening path opens a pop-up and each says why.
#[test]
fn with_no_control_context_opening_is_refused() {
    let _forced = force_open_on_bare_command(PopupId::Mcp);
    let mut app = app();
    app.control = None;
    assert_eq!(send(&mut app, ".mcp"), None);
    press(&mut app, KeyCode::Char('o'), KeyModifiers::ALT);
    press(&mut app, KeyCode::Char('t'), KeyModifiers::NONE);
    assert!(app.overlay.is_none());
    assert!(app.take_control_requests().is_empty());
    let refusal = "Pop-ups cannot open while the session is ending";
    assert!(
        notices(&app).iter().all(|notice| notice == refusal) && !notices(&app).is_empty(),
        "{:?}",
        notices(&app)
    );
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    row_with(&rows(&terminal), refusal);
}

/// `Open` replaces an area with another; a sub-pop-up opens over its
/// opener, and closing it gives the opener back.
#[test]
fn an_open_outcome_replaces_and_a_sub_popup_pops_back() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.apply_popup_outcome(PopupOutcome::Open {
        id: PopupId::Vault,
        filter: None,
    });
    assert_eq!(open_popups(&app), [PopupId::Vault]);
    assert!(app.overlay_stack.is_empty());
    for sub in [
        PopupId::SignIn,
        PopupId::McpAdd,
        PopupId::ClientAdd,
        PopupId::AgentVars,
    ] {
        app.apply_popup_outcome(PopupOutcome::Open {
            id: sub,
            filter: None,
        });
        assert_eq!(open_popups(&app), [sub, PopupId::Vault]);
        app.apply_popup_outcome(PopupOutcome::Close);
        assert_eq!(open_popups(&app), [PopupId::Vault], "{sub:?}");
    }
    app.apply_popup_outcome(PopupOutcome::Close);
    assert!(app.overlay.is_none());
}

/// A row's detail is loaded for the pop-up on top, and only the detail
/// asked for last is handed over.
#[test]
fn a_load_detail_outcome_loads_the_detail_of_that_row() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.take_control_requests();
    app.apply_popup_outcome(PopupOutcome::LoadDetail("github".to_string()));
    app.apply_popup_outcome(PopupOutcome::LoadDetail("jira".to_string()));
    let mut requests = app.take_control_requests();
    assert_eq!(
        requests,
        [
            ControlRequest::LoadDetail {
                id: PopupId::Mcp,
                key: "github".to_string(),
                generation: 2,
            },
            ControlRequest::LoadDetail {
                id: PopupId::Mcp,
                key: "jira".to_string(),
                generation: 3,
            },
        ]
    );
    let jira = run_request(&mut app, requests.remove(1));
    let github = run_request(&mut app, requests.remove(0));
    assert!(
        matches!(&jira, UiMsg::PopupDetailLoaded { key, result: Ok(PopupDetail::Mcp(_)), .. } if key == "jira"),
        "{jira:?}"
    );
    app.handle_msg(jira);
    app.handle_msg(github);
    assert_eq!(app.popup_deliveries, [(PopupId::Mcp, 3)]);

    app.apply_popup_outcome(PopupOutcome::LoadDetail("jira".to_string()));
    app.handle_msg(UiMsg::PopupDetailLoaded {
        id: PopupId::Mcp,
        key: "jira".to_string(),
        generation: 4,
        result: Err("server down".to_string()),
    });
    assert_eq!(
        notices(&app),
        ["Cannot load the details of 'jira': server down"]
    );
}

/// A detail asked for before the pop-up closed is not handed to the
/// one opened in its place.
#[test]
fn a_detail_asked_for_before_a_reopen_is_dropped() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.apply_popup_outcome(PopupOutcome::LoadDetail("github".to_string()));
    app.apply_popup_outcome(PopupOutcome::Close);
    app.open_popup(PopupId::Mcp, None);
    for result in [
        Ok(PopupDetail::Mcp(Default::default())),
        Err("server down".to_string()),
    ] {
        app.handle_msg(UiMsg::PopupDetailLoaded {
            id: PopupId::Mcp,
            key: "github".to_string(),
            generation: 2,
            result,
        });
    }
    assert!(app.popup_deliveries.is_empty());
    assert!(notices(&app).is_empty(), "{:?}", notices(&app));
}

/// `ToComposer` closes every pop-up and leaves the line in the composer
/// to edit.
#[test]
fn a_to_composer_outcome_closes_the_popups_and_fills_the_composer() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.open_popup(PopupId::McpAdd, None);
    let command = app.apply_popup_outcome(PopupOutcome::ToComposer(".mcp enable 'x'".to_string()));
    assert_eq!(command, None);
    assert!(app.overlay.is_none());
    assert!(app.overlay_stack.is_empty());
    assert_eq!(app.composer_text(), ".mcp enable 'x'");
}
