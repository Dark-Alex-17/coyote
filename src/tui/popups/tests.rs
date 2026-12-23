use super::*;
use crate::cli::McpAddLine;
use crate::config::{AppConfig, AppState, CommandPrefix, WorkingMode, paths};
use crate::events::Origin;
use crate::mcp::McpServersConfig;
use crate::mcp::manage::McpAddSpec;
use crate::prompt::{PromptAction, PromptAnswer, PromptMemory, PromptRequest, Prompter, Reach};
use crate::repl::parse_command;
use crate::testing::{TempLocalVault, TestConfigDirGuard};
use crate::tui::cells::Cell;
use crate::tui::control::{
    ControlRequest, TurnOutcome, catch_popup_load, spawn_control_request, spawn_detached_run,
};
use crate::tui::events::{Clock, ManualClock};
use crate::tui::rewind::rewind_barrier;
use crate::tui::sink::UiMsg;
use crate::tui::{App, Command, FooterInfo, LOAD_FAILED_HINT, Overlay};
use crossterm::event::{KeyCode, KeyModifiers};
use kit::BannerKind;
use kit::actions::{Action, ActionList, ActionListView};
use kit::detail::{DetailPane, DetailView};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use run::{
    ANOTHER_RUN, DetachedJob, EXITING, PopupJob, PopupRun, RunId, WAIT_FOR_REPLY, detached_blocked,
    result_banner, stay_blocked,
};
use serial_test::serial;
use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::mpsc;
use tokio::sync::mpsc::unbounded_channel;

const AREAS: [PopupId; 11] = [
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
    PopupId::Mesh,
];

fn app() -> App {
    app_under(CommandPrefix::Dot)
}

fn app_under(command_prefix: CommandPrefix) -> App {
    let config = Arc::new(AppConfig {
        highlight: false,
        save_shell_history: false,
        command_prefix,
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
    ControlRequest::LoadPopup {
        id,
        filter: None,
        generation,
    }
}

fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    rows(&terminal)
}

/// Why the pop-up on top failed to load, as it shows it.
fn shown_failure(app: &App) -> Option<&str> {
    app.popup_load_failure(app.top_popup()?)
}

/// Asks the pop-up on top to run `line`, a line that stays in the pop-up
/// and so must never be one the rewind picker stops at.
fn run_line(app: &mut App, line: &str) -> Option<Command> {
    assert_eq!(
        rewind_barrier(line, app.config.command_prefix, &app.macros, false),
        None,
        "{line}"
    );
    app.apply_popup_outcome(PopupOutcome::Run(PopupJob::Line(line.to_string())))
}

/// Starts a run of `line` from the pop-up on top as the loop would.
fn start_run(app: &mut App, line: &str) -> RunId {
    let Some(Command::RunPopup(run)) = run_line(app, line) else {
        panic!("no run of {line} was asked for");
    };
    app.begin_popup_run();
    run.id
}

fn result(output: &str, error: Option<&str>) -> (PopupId, String, Option<String>) {
    (PopupId::Mcp, output.to_string(), error.map(str::to_string))
}

/// Asks `req` as running action `run` would, handing back where the
/// answer arrives.
fn ask(app: &mut App, run: RunId, req: PromptRequest) -> mpsc::Receiver<PromptAnswer> {
    let (reply, answers) = mpsc::channel();
    app.handle_msg(UiMsg::PopupPrompt {
        run,
        req: Box::new(req),
        reply,
    });
    answers
}

fn question(action: PromptAction, text: &str) -> PromptRequest {
    PromptRequest::new(action, text, Origin::detached())
}

fn errors(app: &App) -> Vec<String> {
    app.transcript
        .cells()
        .iter()
        .filter_map(|cell| match cell {
            Cell::Error { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

/// Runs `line` from the MCP pop-up to `outcome` and hands back what the
/// pop-up got, checking the transcript got no cell for it.
fn run_to_result(line: &str, outcome: TurnOutcome) -> RunResult {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, line);
    let cells = app.transcript.len();
    app.end_popup_run(run, &outcome);
    assert_eq!(app.transcript.len(), cells);
    let [(PopupId::Mcp, output, error)] = app.popup_results.as_slice() else {
        panic!("the pop-up got {:?}", app.popup_results);
    };
    RunResult {
        output: output.clone(),
        error: error.clone(),
        cancelled: false,
    }
}

/// A detail pane showing `result`'s banner, drawn at `width` by `height`.
fn banner_screen(result: &RunResult, width: u16, height: u16) -> Vec<String> {
    let mut pane = DetailPane::new("filesystem");
    pane.set_banner(result_banner(result));
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            frame.render_widget(
                DetailView {
                    pane: &mut pane,
                    actions: None,
                    theme: &Theme::fallback(true),
                },
                frame.area(),
            );
        })
        .unwrap();
    rows(&terminal)
}

/// A pop-up's actions with `cx` as App hands it: a Stay action that
/// runs on the context, and a key the pop-up handles itself.
fn stay_actions(cx: &PopupCx) -> ActionList {
    ActionList::new(vec![
        Action {
            command: Some(".info".to_string()),
            disabled: stay_blocked(cx).map(str::to_string),
            ..Action::new("i", "show info")
        },
        Action::new("Esc", "close"),
    ])
}

/// The Stay action is drawn faded with `reason` and its key fires
/// nothing; the snapshots are named after `name`.
fn assert_stay_disabled(cx: &PopupCx, reason: &str, name: &str) {
    let actions = stay_actions(cx);
    assert_eq!(actions.fire(PopupKey::Act('i')), None);
    let theme = Theme::fallback(true);
    for (width, height) in [(120, 36), (80, 24)] {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    ActionListView {
                        actions: &actions,
                        theme: &theme,
                    },
                    frame.area(),
                );
            })
            .unwrap();
        let rows = rows(&terminal);
        let y = row_with(&rows, &format!("show info: {reason}"));
        let buffer = terminal.backend().buffer();
        let faded = theme.faded.add_modifier;
        assert!(!faded.is_empty());
        let y = u16::try_from(y).unwrap();
        assert!(buffer[(0, y)].modifier.contains(faded));
        assert!(buffer[(9, y)].modifier.contains(faded));
        insta::assert_snapshot!(
            format!("popup_stay_disabled_{name}_{width}x{height}"),
            rows.join("\n")
        );
    }
}

#[test]
fn each_area_command_names_its_popup() {
    let names = [
        "mcp", "tool", "skill", "vault", "client", "model", "role", "rag", "session", "agent",
        "mesh",
    ];
    for (name, id) in names.into_iter().zip(AREAS) {
        assert_eq!(PopupId::from_command(name), Some(id), "{name}");
    }
    for name in ["", "keys", "threads", "sessions", "mcp enable x", "MCP"] {
        assert_eq!(PopupId::from_command(name), None, "{name:?}");
    }
}

#[test]
fn a_bare_models_opens_the_models_popup_like_model() {
    for line in [".model", ".models"] {
        let mut app = app();
        assert_eq!(send(&mut app, line), None, "{line}");
        assert_eq!(open_popups(&app), [PopupId::Models], "{line}");
    }
}

#[test]
fn only_areas_open_on_a_bare_command() {
    for id in AREAS {
        assert!(id.opens_on_bare_command(), "{id:?}");
    }
    for id in [
        PopupId::SignIn,
        PopupId::McpAdd,
        PopupId::ClientAdd,
        PopupId::AgentVars,
    ] {
        assert!(!id.opens_on_bare_command(), "{id:?}");
    }
}

