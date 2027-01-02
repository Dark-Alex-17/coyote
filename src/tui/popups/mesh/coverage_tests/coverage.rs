//! Every `.mesh` verb against the actions the area's tables offer.

use super::super::actions::{ActionSpec, Target};
use super::super::dialogs::{Modal, answer};
use super::super::tabs::{self, Enter};
use super::super::test_support::{CX, draw_state, loaded, open_on, press, select, state_of};
use super::super::tests::settings_config;
use super::super::view::MessageId;
use super::super::views::VIEWS;
use super::super::{RowKey, STRIP, Tab, fixtures, tree};
use crate::repl::mesh::{COMMANDS, Verb};
use crate::tui::Command;
use crate::tui::popups::PopupOutcome;
use crate::tui::popups::run::PopupJob;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use serial_test::serial;
use std::collections::HashSet;

/// Why no action of the area's tables runs a verb.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Excluded {
    /// The tab or view lists what the verb prints, so there is nothing to run.
    ShownAs(Tab),
    /// The dialog's answers run the verb's core, or hand its line to the
    /// composer, outside any table.
    AnsweredIn(Modal),
    /// Enter on one of the tab's rows runs the verb's core.
    EnterOn(Tab),
    /// The mesh-off page's join key leaves the area to run it.
    OffPage,
    /// The verb belongs to the REPL alone, for the reason given.
    ReplOnly(&'static str),
    /// The verb has no key on the screen.
    NotOnScreen,
}

/// Where an action is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Tab(Tab),
    Dialog(Modal),
}

const VERBS: [Verb; 57] = [
    Verb::Setup,
    Verb::On,
    Verb::Off,
    Verb::Connect,
    Verb::Status,
    Verb::Session,
    Verb::Doctor,
    Verb::Help,
    Verb::PeopleList,
    Verb::PeopleName,
    Verb::PeopleInfo,
    Verb::PeopleStatus,
    Verb::AccessTrust,
    Verb::AccessRevoke,
    Verb::AccessBlock,
    Verb::AccessUnblock,
    Verb::AccessForget,
    Verb::AccessRequests,
    Verb::AccessAsk,
    Verb::InviteCreate,
    Verb::InviteList,
    Verb::InviteCancel,
    Verb::InviteAccept,
    Verb::NetworkFind,
    Verb::NetworkList,
    Verb::NetworkRemove,
    Verb::MessagingSend,
    Verb::MessagingBroadcast,
    Verb::MessagingInbox,
    Verb::MessagingSync,
    Verb::MessagingSent,
    Verb::MessagingFollowUp,
    Verb::EnvoyBrief,
    Verb::EnvoyMemory,
    Verb::EnvoyQuestions,
    Verb::EnvoyAnswer,
    Verb::EnvoyDismiss,
    Verb::FilesList,
    Verb::FilesAllow,
    Verb::FilesDeny,
    Verb::FilesUnshare,
    Verb::FilesRequests,
    Verb::FilesGrant,
    Verb::FilesRefuse,
    Verb::FilesRequest,
    Verb::FilesFetch,
    Verb::ConfigShow,
    Verb::ConfigRotateIdentity,
    Verb::SteeringGrant,
    Verb::SteeringRevoke,
    Verb::SteeringExclude,
    Verb::SteeringInclude,
    Verb::SteeringList,
    Verb::SteeringLog,
    Verb::SteeringOn,
    Verb::SteeringOff,
    Verb::SteeringAutonomous,
];

