//! Every `.mesh` verb against the actions the area's tables offer.

use super::super::actions::{ActionSpec, Target};
use super::super::dialogs::Modal;
use super::super::tabs::{self, Enter};
use super::super::{STRIP, Tab, VIEWS, fixtures, tree};
use crate::repl::mesh::{COMMANDS, Verb};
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
    /// Not on the screen in this release.
    NotOnScreen,
}

/// Where an action is offered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Tab(Tab),
    Dialog(Modal),
}

const VERBS: [Verb; 38] = [
    Verb::On,
    Verb::Off,
    Verb::Status,
    Verb::Session,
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
        | Verb::ConfigRotateIdentity => None,
        Verb::On => Some(Excluded::OffPage),
        Verb::Session => Some(Excluded::NotOnScreen),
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
    }
}

/// The actions no `.mesh` command runs, by where each is offered and its key:
/// pinning a card is kept by the screen alone.
const SCREEN_ONLY: &[(Place, &str)] = &[(Place::Tab(Tab::Contacts), "p")];

const MODALS: [Modal; 5] = [
    Modal::Answer,
    Modal::Compose,
    Modal::Untrusted,
    Modal::Confirm,
    Modal::Grant,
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