#[test]
fn a_bare_command_opens_the_popup() {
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
    for (name, id) in BARE_COMMANDS {
        let mut app = app();
        let with_argument = format!(".{name} x");
        assert_eq!(
            send(&mut app, &with_argument),
            submitted(&with_argument),
            "{with_argument}"
        );
        assert!(app.overlay.is_none(), "{with_argument}");
        assert_eq!(send(&mut app, &format!(".{name}")), None, "{name}");
        assert_eq!(open_popups(&app), [id], "{name}");
    }
}

#[test]
fn a_macro_named_like_the_command_runs_instead() {
    let mut app = app();
    app.macros = vec![("mcp".to_string(), String::new())];
    assert_eq!(send(&mut app, ".mcp"), submitted(".mcp"));
    assert!(app.overlay.is_none());
}

#[test]
fn every_close_key_closes_the_popup_back_to_the_composer() {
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

/// Opens `id` over the pop-up on top, as its opener does.
fn open_over(app: &mut App, id: PopupId, filter: Option<String>) {
    app.apply_popup_outcome(PopupOutcome::Open { id, filter });
}

/// Runs the load the open `id` asked for, as the loop does, and hands
/// its result over.
fn finish_load(app: &mut App, id: PopupId) {
    let request = app
        .take_control_requests()
        .into_iter()
        .find(|request| matches!(request, ControlRequest::LoadPopup { id: asked, .. } if *asked == id))
        .expect("the pop-up loads");
    let loaded = run_request(app, request);
    app.handle_msg(loaded);
}

/// The start of every opener's bottom border, where its hints begin.
const OPENER_HINTS: &str = "└ ↑↓ move"; // debris-exempt: the arrows are the drawn hint

/// What a sub-pop-up and its opener show: the opener's title, the
/// sub-pop-up's title, a line of its body and the first of its hints.
struct SubPopupLook {
    opener: &'static str,
    title: &'static str,
    body: &'static str,
    hint: &'static str,
    snapshot: &'static str,
}

/// The rows of the sub-pop-up's top border and bottom border, asserting
/// its body shows between them.
fn sub_popup_box(rows: &[String], look: &SubPopupLook) -> (usize, usize) {
    let top = row_with(rows, &format!(" {} ", look.title));
    let body = row_with(rows, look.body);
    let bottom = row_with(rows, &format!("└ {}", look.hint));
    assert!(
        top < body && body < bottom,
        "the body is not inside the box:\n{}",
        rows.join("\n")
    );
    (top, bottom)
}

/// The sub-pop-up shows over its opener at 120x36, the opener's top and
/// bottom border rows whole around it, and readable at 80x24; Esc then
/// gives back the opener as `opener_alone` drew it.
fn assert_drawn_over(app: &mut App, opener_alone: &[String], look: &SubPopupLook) {
    let rows = screen(app, 120, 36);
    let (top, bottom) = sub_popup_box(&rows, look);
    assert!(
        row_with(&rows, &format!("┌ {} ", look.opener)) < top
            && bottom < row_with(&rows, OPENER_HINTS),
        "the box breaks the opener's border:\n{}",
        rows.join("\n")
    );
    insta::assert_snapshot!(format!("{}_120x36", look.snapshot), rows.join("\n"));
    let rows = screen(app, 80, 24);
    sub_popup_box(&rows, look);
    insta::assert_snapshot!(format!("{}_80x24", look.snapshot), rows.join("\n"));
    press(app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(screen(app, 120, 36), opener_alone);
}

fn agents_opened() -> App {
    let mut app = app();
    app.open_popup(PopupId::Agents, None);
    app.take_control_requests();
    app.handle_msg(UiMsg::PopupLoaded {
        id: PopupId::Agents,
        generation: 1,
        result: Ok(PopupData::Agents(agents::Data::default())),
    });
    app
}

fn mcp_opened() -> App {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.take_control_requests();
    app.handle_msg(mcp_loaded(1, Ok(())));
    app
}

fn clients_opened() -> App {
    let mut app = app();
    app.open_popup(PopupId::Clients, None);
    app.take_control_requests();
    app.handle_msg(UiMsg::PopupLoaded {
        id: PopupId::Clients,
        generation: 1,
        result: Ok(PopupData::Clients(clients::Data::default())),
    });
    app
}

fn writer_target() -> String {
    agents::StartTarget {
        agent: "writer".to_string(),
        session: None,
    }
    .to_filter()
}

#[test]
#[serial]
fn the_agent_start_form_draws_over_the_agents_popup() {
    let _guard = TestConfigDirGuard::new("popup-agent-vars-over-agents");
    std::fs::create_dir_all(paths::agents_data_dir().join("writer")).unwrap();
    std::fs::write(
        paths::agent_config_file("writer"),
        "name: writer\ndescription: Drafts posts\ninstructions: hi\n\
         variables:\n  - name: audience\n    description: who reads it\n\
         \x20 - name: tone\n    description: how it sounds\n    default: friendly\n",
    )
    .unwrap();
    let mut app = agents_opened();
    let opener_alone = screen(&mut app, 120, 36);
    open_over(&mut app, PopupId::AgentVars, Some(writer_target()));
    finish_load(&mut app, PopupId::AgentVars);
    assert_drawn_over(
        &mut app,
        &opener_alone,
        &SubPopupLook {
            opener: "Agents",
            title: "Start writer: new session",
            body: "audience *",
            hint: "Tab next",
            snapshot: "agent_vars_over_agents",
        },
    );
    assert_eq!(open_popups(&app), [PopupId::Agents]);
}

#[test]
fn the_mcp_add_form_draws_over_the_mcp_popup() {
    let mut app = mcp_opened();
    let opener_alone = screen(&mut app, 120, 36);
    open_over(&mut app, PopupId::McpAdd, None);
    app.handle_msg(UiMsg::PopupLoaded {
        id: PopupId::McpAdd,
        generation: 2,
        result: Ok(PopupData::McpAdd(mcp_add::Data::default())),
    });
    assert_drawn_over(
        &mut app,
        &opener_alone,
        &SubPopupLook {
            opener: "MCP servers",
            title: "Add an MCP server",
            body: "Name *",
            hint: "Tab next",
            snapshot: "mcp_add_over_mcp",
        },
    );
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
}

#[test]
fn the_client_add_draws_over_the_clients_popup() {
    let mut app = clients_opened();
    let opener_alone = screen(&mut app, 120, 36);
    open_over(&mut app, PopupId::ClientAdd, None);
    finish_load(&mut app, PopupId::ClientAdd);
    assert_drawn_over(
        &mut app,
        &opener_alone,
        &SubPopupLook {
            opener: "Clients",
            title: "Add a client: provider",
            body: "openai-compatible",
            hint: "type to filter",
            snapshot: "client_add_over_clients",
        },
    );
    assert_eq!(open_popups(&app), [PopupId::Clients]);
}

/// A sub-pop-up still loading clears only its loading line, so its
/// opener shows around it at either size.
#[test]
fn a_loading_sub_popup_keeps_its_opener_in_sight() {
    for sub in [PopupId::AgentVars, PopupId::McpAdd, PopupId::ClientAdd] {
        let (mut app, filter, opener) = match sub {
            PopupId::AgentVars => (agents_opened(), Some(writer_target()), "Agents"),
            PopupId::McpAdd => (mcp_opened(), None, "MCP servers"),
            _ => (clients_opened(), None, "Clients"),
        };
        open_over(&mut app, sub, filter);
        for (width, height) in [(120, 36), (80, 24)] {
            let rows = screen(&mut app, width, height);
            let loading = row_with(&rows, LOADING);
            assert!(
                row_with(&rows, &format!("┌ {opener} ")) < loading
                    && loading < row_with(&rows, OPENER_HINTS),
                "the loading line is not inside the opener at {width}x{height}:\n{}",
                rows.join("\n")
            );
        }
    }
}

/// The pop-up covers the transcript's rows only: the hint row, the
/// composer and the footer are drawn under it as usual.
#[test]
fn the_popup_covers_only_the_transcript() {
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

/// The agent start form's load carries the agent and session it opened
/// for, so only that agent is read; another pop-up's load carries none.
#[test]
fn the_start_form_load_carries_the_agent_it_opened_for() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, Some("filesystem".to_string()));
    app.open_popup(PopupId::AgentVars, Some("writer\nlaunch-blog".to_string()));
    assert_eq!(
        app.take_control_requests(),
        [
            load(PopupId::Mcp, 1),
            ControlRequest::LoadPopup {
                id: PopupId::AgentVars,
                filter: Some("writer\nlaunch-blog".to_string()),
                generation: 2,
            },
        ]
    );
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
fn a_failed_load_says_why_inside_the_popup() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.handle_msg(mcp_loaded(1, Err("no config")));
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
    assert!(notices(&app).is_empty(), "{:?}", notices(&app));
    let rows = screen(&mut app, 80, 24);
    let reason = row_with(&rows, "Cannot load the MCP servers: no config");
    let hint = row_with(&rows, LOAD_FAILED_HINT);
    assert!(reason < hint, "{}", rows.join("\n"));
    assert!(
        !rows.iter().any(|row| row.contains(LOADING)),
        "{}",
        rows.join("\n")
    );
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
        shown_failure(&app),
        Some("Cannot load the MCP servers: pop-up load panicked: the loader broke p4l")
    );
}