/// `None` for a verb some table's action runs. The match has no catch-all,
/// so a new verb does not build until it is placed here.
fn exclusion(verb: Verb) -> Option<Excluded> {
    match verb {
        Verb::Off
        | Verb::Status
        | Verb::PeopleName
        | Verb::PeopleInfo
        | Verb::PeopleStatus
        | Verb::AccessTrust
        | Verb::AccessRevoke
        | Verb::AccessBlock
        | Verb::AccessForget
        | Verb::MessagingSend
        | Verb::MessagingInbox
        | Verb::MessagingSync
        | Verb::MessagingFollowUp
        | Verb::EnvoyBrief
        | Verb::EnvoyMemory
        | Verb::EnvoyAnswer
        | Verb::EnvoyDismiss
        | Verb::FilesList
        | Verb::FilesAllow
        | Verb::FilesDeny
        | Verb::FilesUnshare
        | Verb::FilesGrant
        | Verb::FilesRefuse
        | Verb::ConfigRotateIdentity
        | Verb::SteeringGrant
        | Verb::SteeringRevoke
        | Verb::SteeringExclude
        | Verb::SteeringInclude
        | Verb::SteeringOn
        | Verb::SteeringOff
        | Verb::SteeringAutonomous
        | Verb::InviteCreate
        | Verb::InviteCancel
        | Verb::InviteAccept => None,
        Verb::On => Some(Excluded::OffPage),
        Verb::Session => Some(Excluded::NotOnScreen),
        Verb::Setup => Some(Excluded::ReplOnly(
            "the first-run walkthrough; the screen edits settings from Me ▸ Settings", // debris-exempt: the screen's own path to the form
        )),
        Verb::Connect
        | Verb::Doctor
        | Verb::NetworkFind
        | Verb::NetworkList
        | Verb::NetworkRemove => Some(Excluded::NotOnScreen),
        Verb::InviteList => Some(Excluded::ShownAs(Tab::Me)),
        Verb::Help => Some(Excluded::ReplOnly(
            "it lists the commands; the screen's ? lists the screen's keys",
        )),
        Verb::PeopleList => Some(Excluded::ShownAs(Tab::Contacts)),
        Verb::AccessUnblock => Some(Excluded::NotOnScreen),
        Verb::AccessRequests => Some(Excluded::ShownAs(Tab::Requests)),
        Verb::AccessAsk => Some(Excluded::AnsweredIn(Modal::Untrusted)),
        Verb::MessagingBroadcast => Some(Excluded::AnsweredIn(Modal::Compose)),
        Verb::MessagingSent => Some(Excluded::ShownAs(Tab::Sent)),
        Verb::EnvoyQuestions => Some(Excluded::ShownAs(Tab::Inbox)),
        Verb::FilesRequests => Some(Excluded::ShownAs(Tab::Requests)),
        Verb::FilesRequest => Some(Excluded::NotOnScreen),
        Verb::FilesFetch => Some(Excluded::NotOnScreen),
        Verb::ConfigShow => Some(Excluded::EnterOn(Tab::Me)),
        Verb::SteeringLog => Some(Excluded::ShownAs(Tab::Steers)),
        Verb::SteeringList => Some(Excluded::ShownAs(Tab::Me)),
    }
}

/// The actions no `.mesh` command runs, by where each is offered and its key:
/// pinning a card is kept by the screen alone.
const SCREEN_ONLY: &[(Place, &str)] = &[(Place::Tab(Tab::Contacts), "p")];

/// The actions that leave the area for the REPL besides `c` and the off
/// page's join, and why each must.
const LEAVES: &[(Place, &str, &str)] = &[(
    Place::Tab(Tab::Me),
    "l",
    "turning the mesh off rewrites the session's tool catalog, which only the context can",
)];

const MODALS: [Modal; 14] = [
    Modal::Answer,
    Modal::Compose,
    Modal::Untrusted,
    Modal::Confirm,
    Modal::Grant,
    Modal::SteerGrant,
    Modal::KeepOut,
    Modal::Health,
    Modal::NetworkFind,
    Modal::NetworkRemove,
    Modal::InviteCreate,
    Modal::InviteAccept,
    Modal::Settings,
    Modal::Connect,
];

/// Each dialog's place in `MODALS`. The match has no catch-all, so a new
/// dialog does not build until it is listed.
fn modal_index(modal: Modal) -> usize {
    match modal {
        Modal::Answer => 0,
        Modal::Compose => 1,
        Modal::Untrusted => 2,
        Modal::Confirm => 3,
        Modal::Grant => 4,
        Modal::SteerGrant => 5,
        Modal::KeepOut => 6,
        Modal::Health => 7,
        Modal::NetworkFind => 8,
        Modal::NetworkRemove => 9,
        Modal::InviteCreate => 10,
        Modal::InviteAccept => 11,
        Modal::Settings => 12,
        Modal::Connect => 13,
    }
}

/// Every tab and view the tab strip or `v` reaches.
fn reachable_tabs() -> Vec<Tab> {
    let views = VIEWS.iter().flat_map(|views| views.iter());
    let mut tabs = Vec::new();
    for (_, tab) in STRIP.iter().chain(views) {
        if !tabs.contains(tab) {
            tabs.push(*tab);
        }
    }
    tabs
}

fn every_action() -> Vec<(Place, &'static ActionSpec)> {
    let on_tabs = reachable_tabs().into_iter().flat_map(|tab| {
        (tabs::spec(tab).actions)()
            .iter()
            .map(move |spec| (Place::Tab(tab), spec))
    });
    let in_dialogs = MODALS.into_iter().flat_map(|modal| {
        (modal.spec().actions)()
            .iter()
            .map(move |spec| (Place::Dialog(modal), spec))
    });
    on_tabs.chain(in_dialogs).collect()
}

#[test]
fn the_verb_list_holds_each_mesh_command_once() {
    assert_eq!(VERBS.len(), COMMANDS.len());
    for (at, verb) in VERBS.iter().enumerate() {
        assert!(!VERBS[..at].contains(verb), "{verb:?} is listed twice");
    }
}

#[test]
fn every_dialog_is_asked_for_its_actions() {
    for (at, modal) in MODALS.into_iter().enumerate() {
        assert_eq!(modal_index(modal), at, "{modal:?}");
    }
}

#[test]
fn every_verb_reaches_the_screen_or_is_excluded_with_a_reason() {
    let actions = every_action();
    for verb in VERBS {
        let offered: Vec<Place> = actions
            .iter()
            .filter(|(_, spec)| spec.verb == Some(verb))
            .map(|(place, _)| *place)
            .collect();
        match exclusion(verb) {
            None => assert!(!offered.is_empty(), "{verb:?}: no action runs it"),
            Some(why) => assert!(
                offered.is_empty(),
                "{verb:?} is excluded ({why:?}) yet offered on {offered:?}"
            ),
        }
    }
}

#[test]
fn only_the_listed_actions_run_no_mesh_command() {
    let screen_only: Vec<(Place, &str)> = every_action()
        .into_iter()
        .filter(|(_, spec)| spec.verb.is_none())
        .map(|(place, spec)| (place, spec.key))
        .collect();
    assert_eq!(screen_only, SCREEN_ONLY);
}

#[test]
fn every_exclusion_names_a_place_the_screen_has() {
    let reachable = reachable_tabs();
    for verb in VERBS {
        match exclusion(verb) {
            Some(Excluded::ShownAs(tab) | Excluded::EnterOn(tab)) => {
                assert!(reachable.contains(&tab), "{verb:?}: {tab:?}");
            }
            Some(Excluded::AnsweredIn(modal)) => {
                let table = (modal.spec().actions)();
                assert!(table.is_empty(), "{verb:?}: {modal:?} runs a table");
            }
            Some(Excluded::ReplOnly(reason)) => assert!(!reason.is_empty(), "{verb:?}"),
            Some(Excluded::OffPage | Excluded::NotOnScreen) | None => {}
        }
    }
}

/// A verb excluded as run by Enter has a row on its tab where Enter runs a core.
#[test]
fn a_verb_run_by_enter_has_a_row_whose_enter_runs_a_core() {
    let view = fixtures::view();
    for verb in VERBS {
        let Some(Excluded::EnterOn(tab)) = exclusion(verb) else {
            continue;
        };
        let spec = tabs::spec(tab);
        let tree = tree::build(&view, spec, fixtures::now());
        let runs = tree.visible(&HashSet::new()).any(|row| {
            let target = Target {
                key: Some(&row.key),
                view: &view,
                now: fixtures::now(),
            };
            matches!((spec.on_enter)(&target), Some(Enter::Run(_)))
        });
        assert!(runs, "{verb:?}: Enter runs nothing on {tab:?}");
    }
}