/// Once the exit has begun there is no context to load from, so no
/// opening path opens a pop-up and each says why.
#[test]
fn with_no_control_context_opening_is_refused() {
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

/// `r` loads a failed pop-up again under a new generation and shows the
/// loading line until it lands; the failed load's late data is dropped.
#[test]
fn r_loads_a_failed_popup_again() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.take_control_requests();
    app.handle_msg(mcp_loaded(1, Err("no config")));
    assert_eq!(
        press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE),
        None
    );
    assert_eq!(app.take_control_requests(), [load(PopupId::Mcp, 2)]);
    assert_eq!(shown_failure(&app), None);
    let rows = screen(&mut app, 80, 24);
    row_with(&rows, LOADING);
    assert!(!rows.iter().any(|row| row.contains(LOAD_FAILED_HINT)));

    app.handle_msg(mcp_loaded(1, Ok(())));
    assert!(app.popup_deliveries.is_empty());
    app.handle_msg(mcp_loaded(2, Err("still no config")));
    assert_eq!(
        shown_failure(&app),
        Some("Cannot load the MCP servers: still no config")
    );
    press(&mut app, KeyCode::Char('r'), KeyModifiers::NONE);
    app.handle_msg(mcp_loaded(3, Ok(())));
    assert_eq!(app.popup_deliveries, [(PopupId::Mcp, 3)]);
    assert_eq!(shown_failure(&app), None);
    assert!(notices(&app).is_empty(), "{:?}", notices(&app));
}

/// A sub-pop-up keeps its failed load apart from its opener's; Esc closes
/// each, and an area opened in their place starts clean.
#[test]
fn each_open_popup_keeps_its_own_failed_load() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.open_popup(PopupId::McpAdd, None);
    app.handle_msg(UiMsg::PopupLoaded {
        id: PopupId::McpAdd,
        generation: 2,
        result: Err("no form".to_string()),
    });
    app.handle_msg(mcp_loaded(1, Err("no config")));
    assert_eq!(
        shown_failure(&app),
        Some("Cannot load the new MCP server form: no form")
    );
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
    assert_eq!(
        shown_failure(&app),
        Some("Cannot load the MCP servers: no config")
    );
    app.open_popup(PopupId::Tools, None);
    assert!(app.popup_load_failures.is_empty());
    app.open_popup(PopupId::Mcp, None);
    app.handle_msg(mcp_loaded(4, Err("no config")));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert!(app.overlay.is_none());
    assert!(app.popup_load_failures.is_empty());
}

#[test]
fn popup_load_failed_snapshots() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.handle_msg(mcp_loaded(
        1,
        Err("cannot read mcp.json: permission denied (os error 13)"),
    ));
    for (width, height) in [(120, 36), (80, 24)] {
        let rows = screen(&mut app, width, height);
        let hint = &rows[row_with(&rows, LOAD_FAILED_HINT)];
        assert_eq!(hint.trim(), LOAD_FAILED_HINT, "the hint row is cut");
        insta::assert_snapshot!(
            format!("popup_load_failed_{width}x{height}"),
            rows.join("\n")
        );
    }
}

/// A Stay action's output goes to the pop-up that ran it, with no cell
/// in the transcript, and the pop-up loads its data again.
#[test]
fn a_stay_action_reports_to_its_popup_and_leaves_no_cell() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.take_control_requests();
    let Some(Command::RunPopup(run)) = run_line(&mut app, ".info") else {
        panic!("the action did not run");
    };
    assert_eq!(run.id, RunId(1));
    assert!(matches!(&run.job, PopupJob::Line(line) if line == ".info"));
    app.begin_popup_run();
    let cells = app.transcript.len();
    app.end_popup_run(
        run.id,
        &TurnOutcome {
            captured: "model  openai:test-model\n".to_string(),
            ..TurnOutcome::default()
        },
    );
    assert_eq!(
        app.popup_results,
        [result("model  openai:test-model", None)]
    );
    assert_eq!(app.transcript.len(), cells);
    assert!(app.turn.is_none());
    assert_eq!(app.take_control_requests(), [load(PopupId::Mcp, 2)]);
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
}

/// An action that fails hands its error to the pop-up as plain text.
#[test]
fn a_failed_stay_action_reports_its_error_to_its_popup() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".mcp disable 'filesystem'");
    app.end_popup_run(
        run,
        &TurnOutcome {
            error: Some("\x1b[31mNo MCP server named 'filesystem'\x1b[0m".to_string()),
            ..TurnOutcome::default()
        },
    );
    assert_eq!(
        app.popup_results,
        [result("", Some("No MCP server named 'filesystem'"))]
    );
    assert!(errors(&app).is_empty(), "{:?}", errors(&app));
}

/// A Leave action closes every pop-up and runs its line as a command.
#[test]
fn a_leave_action_closes_the_popups_and_runs_its_line_as_a_command() {
    let mut app = app();
    app.open_popup(PopupId::Sessions, None);
    app.open_popup(PopupId::AgentVars, None);
    let command = app.apply_popup_outcome(PopupOutcome::Leave(".session 'parser-fix'".to_string()));
    assert_eq!(
        command,
        Some(Command::RunLine(".session 'parser-fix'".to_string()))
    );
    assert!(app.overlay.is_none());
    assert!(app.overlay_stack.is_empty());
}

/// The lines the Leave producers build, in the spelling each uses, with
/// the command each names.
const LEAVE_LINES: [(&str, &str); 9] = [
    (".agent triage", "agent triage"),
    (".model openai:o3", "model openai:o3"),
    (".role reviewer", "role reviewer"),
    (".rag project-docs", "rag project-docs"),
    ("/session parser-fix", "session parser-fix"),
    ("/exit session", "exit session"),
    ("/skill review", "skill review"),
    (".agent triage s1 tone=dry", "agent triage s1 tone=dry"),
    (".edit mcp-config", "edit mcp-config"),
];

/// Whatever sigil a producer used, a Leave line runs as a `.` command
/// under every prefix, which the dispatcher parses under the dot prefix.
#[test]
fn a_leave_line_runs_as_a_dot_command_under_every_prefix() {
    for prefix in [
        CommandPrefix::Dot,
        CommandPrefix::Slash,
        CommandPrefix::Both,
    ] {
        for (left, command) in LEAVE_LINES {
            let mut app = app_under(prefix);
            app.open_popup(PopupId::Agents, None);
            let expected = format!(".{command}");
            assert_eq!(
                app.apply_popup_outcome(PopupOutcome::Leave(left.to_string())),
                Some(Command::RunLine(expected.clone())),
                "{prefix}: {left}"
            );
            assert!(
                parse_command(&expected, CommandPrefix::Dot).is_some(),
                "{prefix}: {expected}"
            );
        }
    }
}

/// A pop-up's line run is put in `.` form too, whatever sigil its
/// producer used, so it parses under the dot prefix it runs under.
#[test]
fn a_line_run_is_put_in_dot_form_under_the_slash_prefix() {
    let mut app = app_under(CommandPrefix::Slash);
    app.open_popup(PopupId::Clients, None);
    let Some(Command::RunPopup(PopupRun {
        job: PopupJob::Line(line),
        ..
    })) = app.apply_popup_outcome(PopupOutcome::Run(PopupJob::Line(
        "/authenticate openai".to_string(),
    )))
    else {
        panic!("the line did not run");
    };
    assert_eq!(line, ".authenticate openai");
    assert!(parse_command(&line, CommandPrefix::Dot).is_some());
}

/// While a reply runs the context is away, so actions are refused with
/// the reason and the pop-up stays open.
#[test]
fn actions_wait_for_the_reply_to_finish() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.begin_turn("explain", false);
    assert_eq!(run_line(&mut app, ".info"), None);
    assert_eq!(
        app.apply_popup_outcome(PopupOutcome::Leave(".model 'openai:o3'".to_string())),
        None
    );
    assert_eq!(
        app.popup_results,
        [
            result("", Some(WAIT_FOR_REPLY)),
            result("", Some(WAIT_FOR_REPLY))
        ]
    );
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
    assert!(app.popup_run.is_none());
}

/// One action runs at a time; the next can start once it has reported.
#[test]
fn another_action_waits_for_the_running_one() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let first = start_run(&mut app, ".info");
    assert_eq!(run_line(&mut app, ".info role"), None);
    assert_eq!(
        app.apply_popup_outcome(PopupOutcome::Leave(".model 'openai:o3'".to_string())),
        None
    );
    assert_eq!(
        app.popup_results,
        [result("", Some(ANOTHER_RUN)), result("", Some(ANOTHER_RUN))]
    );
    app.end_popup_run(first, &TurnOutcome::default());
    assert!(matches!(
        run_line(&mut app, ".info role"),
        Some(Command::RunPopup(run)) if run.id == RunId(2)
    ));
}

/// A run the loop had no context for because a reply took it is refused
/// like one asked for during a reply, and frees the pop-up for the next.
#[test]
fn a_run_the_loop_could_not_start_waits_for_the_reply() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let Some(Command::RunPopup(run)) = run_line(&mut app, ".info") else {
        panic!("the action did not run");
    };
    app.begin_turn("explain", false);
    app.popup_run_not_started(run.id);
    assert_eq!(app.popup_results, [result("", Some(WAIT_FOR_REPLY))]);
    assert!(app.popup_run.is_none());
}

/// A run the loop had no context for because the exit took it frees the
/// pop-up without telling it to wait.
#[test]
fn a_run_the_exit_took_the_context_from_hands_no_reason() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let Some(Command::RunPopup(run)) = run_line(&mut app, ".info") else {
        panic!("the action did not run");
    };
    app.popup_run_not_started(run.id);
    assert!(app.popup_results.is_empty());
    assert!(app.popup_run.is_none());
}

/// While a reply runs, the context App hands the pop-up disables its
/// Stay actions with the reason.
#[test]
fn popup_stay_disabled_during_a_turn_snapshots() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.begin_turn("explain", false);
    let cx = app.popup_cx();
    assert_eq!(stay_blocked(&cx), Some(WAIT_FOR_REPLY));
    assert_stay_disabled(&cx, WAIT_FOR_REPLY, "turn");
}

/// While another action runs, the context App hands the pop-up disables
/// its Stay actions with the reason.
#[test]
fn popup_stay_disabled_during_a_run_snapshots() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    start_run(&mut app, ".info");
    let cx = app.popup_cx();
    assert_eq!(stay_blocked(&cx), Some(ANOTHER_RUN));
    assert_stay_disabled(&cx, ANOTHER_RUN, "run");
}

/// Between turns with nothing running, a Stay action fires.
#[test]
fn an_idle_popup_leaves_stay_actions_enabled() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let cx = app.popup_cx();
    assert_eq!(stay_blocked(&cx), None);
    assert_eq!(
        stay_actions(&cx)
            .fire(PopupKey::Act('i'))
            .and_then(|action| action.command.as_deref()),
        Some(".info")
    );
}

/// An app whose MCP pop-up loads one server, left out for a missing
/// secret, so its row has a Stay action. The guard keeps any mcp.json
/// outside the test from adding rows.
fn app_with_mcp_server() -> (App, TestConfigDirGuard) {
    let guard = TestConfigDirGuard::new("popup-stay-mcp");
    let mut app = app();
    let blocked = BTreeMap::from([("sqlite".to_string(), vec!["SQLITE_DB_PATH".to_string()])]);
    app.control = Some(Arc::new(RequestContext::new(
        Arc::new(AppState {
            mcp_config: Some(McpServersConfig {
                blocked,
                ..McpServersConfig::default()
            }),
            ..AppState::test_default()
        }),
        WorkingMode::Repl,
    )));
    (app, guard)
}

/// Opens pop-up `id` and hands it data with a Stay action as the loop
/// would, then draws it once so it knows the screen's width.
fn open_with_stay_action(app: &mut App, id: PopupId) {
    app.open_popup(id, None);
    let mut requests = app.take_control_requests();
    let msg = match id {
        PopupId::Vault => UiMsg::PopupLoaded {
            id,
            generation: 1,
            result: Ok(PopupData::Vault(vault::Data::default())),
        },
        PopupId::Tools => UiMsg::PopupLoaded {
            id,
            generation: 1,
            result: Ok(PopupData::Tools(tools::Data::with_built_in_tool(
                "execute_command",
            ))),
        },
        PopupId::Skills => UiMsg::PopupLoaded {
            id,
            generation: 1,
            result: Ok(PopupData::Skills(skills::Data::with_skill("alpha"))),
        },
        _ => run_request(app, requests.remove(0)),
    };
    app.handle_msg(msg);
    screen(app, 120, 36);
}

/// The Stay action `label` shows on the pop-up's screen, disabled with
/// `reason` when there is one.
fn assert_stay_shown(app: &mut App, label: &str, reason: Option<&str>) {
    let rows = screen(app, 120, 36).join("\n");
    let shown = match reason {
        Some(reason) => format!("{label}: {reason}"),
        None => format!("{label} (."),
    };
    assert!(rows.contains(&shown), "{rows}");
    for blocked in [WAIT_FOR_REPLY, ANOTHER_RUN] {
        assert_eq!(rows.contains(blocked), reason == Some(blocked), "{rows}");
    }
}