/// The command's words as typed with a `.`, read from its entry in `COMMANDS`.
fn typed_head(group: &str, verb: &str) -> String {
    let spec = COMMANDS
        .iter()
        .find(|spec| spec.group == group && spec.verb == verb)
        .unwrap_or_else(|| panic!("no .mesh {group} {verb}"));
    [".mesh", spec.group, spec.verb]
        .into_iter()
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn the_off_page_join_key_runs_the_on_verb() {
    assert_eq!(exclusion(Verb::On), Some(Excluded::OffPage));
    let mut harness = open_on(120, 36, fixtures::off());
    let join = harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    assert_eq!(join, Some(Command::RunLine(typed_head("", "on"))));
}

/// The dialog the off page's key `c` opens, and what the key hands back.
fn off_page_key(c: char) -> (Option<Modal>, Option<Command>) {
    let mut harness = open_on(120, 36, fixtures::off());
    let command = harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    let opened = state_of(&mut harness).modal.as_ref().map(|open| open.kind);
    (opened, command)
}

#[test]
fn the_off_page_health_key_opens_the_check_and_runs_it() {
    let (opened, command) = off_page_key('h');
    assert_eq!(opened, Some(Modal::Health));
    assert!(matches!(command, Some(Command::RunPopup(_))), "{command:?}");
}

#[test]
#[serial]
fn the_off_page_settings_key_opens_the_settings_form() {
    let _config = settings_config("coverage-off-page-settings");
    let (opened, command) = off_page_key('S');
    assert_eq!(opened, Some(Modal::Settings));
    assert_eq!(command, None);
}

#[test]
fn the_off_page_public_nodes_key_opens_the_finder_and_looks_them_up() {
    let (opened, command) = off_page_key('p');
    assert_eq!(opened, Some(Modal::NetworkFind));
    assert!(matches!(command, Some(Command::RunPopup(_))), "{command:?}");
}

#[test]
fn the_untrusted_dialog_runs_the_ask_core_and_hands_its_verb_to_the_composer_on_c() {
    assert_eq!(
        exclusion(Verb::AccessAsk),
        Some(Excluded::AnsweredIn(Modal::Untrusted))
    );
    let untrusted = fixtures::session_id("2d6c88e1");
    let offers = || {
        let mut harness = open_on(120, 36, fixtures::view());
        select(
            state_of(&mut harness),
            &RowKey::Received(MessageId::new("m-ci")),
        );
        press(&mut harness, KeyCode::Char('n'));
        press(&mut harness, KeyCode::Enter);
        press(&mut harness, KeyCode::BackTab);
        for c in untrusted.as_str().chars() {
            press(&mut harness, KeyCode::Char(c));
        }
        harness.draw();
        press(&mut harness, KeyCode::Enter);
        let opened = state_of(&mut harness).modal.as_ref().map(|open| open.kind);
        assert_eq!(opened, Some(Modal::Untrusted));
        harness
    };

    let mut harness = offers();
    let asked = harness
        .app
        .handle_key(KeyEvent::new(KeyCode::Char('3'), KeyModifiers::NONE));
    assert!(matches!(asked, Some(Command::RunPopup(_))), "{asked:?}");
    assert_eq!(harness.app.composer_text(), "");

    let mut harness = offers();
    press(&mut harness, KeyCode::Down);
    press(&mut harness, KeyCode::Down);
    press(&mut harness, KeyCode::Char('c'));
    assert_eq!(
        harness.app.composer_text(),
        format!("{} {}", typed_head("access", "ask"), untrusted.as_str())
    );
}

/// Whether `outcome` hands the work to the REPL rather than running it here.
fn leaves(outcome: &PopupOutcome) -> bool {
    matches!(
        outcome,
        PopupOutcome::Leave(_) | PopupOutcome::ToComposer(_) | PopupOutcome::Run(PopupJob::Line(_))
    )
}

/// Runs every action of the tables, and every option of the answer choice,
/// on each row of its tab it applies to and on no row: only the listed ones
/// leave the area, at once or once their yes is given.
#[test]
fn no_action_leaves_the_screen_unless_listed() {
    let options = answer::OPTIONS
        .iter()
        .map(|spec| (Place::Dialog(Modal::Answer), spec));
    let mut left: Vec<(Place, &str)> = Vec::new();
    for (place, spec) in every_action().into_iter().chain(options) {
        let tab = match place {
            Place::Tab(tab) => tab,
            Place::Dialog(_) => Tab::Inbox,
        };
        let mut state = loaded(fixtures::view());
        state.tab = tab;
        state.rebuild();
        state.folds.clear();
        let data = state.view.as_ref().expect("the view is loaded");
        let rowless = data.target(None);
        let runs_here = (spec.job)(&rowless).is_some()
            || (spec.call)(&rowless).is_some()
            || spec.opens.is_some();
        if (spec.applies)(&rowless, &CX).is_ok() && !runs_here && (spec.command)(&rowless).is_some()
        {
            left.push((place, spec.key));
        }
        draw_state(&state);
        let rows: Vec<RowKey> = state
            .tree
            .visible(&state.folds)
            .map(|row| row.key.clone())
            .collect();
        for row in &rows {
            state.modal = None;
            state.hub.get_mut().select(row);
            assert_eq!(state.hub.get_mut().selected(), Some(row), "{tab:?}");
            let data = state.view.as_ref().expect("the view is loaded");
            if (spec.applies)(&data.target(Some(row)), &CX).is_err() {
                continue;
            }
            let outcome = state.run(spec, &CX);
            let held = state.modal.take().and_then(|open| open.on_yes);
            if (leaves(&outcome) || held.as_ref().is_some_and(leaves))
                && !left.contains(&(place, spec.key))
            {
                left.push((place, spec.key));
            }
        }
    }
    let mut listed: Vec<(Place, &str)> = LEAVES
        .iter()
        .map(|(place, key, _)| (*place, *key))
        .collect();
    left.sort_by_key(|entry| format!("{entry:?}"));
    listed.sort_by_key(|entry| format!("{entry:?}"));
    assert_eq!(left, listed);
    for (place, key, why) in LEAVES {
        assert!(!why.is_empty(), "{place:?} {key}");
    }
}