const STAY_LABELS: [(PopupId, &str); 5] = [
    (PopupId::Mcp, "enable"),
    (PopupId::Tools, "toggle"),
    (PopupId::Vault, "add a secret"),
    (PopupId::Skills, "load"),
    (PopupId::Rags, "new RAG"),
];

/// What a reply running does to each Stay action: one that needs the
/// context waits for it, and the vault's writes, which run without it,
/// stay enabled.
const DURING_A_TURN: [(PopupId, &str, Option<&str>); 5] = [
    (PopupId::Mcp, "enable", Some(WAIT_FOR_REPLY)),
    (PopupId::Tools, "toggle", Some(WAIT_FOR_REPLY)),
    (PopupId::Vault, "add a secret", None),
    (PopupId::Skills, "load", Some(WAIT_FOR_REPLY)),
    (PopupId::Rags, "new RAG", Some(WAIT_FOR_REPLY)),
];

/// A pop-up open when a reply starts shows its Stay actions that need the
/// context disabled with no key pressed, and enabled again once the reply
/// ends.
#[test]
#[serial]
fn stay_actions_follow_a_turn_without_a_key() {
    for (id, label, reason) in DURING_A_TURN {
        let (mut app, _config) = app_with_mcp_server();
        open_with_stay_action(&mut app, id);
        assert_stay_shown(&mut app, label, None);
        app.begin_turn("explain", false);
        assert_stay_shown(&mut app, label, reason);
        app.end_turn(false, &TurnOutcome::default());
        assert_stay_shown(&mut app, label, None);
    }
}

/// A pop-up opened while a reply runs shows its Stay actions that need
/// the context disabled before any key.
#[test]
#[serial]
fn a_popup_opened_during_a_turn_shows_its_stay_actions_disabled() {
    for (id, label, reason) in DURING_A_TURN {
        let (mut app, _config) = app_with_mcp_server();
        app.begin_turn("explain", false);
        open_with_stay_action(&mut app, id);
        assert_stay_shown(&mut app, label, reason);
    }
}

/// A pop-up's Stay actions are disabled while its action runs and
/// enabled again once the action reports, with no key pressed.
#[test]
#[serial]
fn stay_actions_follow_a_popup_run_without_a_key() {
    for (id, label) in STAY_LABELS {
        let (mut app, _config) = app_with_mcp_server();
        open_with_stay_action(&mut app, id);
        let run = start_run(&mut app, ".info");
        assert_stay_shown(&mut app, label, Some(ANOTHER_RUN));
        app.end_popup_run(run, &TurnOutcome::default());
        assert_stay_shown(&mut app, label, None);
    }
}

/// A pop-up's Stay actions are enabled again with no key pressed when the
/// loop drops its action before starting it.
#[test]
#[serial]
fn stay_actions_follow_a_dropped_popup_run_without_a_key() {
    for (id, label) in STAY_LABELS {
        let (mut app, _config) = app_with_mcp_server();
        open_with_stay_action(&mut app, id);
        let Some(Command::RunPopup(run)) = run_line(&mut app, ".info") else {
            panic!("the action did not run");
        };
        assert_stay_shown(&mut app, label, Some(ANOTHER_RUN));
        app.popup_run_not_started(run.id);
        assert_stay_shown(&mut app, label, None);
    }
}

/// A pop-up covered by another when a reply starts shows its Stay actions
/// disabled once uncovered, with no key pressed.
#[test]
#[serial]
fn a_covered_popup_learns_of_a_turn() {
    let (mut app, _config) = app_with_mcp_server();
    open_with_stay_action(&mut app, PopupId::Mcp);
    app.apply_popup_outcome(PopupOutcome::Open {
        id: PopupId::McpAdd,
        filter: None,
    });
    assert_eq!(open_popups(&app), [PopupId::McpAdd, PopupId::Mcp]);
    app.begin_turn("explain", false);
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
    assert_stay_shown(&mut app, "enable", Some(WAIT_FOR_REPLY));
}

/// With the pop-up that ran it closed, an action's output and error land
/// in the transcript the way a turn's do.
#[test]
fn with_its_popup_closed_an_action_reports_to_the_transcript() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".mcp enable 'github'");
    app.apply_popup_outcome(PopupOutcome::Close);
    app.take_control_requests();
    app.end_popup_run(
        run,
        &TurnOutcome {
            captured: "Enabled 'github'\n".to_string(),
            error: Some("Restart failed".to_string()),
            ..TurnOutcome::default()
        },
    );
    assert!(app.popup_results.is_empty());
    assert_eq!(notices(&app), ["Enabled 'github'"]);
    assert_eq!(errors(&app), ["Restart failed"]);
    assert!(app.take_control_requests().is_empty());
}

/// A detached action that ends mid-reply with its pop-up closed cuts the
/// reply, so the rest of the reply streams below its notice and error.
#[test]
fn a_detached_report_lands_between_the_parts_of_a_streaming_reply() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.begin_turn("explain", false);
    app.handle_msg(UiMsg::TextDelta("First part.\n".to_string()));
    let (id, _) = detached_run(app.apply_popup_outcome(PopupOutcome::Run(idle_job())));
    app.apply_popup_outcome(PopupOutcome::Close);
    app.finish_popup_run(
        id,
        &TurnOutcome {
            captured: "Added 'notes'\n".to_string(),
            error: Some("Restart failed".to_string()),
            ..TurnOutcome::default()
        },
    );
    app.handle_msg(UiMsg::TextDelta("Second part.".to_string()));

    let tail: Vec<String> = app.transcript.cells()[app.transcript.len() - 4..]
        .iter()
        .map(|cell| match cell {
            Cell::Assistant { source, .. } => format!("reply: {source}"),
            Cell::Notice { text, .. } => format!("notice: {text}"),
            Cell::Error { text, .. } => format!("error: {text}"),
            _ => "another cell".to_string(),
        })
        .collect();
    assert_eq!(
        tail,
        [
            "reply: First part.\n",
            "notice: Added 'notes'",
            "error: Restart failed",
            "reply: Second part.",
        ]
    );
}

/// A field a running action asks for shows inside its pop-up, which stays
/// open, and takes the typed answer.
#[test]
fn a_question_from_a_stay_action_is_answered_inside_the_popup() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".mcp auth 'github'");
    let answers = ask(
        &mut app,
        run,
        question(PromptAction::Password, "Value of 'GITHUB_TOKEN'"),
    );
    assert!(app.prompts.is_empty());
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
    for c in ['s', 'q', 'x'] {
        press(&mut app, KeyCode::Char(c), KeyModifiers::NONE);
    }
    press(&mut app, KeyCode::Backspace, KeyModifiers::NONE);
    let rows = screen(&mut app, 80, 24);
    row_with(&rows, "Value of 'GITHUB_TOKEN'");
    row_with(&rows, "> **");
    assert!(
        !rows.iter().any(|row| row.contains("sq")),
        "{}",
        rows.join("\n")
    );
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(answers.try_recv(), Ok(PromptAnswer::Text("sq".to_string())));
    assert!(app.popup_question.is_none());
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
}

/// A confirm or a select is a choice over the pop-up; Esc cancels it
/// without closing the pop-up.
#[test]
fn a_choice_from_a_stay_action_is_answered_inside_the_popup() {
    let mut app = app();
    app.open_popup(PopupId::Clients, None);
    let run = start_run(&mut app, ".info");
    let answers = ask(
        &mut app,
        run,
        question(PromptAction::Confirm, "Remove 'work'?"),
    );
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(answers.try_recv(), Ok(PromptAnswer::Confirmed(false)));

    let answers = ask(
        &mut app,
        run,
        PromptRequest {
            options: vec!["openai".to_string(), "claude".to_string()],
            ..question(PromptAction::Select, "Provider")
        },
    );
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        answers.try_recv(),
        Ok(PromptAnswer::Selected("claude".to_string()))
    );

    let answers = ask(&mut app, run, question(PromptAction::Input, "Name"));
    press(&mut app, KeyCode::Esc, KeyModifiers::NONE);
    assert_eq!(answers.try_recv(), Ok(PromptAnswer::Cancelled));
    assert_eq!(open_popups(&app), [PopupId::Clients]);
    assert!(app.prompts.is_empty());
}

/// The client add asks an input in its own form, where the keys typed
/// reach it; a confirm still shows over the form, and closing the form
/// leaves the question it holds unanswered.
#[test]
fn the_client_add_asks_its_inputs_in_its_form() {
    let mut app = app();
    app.open_popup(PopupId::Clients, None);
    app.apply_popup_outcome(PopupOutcome::Open {
        id: PopupId::ClientAdd,
        filter: None,
    });
    let request = app
        .take_control_requests()
        .into_iter()
        .find(|request| {
            matches!(
                request,
                ControlRequest::LoadPopup {
                    id: PopupId::ClientAdd,
                    ..
                }
            )
        })
        .expect("the client add loads");
    let loaded = run_request(&mut app, request);
    app.handle_msg(loaded);
    type_keys(&mut app, "openai-comp");
    let (run, _job) = detached_run(press(&mut app, KeyCode::Enter, KeyModifiers::NONE));

    let answers = ask(
        &mut app,
        run,
        question(PromptAction::Input, "API Base (required):"),
    );
    assert!(app.popup_question.is_none());
    assert!(app.prompts.is_empty());
    type_keys(&mut app, "http://lab/v1");
    let rows = screen(&mut app, 120, 36);
    row_with(&rows, "API Base (required):");
    row_with(&rows, "http://lab/v1");
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(
        answers.try_recv(),
        Ok(PromptAnswer::Text("http://lab/v1".to_string()))
    );

    let confirm = ask(
        &mut app,
        run,
        question(
            PromptAction::Confirm,
            "Set `lab:llama3.3` as the default model?",
        ),
    );
    assert!(app.popup_question.is_some());
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert_eq!(confirm.try_recv(), Ok(PromptAnswer::Confirmed(false)));

    let pending = ask(
        &mut app,
        run,
        question(PromptAction::Input, "LLMs to add (required):"),
    );
    app.apply_popup_outcome(PopupOutcome::Close);
    assert_eq!(open_popups(&app), [PopupId::Clients]);
    assert_eq!(pending.try_recv(), Err(mpsc::TryRecvError::Disconnected));
    assert!(app.prompts.is_empty());
}

#[test]
fn popup_question_snapshots() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".info");
    let _answers = ask(
        &mut app,
        run,
        PromptRequest {
            options: vec![
                "openai".to_string(),
                "claude".to_string(),
                "gemini".to_string(),
            ],
            ..question(PromptAction::Select, "Which provider does 'work' use?")
        },
    );
    for (width, height) in [(120, 36), (80, 24)] {
        let rows = screen(&mut app, width, height);
        insta::assert_snapshot!(format!("popup_question_{width}x{height}"), rows.join("\n"));
    }
}

/// A question whose pop-up has closed, or one a pop-up does not ask, is
/// asked in the modal instead.
#[test]
fn the_modal_asks_what_a_popup_cannot() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".info");
    let _answers = ask(&mut app, run, question(PromptAction::Input, "Name"));
    press(&mut app, KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert!(app.overlay.is_none());
    assert!(app.popup_question.is_none());
    assert_eq!(app.prompts.len(), 1);

    let _late = ask(&mut app, run, question(PromptAction::Confirm, "Again?"));
    assert_eq!(app.prompts.len(), 2);

    let mut app = self::app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".info");
    let _answers = ask(&mut app, run, question(PromptAction::Checkbox, "Which?"));
    assert_eq!(app.prompts.len(), 1);
    assert!(app.popup_question.is_none());
}

/// A UI going away answers the question over the pop-up as it answers
/// the modal's.
#[test]
fn an_abandoned_question_gets_the_unattended_answer() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".info");
    let answers = ask(&mut app, run, question(PromptAction::Confirm, "Proceed?"));
    app.abandon_popup_question();
    assert_eq!(answers.try_recv(), Ok(PromptAnswer::Confirmed(false)));
}

/// A question from an action whose pop-up another covers is asked in the
/// modal, where it shows, rather than under the pop-up on top.
#[test]
fn a_question_under_another_popup_is_asked_in_the_modal() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".info");
    app.apply_popup_outcome(PopupOutcome::Open {
        id: PopupId::McpAdd,
        filter: None,
    });
    assert_eq!(open_popups(&app), [PopupId::McpAdd, PopupId::Mcp]);
    let _answers = ask(&mut app, run, question(PromptAction::Input, "Name"));
    assert!(app.popup_question.is_none());
    assert_eq!(app.prompts.len(), 1);
}

/// A pop-up opened over a question's pop-up hands the question to the
/// modal, so it is never left unseen.
#[test]
fn a_popup_opened_over_a_question_hands_it_to_the_modal() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".info");
    let answers = ask(&mut app, run, question(PromptAction::Confirm, "Proceed?"));
    assert!(app.popup_question.is_some());
    app.apply_popup_outcome(PopupOutcome::Open {
        id: PopupId::McpAdd,
        filter: None,
    });
    assert!(app.popup_question.is_none());
    assert_eq!(app.prompts.len(), 1);
    assert!(answers.try_recv().is_err(), "the question was answered");
}

#[test]
fn result_banner_maps_each_result() {
    let banner = |output: &str, error: Option<&str>, cancelled: bool| {
        result_banner(&RunResult {
            output: output.to_string(),
            error: error.map(str::to_string),
            cancelled,
        })
        .map(|banner| (banner.kind, banner.paragraphs))
    };
    assert_eq!(banner("", None, false), None);
    assert_eq!(banner("\n  \n", None, false), None);
    assert_eq!(
        banner("Enabled 'github'\n\nRestarted\n", None, false),
        Some((
            BannerKind::Ok,
            vec!["Enabled 'github'".to_string(), "Restarted".to_string()]
        ))
    );
    assert_eq!(
        banner(
            "Enabled 'github'",
            Some("\x1b[31mRestart failed\x1b[0m"),
            false
        ),
        Some((BannerKind::Error, vec!["Restart failed".to_string()]))
    );
    assert_eq!(
        banner("", None, true),
        Some((BannerKind::Warn, vec!["Cancelled".to_string()]))
    );
}

/// A Stay `.info` shows its output in an ok banner in the pop-up and
/// leaves the transcript alone.
#[test]
fn popup_run_ok_banner_snapshots() {
    let result = run_to_result(
        ".info",
        TurnOutcome {
            captured: "model     openai:test-model\nrole      coder\n".to_string(),
            ..TurnOutcome::default()
        },
    );
    let banner = result_banner(&result).expect("an ok banner");
    assert_eq!(banner.kind, BannerKind::Ok);
    for (width, height) in [(120, 36), (80, 24)] {
        let rows = banner_screen(&result, width, height);
        assert!(rows[row_with(&rows, "model     openai:test-model")].starts_with('✓'));
        row_with(&rows, "role      coder");
        insta::assert_snapshot!(
            format!("popup_run_ok_banner_{width}x{height}"),
            rows.join("\n")
        );
    }
}

/// A Stay line that fails shows its error, as plain text, in an error
/// banner in the pop-up and leaves the transcript alone.
#[test]
fn popup_run_error_banner_snapshots() {
    let result = run_to_result(
        ".mcp disable 'filesystem'",
        TurnOutcome {
            error: Some("\x1b[31mNo MCP server named 'filesystem'\x1b[0m".to_string()),
            ..TurnOutcome::default()
        },
    );
    let banner = result_banner(&result).expect("an error banner");
    assert_eq!(banner.kind, BannerKind::Error);
    for (width, height) in [(120, 36), (80, 24)] {
        let rows = banner_screen(&result, width, height);
        assert!(rows[row_with(&rows, "No MCP server named 'filesystem'")].starts_with('✗'));
        insta::assert_snapshot!(
            format!("popup_run_error_banner_{width}x{height}"),
            rows.join("\n")
        );
    }
}

/// A prompter with a human behind it, so a job's questions may be asked;
/// a pop-up's run asks them in the pop-up, never here.
#[derive(Debug)]
struct Human;

impl Prompter for Human {
    fn prompt(&self, req: PromptRequest) -> anyhow::Result<PromptAnswer> {
        panic!("a pop-up run's question reached the seated prompter: {req:?}")
    }

    fn reach(&self) -> Reach {
        Reach::Human
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

fn idle_job() -> PopupJob {
    PopupJob::Detached(Box::new(|_, _| Ok(String::new())))
}

/// The detached job `command` asks the loop to run.
fn detached_run(command: Option<Command>) -> (RunId, DetachedJob) {
    match command {
        Some(Command::RunPopup(PopupRun {
            id,
            job: PopupJob::Detached(job),
        })) => (id, job),
        other => panic!("no detached run was asked for: {other:?}"),
    }
}

/// Runs `job` on its own task as the loop does and hands App what it
/// brought back.
async fn finish_detached(app: &mut App, state: &Arc<AppState>, id: RunId, job: DetachedJob) {
    let (tx, _rx) = unbounded_channel();
    let outcome = spawn_detached_run(Arc::clone(state), Arc::new(Human), id, job, tx)
        .await
        .expect("the job finishes");
    app.finish_popup_run(id, &outcome);
}

fn mcp_add_spec(name: &str) -> McpAddSpec {
    let words = [name, "--url", "https://mcp.notes.test/mcp"].map(str::to_string);
    McpAddSpec::from_line(McpAddLine::parse_words(&words).unwrap(), Vec::new())
}

fn mcp_added(name: &str, guard: &TestConfigDirGuard) -> String {
    format!(
        "MCP server '{name}' added to {}.\nRestart coyote to load it.",
        guard.path.join("mcp.json").display()
    )
}

/// Hands the open vault pop-up the vault's secrets as load `generation`.
async fn load_vault(app: &mut App, state: &Arc<AppState>, generation: u64) {
    let ctx = RequestContext::new(Arc::clone(state), WorkingMode::Repl);
    let data = vault::load(&ctx).await.expect("the vault loads");
    app.take_control_requests();
    app.handle_msg(UiMsg::PopupLoaded {
        id: PopupId::Vault,
        generation,
        result: Ok(PopupData::Vault(data)),
    });
    screen(app, 120, 36);
}

fn type_keys(app: &mut App, text: &str) {
    for c in text.chars() {
        press(app, KeyCode::Char(c), KeyModifiers::NONE);
    }
}

#[test]
fn only_another_action_blocks_a_detached_one() {
    let cx = |turn_running, run_in_flight| PopupCx {
        width: 120,
        turn_running,
        run_in_flight,
    };
    assert_eq!(detached_blocked(&cx(false, false)), None);
    assert_eq!(detached_blocked(&cx(true, false)), None);
    assert_eq!(detached_blocked(&cx(false, true)), Some(ANOTHER_RUN));
    assert_eq!(detached_blocked(&cx(true, true)), Some(ANOTHER_RUN));
}

/// A detached action starts while a reply runs and holds off every other
/// action until it reports; the reply keeps running throughout, so an
/// action that needs the context still waits for it.
#[test]
fn a_detached_action_runs_beside_a_reply_and_holds_off_the_others() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.begin_turn("explain", false);
    let Some(Command::RunPopup(run)) = app.apply_popup_outcome(PopupOutcome::Run(idle_job()))
    else {
        panic!("the detached action did not run");
    };
    assert_eq!(
        format!("{run:?}"),
        "PopupRun { id: RunId(1), job: \"Detached\" }"
    );
    let cx = app.popup_cx();
    assert!(cx.turn_running && cx.run_in_flight);
    assert_eq!(app.apply_popup_outcome(PopupOutcome::Run(idle_job())), None);
    assert_eq!(run_line(&mut app, ".mcp enable 'sqlite'"), None);
    assert_eq!(
        app.popup_results,
        [result("", Some(ANOTHER_RUN)), result("", Some(ANOTHER_RUN))]
    );

    app.finish_popup_run(run.id, &TurnOutcome::default());
    assert!(app.turn.is_some());
    assert_eq!(run_line(&mut app, ".mcp enable 'sqlite'"), None);
    assert_eq!(app.popup_results[3], result("", Some(WAIT_FOR_REPLY)));
    let (id, _) = detached_run(app.apply_popup_outcome(PopupOutcome::Run(idle_job())));
    assert_eq!(id, RunId(2));
}

/// A detached action asked for once the user quit, or once the exit has
/// begun, never starts, and the pop-up that asked says why.
#[test]
fn a_detached_action_asked_for_at_exit_does_not_start() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let (id, _) = detached_run(app.apply_popup_outcome(PopupOutcome::Run(idle_job())));
    assert!(app.detached_run_refused(id, true));
    assert_eq!(app.popup_results, [result("", Some(EXITING))]);
    assert!(!app.popup_cx().run_in_flight);

    let (id, _) = detached_run(app.apply_popup_outcome(PopupOutcome::Run(idle_job())));
    assert!(!app.detached_run_refused(id, false));
    app.finish_popup_run(id, &TurnOutcome::default());

    app.begin_exit();
    let (id, _) = detached_run(app.apply_popup_outcome(PopupOutcome::Run(idle_job())));
    assert!(app.detached_run_refused(id, false));
    assert_eq!(app.popup_results.last(), Some(&result("", Some(EXITING))));
    assert!(!app.popup_cx().run_in_flight);
}

/// A detached action that fails shows its error in the banner of the
/// pop-up that ran it.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
async fn a_detached_action_error_shows_in_the_popup_banner() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.take_control_requests();
    app.handle_msg(mcp_loaded(1, Ok(())));
    let failing = PopupJob::Detached(Box::new(|_, _| Err(anyhow::anyhow!("mcp.json is locked"))));
    let (id, job) = detached_run(app.apply_popup_outcome(PopupOutcome::Run(failing)));
    finish_detached(&mut app, &Arc::new(AppState::test_default()), id, job).await;
    let [(PopupId::Mcp, output, Some(error))] = app.popup_results.as_slice() else {
        panic!("the pop-up got {:?}", app.popup_results);
    };
    assert!(output.is_empty());
    assert!(error.contains("mcp.json is locked"), "{error}");
    app.handle_msg(mcp_loaded(2, Ok(())));
    let rows = screen(&mut app, 120, 36);
    row_with(&rows, "mcp.json is locked");
}

/// An action running on the context holds off a detached one.
#[test]
fn a_context_action_running_holds_off_a_detached_one() {
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let run = start_run(&mut app, ".info");
    assert_eq!(app.apply_popup_outcome(PopupOutcome::Run(idle_job())), None);
    assert_eq!(app.popup_results, [result("", Some(ANOTHER_RUN))]);
    app.end_popup_run(run, &TurnOutcome::default());
    let (id, _) = detached_run(app.apply_popup_outcome(PopupOutcome::Run(idle_job())));
    assert_eq!(id, RunId(2));
}

/// With a reply running, Vault add and delete write the vault, show
/// their result in the pop-up's banner and leave the reply alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn vault_add_and_delete_run_while_a_reply_runs() {
    let _config = TestConfigDirGuard::new("popup-detached-vault");
    let store = TempLocalVault::new("popup-detached-vault");
    let state = Arc::new(AppState {
        vault: Arc::new(store.vault.clone()),
        ..AppState::test_default()
    });
    let mut app = app();
    app.begin_turn("explain", false);
    let cells = app.transcript.len();
    app.open_popup(PopupId::Vault, None);
    load_vault(&mut app, &state, 1).await;

    press(&mut app, KeyCode::Char('n'), KeyModifiers::NONE);
    type_keys(&mut app, "NEW");
    press(&mut app, KeyCode::Tab, KeyModifiers::NONE);
    type_keys(&mut app, "value");
    let (id, job) = detached_run(press(&mut app, KeyCode::Char('s'), KeyModifiers::CONTROL));
    finish_detached(&mut app, &state, id, job).await;
    let added = "Secret 'NEW' added to the vault.";
    assert_eq!(
        app.popup_results,
        [(PopupId::Vault, added.to_string(), None)]
    );
    assert!(screen(&mut app, 120, 36).join("\n").contains(added));
    assert_eq!(store.vault.get_secret("NEW", false).unwrap(), "value");

    load_vault(&mut app, &state, 2).await;
    press(&mut app, KeyCode::Char('D'), KeyModifiers::NONE);
    press(&mut app, KeyCode::Down, KeyModifiers::NONE);
    let (id, job) = detached_run(press(&mut app, KeyCode::Enter, KeyModifiers::NONE));
    finish_detached(&mut app, &state, id, job).await;
    let deleted = "Secret 'NEW' deleted from the vault.";
    assert_eq!(
        app.popup_results[1],
        (PopupId::Vault, deleted.to_string(), None)
    );
    assert!(screen(&mut app, 120, 36).join("\n").contains(deleted));
    assert!(store.vault.list_secrets(false).unwrap().is_empty());

    assert!(app.turn.is_some());
    assert_eq!(app.transcript.len(), cells);
}

/// With a reply running, an MCP add writes its server and reports in the
/// banner of the pop-up that ran it; the reply's cells are untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn mcp_add_runs_while_a_reply_runs() {
    let guard = TestConfigDirGuard::new("popup-detached-mcp-add");
    let state = Arc::new(AppState::test_default());
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.take_control_requests();
    app.handle_msg(mcp_loaded(1, Ok(())));
    app.begin_turn("explain", false);
    let cells = app.transcript.len();

    let (id, job) = detached_run(
        app.apply_popup_outcome(PopupOutcome::Run(mcp::add_server_job(mcp_add_spec(
            "notes",
        )))),
    );
    finish_detached(&mut app, &state, id, job).await;
    let added = mcp_added("notes", &guard);
    assert_eq!(app.popup_results, [result(&added, None)]);
    assert_eq!(app.take_control_requests(), [load(PopupId::Mcp, 2)]);
    app.handle_msg(mcp_loaded(2, Ok(())));
    let rows = screen(&mut app, 120, 36);
    assert!(rows[row_with(&rows, "MCP server 'notes' added to")].contains('✓'));
    row_with(&rows, "Restart coyote to load it.");
    let written = std::fs::read_to_string(guard.path.join("mcp.json")).unwrap();
    assert!(written.contains("https://mcp.notes.test/mcp"), "{written}");

    assert!(app.turn.is_some());
    assert_eq!(app.transcript.len(), cells);
    assert!(notices(&app).is_empty(), "{:?}", notices(&app));
    assert!(errors(&app).is_empty(), "{:?}", errors(&app));
}

/// The overwrite question an MCP add asks shows inside the pop-up that
/// ran it, never in the modal, and its answer reaches the add.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn a_question_from_a_detached_action_is_answered_inside_the_popup() {
    let guard = TestConfigDirGuard::new("popup-detached-question");
    std::fs::write(
        guard.path.join("mcp.json"),
        r#"{"mcpServers":{"notes":{"type":"http","url":"https://old.test/mcp"}}}"#,
    )
    .unwrap();
    let state = Arc::new(AppState::test_default());
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    app.begin_turn("explain", false);
    let (id, job) = detached_run(
        app.apply_popup_outcome(PopupOutcome::Run(mcp::add_server_job(mcp_add_spec(
            "notes",
        )))),
    );
    let (tx, mut rx) = unbounded_channel();
    let handle = spawn_detached_run(Arc::clone(&state), Arc::new(Human), id, job, tx);
    let asked = rx.recv().await.expect("the add asks first");
    assert!(matches!(asked, UiMsg::PopupPrompt { run, .. } if run == id));
    app.handle_msg(asked);
    assert!(app.prompts.is_empty());
    assert_eq!(open_popups(&app), [PopupId::Mcp]);
    let rows = screen(&mut app, 120, 36);
    row_with(&rows, "MCP server 'notes' already exists");

    press(&mut app, KeyCode::Up, KeyModifiers::NONE);
    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.popup_question.is_none());
    let outcome = handle.await.expect("the job finishes");
    app.finish_popup_run(id, &outcome);
    assert_eq!(
        app.popup_results,
        [result(&mcp_added("notes", &guard), None)]
    );
    let written = std::fs::read_to_string(guard.path.join("mcp.json")).unwrap();
    assert!(written.contains("https://mcp.notes.test/mcp"), "{written}");
}

/// Declining the overwrite question leaves mcp.json as it was and tells
/// the pop-up the existing server was kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 1)]
#[serial]
async fn a_declined_overwrite_keeps_the_existing_server() {
    let guard = TestConfigDirGuard::new("popup-detached-declined");
    let existing = r#"{"mcpServers":{"notes":{"type":"http","url":"https://old.test/mcp"}}}"#;
    std::fs::write(guard.path.join("mcp.json"), existing).unwrap();
    let state = Arc::new(AppState::test_default());
    let mut app = app();
    app.open_popup(PopupId::Mcp, None);
    let (id, job) = detached_run(
        app.apply_popup_outcome(PopupOutcome::Run(mcp::add_server_job(mcp_add_spec(
            "notes",
        )))),
    );
    let (tx, mut rx) = unbounded_channel();
    let handle = spawn_detached_run(Arc::clone(&state), Arc::new(Human), id, job, tx);
    app.handle_msg(rx.recv().await.expect("the add asks first"));

    press(&mut app, KeyCode::Enter, KeyModifiers::NONE);
    assert!(app.popup_question.is_none());
    let outcome = handle.await.expect("the job finishes");
    app.finish_popup_run(id, &outcome);
    assert_eq!(
        app.popup_results,
        [result("Kept the existing MCP server 'notes'.", None)]
    );
    let written = std::fs::read_to_string(guard.path.join("mcp.json")).unwrap();
    assert_eq!(written, existing);
}
