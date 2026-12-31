//! The Contacts tab: the people the user knows, by how far they are trusted,
//! each session's status card, and the sessions whose cards the user pinned.

use super::super::MOVE;
use super::super::actions::{ActionSpec, Target};
use super::super::dialogs::OpenModal;
use super::super::dialogs::compose::{
    message_form, settled, trust_session, trust_store, trust_user,
};
use super::super::dialogs::steer::keep_out;
use super::super::tree::{self, PeopleOptions, RowKey, Segment, Tone, Tree, printable};
use super::super::view::{
    Activity, Card, KeptOut, MeshView, Person, Presence, Session, SessionId, Standing,
};
use super::me::forget_memory;
use super::{MenuSpec, Rows, TabSpec};
use crate::config::mesh_pins::MeshPinStore;
use crate::repl::mesh::{
    Ask, Confirmation, Consent, CoreCx, CoreOutcome, FilesListArgs, ForgetScope, InfoSubject,
    UserTarget, Verb, asked_text, block_user_confirm, block_user_core, capture_core, confirmed,
    forget_confirm, forget_core, list_core, people_info_core, people_name_core, people_status_core,
    steering_include_apply, steering_revoke_core, untrust_user_confirm, untrust_user_core,
};
use crate::tui::popups::kit::detail::{DetailPane, Section};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::{CoreJob, core_job};
use crate::tui::popups::{PopupCx, PopupOutcome};
use anyhow::Result;
#[cfg(not(test))]
use chrono::Local;
use chrono::{DateTime, FixedOffset, Utc};
use log::debug;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashSet;
use std::future::Future;
use std::time::SystemTime;

const PINNED: &str = "★"; // debris-exempt: the glyph is drawn
const TITLE_MARK: &str = "◆"; // debris-exempt: the glyph is drawn
const BETWEEN: &str = " · "; // debris-exempt: the glyph is drawn
const NOT_A_ROW: &str = "Highlight a person or one of their sessions";
const NOT_A_SESSION: &str = "Highlight one of their sessions";
const NOT_A_PERSON: &str = "Highlight the person rather than one session";
const THIS_SESSION: &str = "This is the session you are in";
const YOURS: &str = "That is you";
const PINS_UNREADABLE: &str = "The pin file could not be read, so pins stay as they are";
const TRUSTED: &str = "They are trusted already";
const NOT_TRUSTED: &str = "They are not trusted";
const BLOCKED: &str = "They are blocked already";
const NO_GRANT: &str = "They hold no steering grant";
const GRANTED: &str = "They hold a steering grant already";
const UNSTEERABLE: &str = "Steering is granted only to someone on your trust list, not blocked";
const KEPT_OUT: &str = "It is kept out of steering already";
const NOT_KEPT_OUT: &str = "It is not kept out of steering";
const RENAME_PLACEHOLDER: &str = "\"…\""; // debris-exempt: the glyph is drawn
const HEADER: &str = "People";
const MENU_TITLE: &str = "actions";
const PERSON_FOOTER: &[&str] = &["S steering…", "n message", "Space all actions"]; // debris-exempt: the ellipsis is drawn
const UNSTEERABLE_FOOTER: &[&str] = &["n message", "Space all actions"];
const PERSON_DETAILS: &str = "Details (d shows the full addresses)";
/// Where a ruled pane's field values start, so the hanging steering lines
/// line up with the fields drawn by `field_line` and `field_styled`.
const RULED_VALUE_COLUMN: usize = 11;
/// Every pane's title is drawn in this one colour, whoever it names; the
/// tree carries presence and standing.
const TITLE_TONE: Tone = Tone::Presence(Presence::Online);

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::Tree(rows),
    hints: HINTS,
    detail,
    on_tick,
    menu: Some(MenuSpec {
        title: menu_title,
        shown,
        rule_above: |spec| spec.verb == Some(Verb::SteeringGrant),
    }),
    header: Some(HEADER),
    folded: &[RowKey::Group(Standing::Blocked)],
    empty: "No contacts yet.",
    ..TabSpec::EMPTY
};

const HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "Enter card",
        "n message",
        "t trust",
        "r rename",
        "Space actions",
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "Enter card", "Space actions", "Esc close"],
];

static ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        verb: Some(Verb::PeopleStatus),
        key: "s",
        label: "Refresh the card",
        applies: |target, _| card_session(target).map(drop),
        command: |target| {
            let session = card_session(target).ok()?;
            Some(format!(".mesh people status {}", session.id.as_str()))
        },
        opens: None,
        job: |target| {
            let destination = card_session(target).ok()?.id.as_str().to_string();
            Some(Box::new(move |cx| {
                Box::pin(async move { people_status_core(&cx, &destination, &destination).await })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: None,
        key: "p",
        label: "Pin or unpin the card",
        applies: |target, _| {
            card_session(target)?;
            match target.view.pins_refusal {
                Some(_) => Err(PINS_UNREADABLE),
                None => Ok(()),
            }
        },
        command: |_| None,
        opens: None,
        job: |target| {
            let destination = card_session(target).ok()?.id.as_str().to_string();
            let known = known_sessions(target.view);
            Some(Box::new(move |_| {
                Box::pin(async move { toggle_pin(MeshPinStore::load(), &destination, &known) })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::MessagingSend),
        key: "n",
        label: "New message to one of {}'s sessions",
        applies: |target, _| person(target).and_then(|_| message_to(target).map(drop)),
        command: message_command,
        opens: Some(open_message),
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::MessagingSend),
        key: "n",
        label: "New message to one of their sessions",
        applies: |target, _| session_row(target).and_then(|()| message_to(target).map(drop)),
        command: message_command,
        opens: Some(open_message),
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::PeopleName),
        key: "r",
        label: "Rename: your name for {}",
        applies: |target, _| person(target).and_then(|_| renamed(target).map(drop)),
        command: rename_command,
        opens: None,
        job: rename_job,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::PeopleName),
        key: "r",
        label: "Rename: your name for them",
        applies: |target, _| session_row(target).and_then(|()| renamed(target).map(drop)),
        command: rename_command,
        opens: None,
        job: rename_job,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::PeopleInfo),
        key: "i",
        label: "Show what you know about {}",
        applies: |target, _| person(target).and_then(|_| described(target).map(drop)),
        command: info_command,
        opens: None,
        job: info_job,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::PeopleInfo),
        key: "i",
        label: "Show what you know",
        applies: |target, _| session_row(target).and_then(|()| described(target).map(drop)),
        command: info_command,
        opens: None,
        job: info_job,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::FilesList),
        key: "w",
        label: "What can {} fetch from me?",
        applies: |target, _| person(target).map(drop),
        command: |target| {
            let (person, _) = person(target).ok()?;
            Some(format!(
                ".mesh files list --effective --peer {}",
                who(target.view, person)
            ))
        },
        opens: None,
        job: |target| {
            let identity = person(target).ok()?.0.id.as_str().to_string();
            Some(Box::new(move |cx| {
                Box::pin(async move {
                    let args = FilesListArgs::Own {
                        peer: Some(identity),
                        effective: true,
                        all: false,
                    };
                    list_core(&cx, args, Consent::Yes).await
                })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyMemory),
        key: "e",
        label: "Forget what your envoy remembers of {}…", // debris-exempt: the ellipsis is drawn
        applies: |target, _| person(target).map(drop),
        command: |target| {
            let (person, _) = person(target).ok()?;
            Some(format!(
                ".mesh envoy memory forget {}",
                who(target.view, person)
            ))
        },
        opens: None,
        job: |target| {
            let identity = person(target).ok()?.0.id.as_str().to_string();
            Some(forget_memory(ForgetScope::Identity(identity)))
        },
        danger: false,
        core_confirms: true,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::SteeringGrant),
        key: "S",
        label: "Change how often {} may steer you…", // debris-exempt: the ellipsis is drawn
        applies: |target, _| match steerable(target)? {
            (_, true) => Ok(()),
            (_, false) => Err(NO_GRANT),
        },
        command: grant_command,
        opens: None,
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::SteeringGrant),
        key: "S",
        label: "Let {} steer you…", // debris-exempt: the ellipsis is drawn
        applies: |target, _| match steerable(target)? {
            (_, false) => Ok(()),
            (_, true) => Err(GRANTED),
        },
        command: grant_command,
        opens: None,
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::SteeringRevoke),
        key: "s",
        label: "Take back {}'s steering grant",
        applies: |target, _| granted(target).map(drop),
        command: |target| {
            let person = granted(target).ok()?;
            Some(format!(
                ".mesh steering revoke user {}",
                who(target.view, person)
            ))
        },
        opens: None,
        job: |target| {
            let identity = granted(target).ok()?.id.as_str().to_string();
            Some(Box::new(move |cx| {
                Box::pin(async move { steering_revoke_core(&cx, &identity) })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::SteeringExclude),
        key: "o",
        label: "Keep {} out of steering…", // debris-exempt: the ellipsis is drawn
        applies: |target, _| match excludable(target)?.kept_out {
            Some(_) => Err(KEPT_OUT),
            None => Ok(()),
        },
        command: |target| {
            let session = excludable(target).ok()?;
            Some(format!(
                ".mesh steering exclude session {}",
                session.id.short()
            ))
        },
        opens: Some(keep_out),
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::SteeringInclude),
        key: "o",
        label: "Allow again",
        applies: |target, _| kept_out(target).map(drop),
        command: |target| {
            let session = kept_out(target).ok()?;
            Some(format!(
                ".mesh steering include session {}",
                session.id.short()
            ))
        },
        opens: None,
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |target| {
            let destination = kept_out(target).ok()?.id.as_str().to_string();
            Some(Box::new(move |ctx| {
                Box::pin(async move {
                    let outcome = steering_include_apply(ctx, &destination)?;
                    Ok(outcome.text.render(ctx.command_prefix()))
                })
            }))
        },
    },
    ActionSpec {
        verb: Some(Verb::AccessTrust),
        key: "t",
        label: "Trust",
        applies: |target, _| trusted_next(target).map(drop),
        command: |target| match trusted_next(target).ok()? {
            Grant::User(_) => {
                let (person, _) = person(target).ok()?;
                Some(format!(
                    ".mesh access trust user {}",
                    who(target.view, person)
                ))
            }
            Grant::Session(destination) => {
                Some(format!(".mesh access trust session {destination}"))
            }
        },
        opens: None,
        job: |target| match trusted_next(target).ok()? {
            Grant::User(identity) => Some(trust_user(identity)),
            Grant::Session(destination) => Some(trust_session(destination)),
        },
        danger: false,
        core_confirms: true,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::AccessRevoke),
        key: "v",
        label: "Revoke trust for every session of {}…", // debris-exempt: the ellipsis is drawn
        applies: |target, _| match person(target)? {
            (_, Standing::Trusted) => Ok(()),
            _ => Err(NOT_TRUSTED),
        },
        command: |target| {
            let (person, _) = person(target).ok()?;
            Some(format!(
                ".mesh access revoke user {}",
                who(target.view, person)
            ))
        },
        opens: None,
        job: |target| {
            let identity = person(target).ok()?.0.id.as_str().to_string();
            Some(Box::new(move |cx| {
                Box::pin(async move {
                    let store = trust_store(&cx)?;
                    let confirm = untrust_user_confirm(cx.app, &store, &identity, None)?;
                    confirmed(&cx, confirm, |consent| {
                        untrust_user_core(&cx, &identity, consent)
                    })
                    .await
                })
            }))
        },
        danger: true,
        core_confirms: true,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::AccessBlock),
        key: "b",
        label: "Block {}…", // debris-exempt: the ellipsis is drawn
        applies: |target, _| match person(target)? {
            (_, Standing::Blocked) => Err(BLOCKED),
            _ => Ok(()),
        },
        command: |target| {
            let (person, _) = person(target).ok()?;
            Some(format!(
                ".mesh access block user {}",
                who(target.view, person)
            ))
        },
        opens: None,
        job: |target| {
            let identity = person(target).ok()?.0.id.as_str().to_string();
            Some(block_user(identity))
        },
        danger: true,
        core_confirms: true,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::AccessForget),
        key: "F",
        label: "Forget everything about {}…", // debris-exempt: the ellipsis is drawn
        applies: |target, _| person(target).map(drop),
        command: |target| {
            let (person, _) = person(target).ok()?;
            Some(format!(
                ".mesh access forget user {}",
                who(target.view, person)
            ))
        },
        opens: None,
        job: |target| {
            let identity = person(target).ok()?.0.id.as_str().to_string();
            Some(Box::new(move |cx| {
                Box::pin(async move {
                    let store = trust_store(&cx)?;
                    let confirm = forget_confirm(cx.app, &store, &identity, None)?;
                    confirmed(&cx, confirm, |consent| forget_core(&cx, &identity, consent)).await
                })
            }))
        },
        danger: true,
        core_confirms: true,
        call: |_| None,
    },
];

pub(crate) fn actions() -> &'static [ActionSpec] {
    ACTIONS
}

/// Blocks every session of the user as `.mesh access block user` does; one
/// blocked already is told so with nothing asked.
pub(in crate::tui::popups::mesh) fn block_user(identity: String) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let store = trust_store(&cx)?;
            let target = UserTarget {
                identity: &identity,
                via: None,
            };
            match block_user_confirm(cx.app, &store, target, None) {
                Confirmation::Settled(lines) => Ok(settled(lines)),
                Confirmation::Needed(Ask { confirm, .. }) => {
                    confirmed(&cx, confirm, |consent| {
                        block_user_core(&cx, &identity, None, consent)
                    })
                    .await
                }
            }
        })
    })
}

/// The person or the session a row stands for.
enum Peer<'a> {
    User(&'a Person, Standing),
    Session(&'a Person, &'a Session),
}

fn peer<'a>(target: &Target<'a>) -> Option<Peer<'a>> {
    match target.key? {
        RowKey::User { standing, id } => target
            .view
            .people
            .iter()
            .find(|person| person.id == *id)
            .map(|person| Peer::User(person, *standing)),
        RowKey::Session(id) => {
            find_session(target.view, id).map(|(person, session)| Peer::Session(person, session))
        }
        _ => None,
    }
}

fn find_session<'a>(view: &'a MeshView, id: &SessionId) -> Option<(&'a Person, &'a Session)> {
    view.people.iter().find_map(|person| {
        person
            .sessions
            .iter()
            .find(|session| session.id == *id)
            .map(|session| (person, session))
    })
}

/// How a command line names `person`: their name when the REPL would resolve
/// it to them alone, as one shell word, else their whole identity hash.
/// Session names share the namespace, so a clash with one also rules the
/// name out, and so does a control or format character, which `printable`
/// would drop from what the user reads.
pub(in crate::tui::popups::mesh) fn who(view: &MeshView, person: &Person) -> String {
    let name = person.name.as_str();
    let one_word = !name.is_empty()
        && !name.starts_with('-')
        && !name.chars().all(|c| c.is_ascii_hexdigit())
        && printable(name) == name
        && !name
            .chars()
            .any(|c| c.is_whitespace() || matches!(c, '/' | '"' | '\''));
    let spelled = name.to_lowercase();
    let names = view.people.iter().flat_map(|other| {
        std::iter::once(other.name.as_str())
            .chain(other.sessions.iter().map(|session| session.name.as_str()))
    });
    let unique = names
        .filter(|other| other.to_lowercase() == spelled)
        .count()
        == 1;
    if one_word && unique {
        name.to_string()
    } else {
        person.id.as_str().to_string()
    }
}

/// The highlighted session, when a card can be asked of it.
fn card_session<'a>(target: &Target<'a>) -> Result<&'a Session, &'static str> {
    match peer(target) {
        Some(Peer::Session(_, session)) if session.presence == Presence::ThisSession => {
            Err(THIS_SESSION)
        }
        Some(Peer::Session(_, session)) => Ok(session),
        _ => Err(NOT_A_SESSION),
    }
}

/// The session a new message goes to, or a placeholder for one of the
/// highlighted person's sessions.
fn message_to(target: &Target<'_>) -> Result<String, &'static str> {
    match peer(target) {
        Some(Peer::User(..)) => Ok("<session>".to_string()),
        Some(Peer::Session(..)) => {
            card_session(target).map(|session| session.id.as_str().to_string())
        }
        None => Err(NOT_A_ROW),
    }
}

/// The session a new message is addressed to: the one highlighted, else the
/// highlighted person's only session one can go to.
fn addressee<'a>(target: &Target<'a>) -> Option<&'a SessionId> {
    let open = |session: &&Session| {
        session.presence != Presence::ThisSession && session.standing != Standing::Blocked
    };
    match peer(target)? {
        Peer::Session(_, session) => Some(session).filter(open).map(|session| &session.id),
        Peer::User(person, _) => {
            match person.sessions.iter().filter(open).collect::<Vec<_>>()[..] {
                [only] => Some(&only.id),
                _ => None,
            }
        }
    }
}

/// The person a rename names: the one highlighted, or the one whose session is.
fn renamed<'a>(target: &Target<'a>) -> Result<&'a Person, &'static str> {
    match peer(target) {
        Some(Peer::User(person, _)) => Ok(person),
        Some(Peer::Session(_, session)) if session.standing == Standing::Me => Err(YOURS),
        Some(Peer::Session(person, _)) => Ok(person),
        None => Err(NOT_A_ROW),
    }
}

fn message_command(target: &Target<'_>) -> Option<String> {
    Some(format!(".mesh messaging send {}", message_to(target).ok()?))
}

fn open_message(target: &Target<'_>) -> OpenModal {
    message_form(target.view, addressee(target))
}

fn rename_command(target: &Target<'_>) -> Option<String> {
    let person = renamed(target).ok()?;
    Some(format!(
        ".mesh people name {} {RENAME_PLACEHOLDER}",
        who(target.view, person)
    ))
}

fn rename_job(target: &Target<'_>) -> Option<CoreJob> {
    let person = renamed(target).ok()?;
    let identity = person.id.as_str().to_string();
    let name = printable(&person.name);
    Some(Box::new(move |cx| {
        Box::pin(async move { rename(&cx, &identity, &name).await })
    }))
}

fn info_command(target: &Target<'_>) -> Option<String> {
    Some(format!(".mesh people info {}", described(target).ok()?.0))
}

fn info_job(target: &Target<'_>) -> Option<CoreJob> {
    let (_, subject) = described(target).ok()?;
    Some(Box::new(move |cx| {
        Box::pin(async move { people_info_core(&cx, &subject).await })
    }))
}

/// What `people info` is asked about, and how its command line names it.
fn described(target: &Target<'_>) -> Result<(String, InfoSubject), &'static str> {
    match peer(target) {
        Some(Peer::User(person, _)) => {
            let identity = person.id.as_str().to_string();
            Ok((who(target.view, person), InfoSubject::User(identity)))
        }
        Some(Peer::Session(..)) => {
            let destination = card_session(target)?.id.as_str().to_string();
            Ok((destination.clone(), InfoSubject::Session(destination)))
        }
        None => Err(NOT_A_ROW),
    }
}

/// The highlighted person and the standing their row is under; never the
/// user, whose sessions sit under no person row.
fn person<'a>(target: &Target<'a>) -> Result<(&'a Person, Standing), &'static str> {
    match peer(target) {
        Some(Peer::User(person, standing)) => Ok((person, standing)),
        Some(Peer::Session(..)) => Err(NOT_A_PERSON),
        None => Err(NOT_A_ROW),
    }
}

/// Whether a session's row is highlighted, where an action that names the
/// person on theirs keeps a label that names no one.
fn session_row(target: &Target<'_>) -> Result<(), &'static str> {
    match peer(target) {
        Some(Peer::Session(..)) => Ok(()),
        Some(Peer::User(..)) => Err(NOT_A_SESSION),
        None => Err(NOT_A_ROW),
    }
}

/// The highlighted person when they may be granted steering, and whether
/// they hold a grant now.
fn steerable<'a>(target: &Target<'a>) -> Result<(&'a Person, bool), &'static str> {
    let (person, standing) = person(target)?;
    if !may_steer(standing) {
        return Err(UNSTEERABLE);
    }
    Ok((person, target.view.grant(person).is_some()))
}

/// Whether a person of `standing` can be granted steering: the core refuses
/// anyone blocked or off the trust list.
fn may_steer(standing: Standing) -> bool {
    matches!(standing, Standing::Trusted | Standing::Known)
}

/// The highlighted person when they hold a steering grant.
fn granted<'a>(target: &Target<'a>) -> Result<&'a Person, &'static str> {
    let (person, _) = person(target)?;
    match target.view.grant(person) {
        Some(_) => Ok(person),
        None => Err(NO_GRANT),
    }
}

fn grant_command(target: &Target<'_>) -> Option<String> {
    let (person, _) = steerable(target).ok()?;
    Some(format!(
        ".mesh steering grant user {} --max-per-hour N",
        who(target.view, person)
    ))
}

/// The highlighted session when it can be kept out of steering: anyone's
/// but the user's own.
fn excludable<'a>(target: &Target<'a>) -> Result<&'a Session, &'static str> {
    match peer(target) {
        Some(Peer::Session(_, session)) if session.standing == Standing::Me => Err(YOURS),
        Some(Peer::Session(_, session)) => Ok(session),
        _ => Err(NOT_A_SESSION),
    }
}

/// The highlighted session when it is kept out of steering, here or in
/// every session of the user's.
fn kept_out<'a>(target: &Target<'a>) -> Result<&'a Session, &'static str> {
    let session = excludable(target)?;
    match session.kept_out {
        Some(_) => Ok(session),
        None => Err(NOT_KEPT_OUT),
    }
}

/// Whom `t` trusts: a person, every session of theirs, or one session.
enum Grant {
    User(String),
    Session(String),
}

fn trusted_next(target: &Target<'_>) -> Result<Grant, &'static str> {
    match peer(target) {
        Some(Peer::User(person, standing)) => {
            trustable(standing).map(|()| Grant::User(person.id.as_str().to_string()))
        }
        Some(Peer::Session(_, session)) => {
            trustable(session.standing).map(|()| Grant::Session(session.id.as_str().to_string()))
        }
        None => Err(NOT_A_ROW),
    }
}

fn trustable(standing: Standing) -> Result<(), &'static str> {
    match standing {
        Standing::Known | Standing::Untrusted => Ok(()),
        Standing::Trusted => Err(TRUSTED),
        Standing::Blocked => Err(BLOCKED),
        Standing::Me => Err(YOURS),
    }
}

/// Asks the user for the name they call `identity` by and gives it; an
/// empty answer changes nothing.
async fn rename(cx: &CoreCx<'_>, identity: &str, name: &str) -> Result<CoreOutcome> {
    match asked_text(cx, &format!("Your name for {name}:"))? {
        Some(alias) => people_name_core(cx, identity, Some(&alias)).await,
        None => Ok(CoreOutcome::empty()),
    }
}

fn known_sessions(view: &MeshView) -> HashSet<String> {
    view.people
        .iter()
        .flat_map(|person| &person.sessions)
        .map(|session| session.id.as_str().to_string())
        .collect()
}

/// Pins `destination`, or unpins it, in the pins as the file holds them now,
/// dropping the pins of sessions no longer `known`. A file that cannot be
/// read is left as it is.
fn toggle_pin(
    loaded: Result<MeshPinStore>,
    destination: &str,
    known: &HashSet<String>,
) -> Result<CoreOutcome> {
    let mut store = loaded?;
    store.toggle(destination);
    store.retain(|pinned| known.contains(pinned));
    store.save()?;
    Ok(CoreOutcome::empty())
}

fn rows(view: &MeshView, now: SystemTime) -> Tree {
    let options = PeopleOptions {
        tags: true,
        this_session_note: true,
        lead: pin_mark,
    };
    tree::people_with(view, &[], false, now, &options)
}

fn pin_mark(view: &MeshView, session: &Session) -> Option<Segment> {
    is_pinned(view, &session.id).then(|| (PINNED.to_string(), Tone::Attention))
}

fn is_pinned(view: &MeshView, session: &SessionId) -> bool {
    view.pinned.contains(session)
}

fn menu_title(target: &Target<'_>) -> String {
    let name = match peer(target) {
        Some(Peer::User(person, _)) => printable(&person.name),
        Some(Peer::Session(_, session)) => printable(&session.name),
        None => return MENU_TITLE.to_string(),
    };
    format!("{name}: {MENU_TITLE}")
}

/// The actions that apply to the row, and pinning while the pin file cannot
/// be read, so the menu says why it does nothing.
fn shown(target: &Target<'_>, spec: &ActionSpec, cx: &PopupCx) -> bool {
    match (spec.applies)(target, cx) {
        Ok(()) => true,
        Err(reason) => reason == PINS_UNREADABLE,
    }
}

/// What the area does on a refresh tick: one job that fetches every pinned
/// card in turn, since a pop-up runs one job at a time.
pub(crate) fn on_tick(view: &MeshView, _cx: &PopupCx) -> PopupOutcome {
    if view.pinned.is_empty() {
        return PopupOutcome::None;
    }
    let due = due(view);
    PopupOutcome::Run(core_job(move |cx| {
        Box::pin(async move {
            let cx = &cx;
            refresh_each(due, move |destination| async move {
                capture_core(people_status_core(cx, &destination, &destination))
                    .await
                    .1
            })
            .await
        })
    }))
}

/// The sessions a tick fetches the cards of, in the order they were pinned.
fn due(view: &MeshView) -> Vec<String> {
    view.pinned
        .iter()
        .map(|session| session.as_str().to_string())
        .collect()
}

/// Fetches each card for the copy the mesh keeps, which the reload after the
/// job draws, so nothing a fetch prints, returns or fails with reaches the
/// screen or the transcript.
async fn refresh_each<F, Fut>(sessions: Vec<String>, fetch: F) -> Result<CoreOutcome>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Result<CoreOutcome>>,
{
    for destination in sessions {
        if let Err(err) = fetch(destination).await {
            debug!("a pinned session's card was not refreshed: {err:#}");
        }
    }
    Ok(CoreOutcome::empty())
}

fn detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let view = target.view;
    match target.key? {
        RowKey::Session(id) => {
            let (person, session) = find_session(view, id)?;
            Some(card_pane(view, person, session, target.now, tone))
        }
        RowKey::User { id, standing } => {
            let person = view.people.iter().find(|person| person.id == *id)?;
            Some(person_pane(view, person, *standing, target.now, tone))
        }
        _ => None,
    }
}

/// A person's pane: how far they are trusted, whether they may steer the
/// user and which of their sessions are kept out of it, their sessions, and
/// what a grant lets them do.
fn person_pane(
    view: &MeshView,
    person: &Person,
    standing: Standing,
    now: SystemTime,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let name = printable(&person.name);
    let count = match person.sessions.len() {
        1 => "1 session".to_string(),
        n => format!("{n} sessions"),
    };
    let (trust, why) = person_trust(person, standing);
    let mut fields = Section::new("").field_line(
        "Trust",
        toned_value(trust, Tone::Standing(standing), why, tone),
    );
    let grant = view.grant(person);
    let kept_out: Vec<(&Session, KeptOut)> = person
        .sessions
        .iter()
        .filter_map(|session| session.kept_out.map(|place| (session, place)))
        .collect();
    if grant.is_some() || !kept_out.is_empty() {
        let steering = match grant {
            Some(grant) => Line::from(vec![
                Span::styled(
                    "Granted",
                    tone(Tone::Delegated).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{BETWEEN}{}", printable(&grant.bound_text)),
                    tone(Tone::Faded),
                ),
            ]),
            None => toned_value("Not granted".to_string(), Tone::Faded, None, tone),
        };
        let lead =
            |name: &str| Span::styled(format!("{name:<RULED_VALUE_COLUMN$}"), tone(Tone::Faded));
        fields = fields.hanging_line(lead("Steering"), steering);
        for (session, place) in kept_out {
            let place = match place {
                KeptOut::EverySession => "in every session of yours",
                KeptOut::ThisSession => "in this session",
            };
            fields = fields.hanging_line(
                lead(""),
                toned_value(
                    "Kept out".to_string(),
                    Tone::Name,
                    Some(format!("{}, {place}", printable(&session.name))),
                    tone,
                ),
            );
        }
    }
    if !person.sessions.is_empty() {
        let sessions: Vec<String> = person
            .sessions
            .iter()
            .map(|session| format!("{} ({})", printable(&session.name), heard(session, now)))
            .collect();
        fields = fields.field_styled("Sessions", sessions.join(", "), tone(Tone::Name));
    }
    let details = person.sessions.iter().fold(
        Section::collapsible(PERSON_DETAILS).field("User", printable(person.id.as_str())),
        |details, session| details.field(printable(&session.name), printable(session.id.as_str())),
    );
    let mut pane = DetailPane::new(format!("{TITLE_MARK} {name}"))
        .ruled()
        .title_style(tone(TITLE_TONE).add_modifier(Modifier::BOLD))
        .status(Span::styled(count, tone(Tone::Faded)))
        .footer(if may_steer(standing) {
            PERSON_FOOTER
        } else {
            UNSTEERABLE_FOOTER
        })
        .section(fields)
        .section(details);
    if grant.is_some() {
        pane = pane.section(Section::new("").rule().wrapped(
            Span::raw("  "),
            format!(
                "Steering: a proposal from any session of {name} is put to the model working \
                 for you, which may answer it and act on it without asking you first."
            ),
            tone(Tone::Faded),
        ));
    }
    pane
}

/// How a person stands with the user, and the scope of that trust.
fn person_trust(person: &Person, standing: Standing) -> (String, Option<String>) {
    match standing {
        Standing::Trusted if !person.every_session => (
            "Trusted".to_string(),
            Some("some of their sessions".to_string()),
        ),
        _ => trust_text(person, standing),
    }
}

/// Whether a session is online, else since when it has been quiet or gone.
fn heard(session: &Session, now: SystemTime) -> String {
    let since = |lead: &str, at: Option<SystemTime>| match at {
        Some(at) => format!("{lead} {}", elapsed(at, now)),
        None => lead.to_string(),
    };
    match session.presence {
        Presence::ThisSession => "this session".to_string(),
        Presence::Online => "online".to_string(),
        Presence::Quiet => since("quiet", session.last_heard),
        Presence::Left => since("left", session.left_at),
        Presence::Unheard => "never seen".to_string(),
    }
}

/// A session's last card, how it stands with the user and when it was last
/// heard, and whether it is pinned; only what the mesh holds is shown.
fn card_pane(
    view: &MeshView,
    person: &Person,
    session: &Session,
    now: SystemTime,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let pinned = is_pinned(view, &session.id);
    let mut pane = DetailPane::new(format!(
        "{TITLE_MARK} {} ({})",
        printable(&session.name),
        printable(&person.name)
    ))
    .ruled()
    .title_style(tone(TITLE_TONE).add_modifier(Modifier::BOLD))
    .footer(card_footer(session, pinned));
    let mut fields = Section::new("");
    if let Some(card) = &session.card {
        if let Some(served) = card.served_at {
            pane = pane.status(Span::styled(
                format!("card is {} old", elapsed(served, now)),
                tone(Tone::Faded),
            ));
        }
        fields = card_fields(fields, card, tone);
    }
    let (trust, why) = trust_text(person, session.standing);
    fields = fields.field_line(
        "Trust",
        toned_value(trust, Tone::Standing(session.standing), why, tone),
    );
    if let Some(heard) = session.last_heard {
        fields = fields.field("Last seen", format!("{} ago", elapsed(heard, now)));
    }
    pane = pane.section(fields);
    if let Some(refusal) = &view.pins_refusal {
        pane = pane.section(
            Section::new("")
                .rule()
                .text(PINS_UNREADABLE)
                .text(printable(refusal)),
        );
    } else if pinned {
        pane = pane.section(Section::new("").rule().wrapped(
            Span::raw("  "),
            "Pinned: refreshes every few minutes; s fetches now.",
            tone(Tone::Faded),
        ));
    }
    pane
}

/// The keys that act on the card's session, as the pane's footer names them.
fn card_footer(session: &Session, pinned: bool) -> &'static [&'static str] {
    if session.presence == Presence::ThisSession {
        return &[];
    }
    match (session.standing == Standing::Me, pinned) {
        (false, false) => &["s refresh", "p pin", "n message", "r rename"],
        (false, true) => &["s refresh", "p unpin", "n message", "r rename"],
        (true, false) => &["s refresh", "p pin", "n message"],
        (true, true) => &["s refresh", "p unpin", "n message"],
    }
}

/// A field value whose main part has its own tone and whose qualifier after
/// the separator is faded.
fn toned_value(
    main: String,
    main_tone: Tone,
    secondary: Option<String>,
    tone: &dyn Fn(Tone) -> Style,
) -> Line<'static> {
    let mut spans = vec![Span::styled(main, tone(main_tone))];
    if let Some(secondary) = secondary {
        spans.push(Span::styled(
            format!("{BETWEEN}{secondary}"),
            tone(Tone::Faded),
        ));
    }
    Line::from(spans)
}

fn card_fields(mut fields: Section, card: &Card, tone: &dyn Fn(Tone) -> Style) -> Section {
    let (activity, activity_tone) = match card.activity {
        Activity::Working => ("Working", Tone::Presence(Presence::Online)),
        Activity::Idle => ("Idle", Tone::Text),
        Activity::Unknown => ("Unknown", Tone::Text),
    };
    let since = card.since.map(|since| {
        let clock = DateTime::<Utc>::from(since).with_timezone(&zone());
        format!("since {}", clock.format("%H:%M"))
    });
    fields = fields.field_line(
        "Doing",
        toned_value(activity.to_string(), activity_tone, since, tone),
    );
    if let Some(objective) = &card.objective {
        fields = fields.field("Objective", printable(objective));
    }
    if let Some(repo) = &card.repo {
        let branch = repo
            .branch
            .as_ref()
            .map(|branch| format!("on {}", printable(branch)));
        fields = fields.field_line(
            "Repo",
            toned_value(printable(&repo.name), Tone::Text, branch, tone),
        );
    }
    if let Some(todo) = &card.todo {
        if let Some(goal) = &todo.goal {
            fields = fields.field("Plan", printable(goal));
        }
        fields = fields.field_line(
            "Todo",
            toned_value(
                format!("{} of {} done", todo.done, todo.total),
                Tone::Text,
                None,
                tone,
            ),
        );
    }
    if let Some(about) = &card.about {
        fields = fields.field("About", printable(about));
    }
    fields
}

/// How a session of `person` stands with the user, and the scope of that
/// trust.
fn trust_text(person: &Person, standing: Standing) -> (String, Option<String>) {
    match standing {
        Standing::Me => ("You".to_string(), None),
        Standing::Trusted if person.every_session => (
            "Trusted".to_string(),
            Some(format!("every session of {}", printable(&person.name))),
        ),
        Standing::Trusted => ("Trusted".to_string(), Some("this session only".to_string())),
        Standing::Known => ("Known, not trusted".to_string(), None),
        Standing::Untrusted => ("Not trusted".to_string(), None),
        Standing::Blocked => ("Blocked".to_string(), None),
    }
}

/// How long after `from` `to` is, in its largest whole unit.
fn elapsed(from: SystemTime, to: SystemTime) -> String {
    let secs = to.duration_since(from).map_or(0, |span| span.as_secs());
    match secs {
        0..60 => format!("{secs} s"),
        60..3_600 => format!("{} min", secs / 60),
        3_600..86_400 => format!("{} h", secs / 3_600),
        _ => format!("{} d", secs / 86_400),
    }
}

/// The zone clock times are shown in: the user's, but UTC under test so a
/// drawn screen does not depend on where it is drawn.
#[cfg(not(test))]
fn zone() -> FixedOffset {
    *Local::now().offset()
}

#[cfg(test)]
fn zone() -> FixedOffset {
    FixedOffset::east_opt(0).expect("a zero offset is in range")
}

#[cfg(test)]
mod tests {
    use super::super::super::dialogs::{Modal, compose};
    use super::super::super::fixtures::{self, session_id, user_id};
    use super::super::super::test_support::{CX, loaded, open_on, press, select, state_of};
    use super::super::super::{State, Tab};
    use super::*;
    use crate::config::AppState;
    use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
    use crate::testing::TestConfigDirGuard;
    use crate::tui::control::TurnOutcome;
    use crate::tui::notice_center::side_by_side;
    use crate::tui::popups::kit::actions::{Action, command_line};
    use crate::tui::popups::run::{PopupJob, RunId};
    use crate::tui::popups::{PopupId, PopupKey, RunResult};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;

    /// A scratch dir holding a pin file, removed when dropped.
    struct PinsDir(PathBuf);

    impl PinsDir {
        /// The pin file holds `contents`, or is missing for `None`.
        fn new(label: &str, contents: Option<&str>) -> Self {
            let dir = crate::utils::temp_file(label, "");
            fs::create_dir_all(&dir).unwrap();
            let pins = Self(dir);
            if let Some(contents) = contents {
                fs::write(pins.file(), contents).unwrap();
            }
            pins
        }

        fn file(&self) -> PathBuf {
            self.0.join("mesh-pins.yaml")
        }

        fn load(&self) -> Result<MeshPinStore> {
            MeshPinStore::load_from(self.file())
        }
    }

    impl Drop for PinsDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn pinned(hashes: &[&str]) -> String {
        let mut yaml = "version: 1\nsessions:\n".to_string();
        for hash in hashes {
            yaml.push_str(&format!("- {hash}\n"));
        }
        yaml
    }

    fn pinned_view(names: &[&str]) -> MeshView {
        fixtures::view_with(|view| {
            view.pinned = names.iter().map(|name| session_id(name)).collect();
        })
    }

    fn unreadable_view() -> MeshView {
        fixtures::view_with(|view| {
            view.pins_refusal = Some("mesh-pins.yaml has store version 99".to_string());
        })
    }

    fn contacts(view: MeshView) -> State {
        let mut state = loaded(view);
        state.tab = Tab::Contacts;
        state.rebuild();
        state.on_context(&CX);
        state
    }

    fn session_key(name: &str) -> RowKey {
        RowKey::Session(session_id(name))
    }

    fn user_key(standing: Standing, name: &str) -> RowKey {
        RowKey::User {
            standing,
            id: user_id(name),
        }
    }

    fn marked_rows(state: &State) -> Vec<RowKey> {
        let mark = (PINNED.to_string(), Tone::Attention);
        state
            .tree
            .visible(&state.folds)
            .filter(|row| row.segments(false).contains(&mark))
            .map(|row| row.key.clone())
            .collect()
    }

    fn spec(key: &str) -> &'static ActionSpec {
        actions()
            .iter()
            .find(|spec| spec.key == key)
            .unwrap_or_else(|| panic!("no action takes {key}"))
    }

    fn action_on(view: &MeshView, row: &RowKey, key: &str) -> Action {
        let target = Target {
            key: Some(row),
            view,
            now: fixtures::now(),
        };
        spec(key).to_action(&target, &CX)
    }

    fn core_of(outcome: PopupOutcome) -> PopupJob {
        match outcome {
            PopupOutcome::Run(job @ PopupJob::Core(_)) => job,
            _ => panic!("no core job was asked for"),
        }
    }

    /// Runs `job` as the area's runner does, on a state with the mesh off,
    /// returning what it printed beside its result.
    fn run_with(job: PopupJob, prompter: &ScriptedPrompter) -> (String, Result<CoreOutcome>) {
        let PopupJob::Core(job) = job else {
            panic!("not a core job");
        };
        let app = AppState::test_default();
        let abort = crate::utils::create_abort_signal();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(capture_core(job(CoreCx {
                app: &app,
                abort: &abort,
                prompter,
            })))
    }

    fn run(job: PopupJob) -> (String, Result<CoreOutcome>) {
        run_with(job, &ScriptedPrompter::refusing())
    }

    #[test]
    fn p_pins_a_session_the_next_view_marks_it_and_p_again_unpins_it() {
        let pins = PinsDir::new("contacts-pin", None);
        let known = known_sessions(&fixtures::view());
        let ephemeris = session_id("ephemeris");
        assert!(marked_rows(&contacts(fixtures::view())).is_empty());

        toggle_pin(pins.load(), ephemeris.as_str(), &known).unwrap();
        assert_eq!(pins.load().unwrap().sessions(), [ephemeris.as_str()]);
        let marked = vec![session_key("ephemeris")];
        assert_eq!(marked_rows(&contacts(pinned_view(&["ephemeris"]))), marked);

        toggle_pin(pins.load(), ephemeris.as_str(), &known).unwrap();
        assert!(pins.load().unwrap().sessions().is_empty());
    }

    /// `p` pressed through the frame saves to the pin file in the config dir.
    #[test]
    #[serial]
    fn p_through_the_frame_writes_the_pin_file() {
        let guard = TestConfigDirGuard::new("contacts-pin-key");
        let mut state = contacts(fixtures::view());
        select(&mut state, &session_key("ephemeris"));

        run(core_of(state.on_key(PopupKey::Act('p'), &CX)))
            .1
            .unwrap();

        let store = MeshPinStore::load_from(guard.path.join("mesh-pins.yaml")).unwrap();
        assert_eq!(store.sessions(), [session_id("ephemeris").as_str()]);
    }

    #[test]
    fn an_unreadable_pin_file_draws_no_mark_and_p_never_writes_over_it() {
        let ephemeris = session_id("ephemeris");
        let malformed = format!("sessions:\n  {}: [unclosed\n", ephemeris.as_str());
        let pins = PinsDir::new("contacts-malformed", Some(&malformed));
        let view = unreadable_view();
        let mut state = contacts(view.clone());
        assert!(marked_rows(&state).is_empty());

        let key = session_key("ephemeris");
        assert!(action_on(&view, &key, "p").disabled.is_some());
        select(&mut state, &key);
        assert!(matches!(
            state.on_key(PopupKey::Act('p'), &CX),
            PopupOutcome::None
        ));
        let known = known_sessions(&view);
        assert!(toggle_pin(pins.load(), ephemeris.as_str(), &known).is_err());
        assert_eq!(fs::read_to_string(pins.file()).unwrap(), malformed);
    }

    /// The notice sits in the card pane, drawn with the view rather than
    /// raised on each tick, and the menu says why `p` does nothing.
    #[test]
    fn an_unreadable_pin_file_is_one_notice_in_the_card_pane() {
        let mut harness = on_contacts(120, 36, unreadable_view());
        select(state_of(&mut harness), &session_key("ephemeris"));
        let screen = harness.draw();
        let notice = "The pin file could not be read";
        assert!(PINS_UNREADABLE.starts_with(notice));
        assert_eq!(screen.matches(notice).count(), 1, "{screen}");
        assert!(matches!(
            on_tick(&unreadable_view(), &CX),
            PopupOutcome::None
        ));

        press(&mut harness, KeyCode::Char(' '));
        let menu = harness.draw();
        assert!(menu.contains(PINS_UNREADABLE), "{menu}");
    }

    #[test]
    fn a_pin_of_a_session_no_longer_known_is_dropped_on_save() {
        let gone = "0f".repeat(16);
        let pins = PinsDir::new("contacts-gone", Some(&pinned(&[&gone])));
        let review = session_id("review");

        toggle_pin(
            pins.load(),
            review.as_str(),
            &known_sessions(&fixtures::view()),
        )
        .unwrap();

        assert_eq!(pins.load().unwrap().sessions(), [review.as_str()]);
    }

    #[test]
    fn a_tick_is_one_job_over_every_pinned_session_and_no_other() {
        let (ephemeris, review) = (session_id("ephemeris"), session_id("review"));
        assert!(matches!(
            on_tick(&fixtures::view(), &CX),
            PopupOutcome::None
        ));
        let view = pinned_view(&["ephemeris", "review"]);

        assert_eq!(due(&view), [ephemeris.as_str(), review.as_str()]);
        core_of(on_tick(&view, &CX));

        let fetched = Mutex::new(Vec::new());
        let outcome = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(refresh_each(due(&view), |destination| {
                fetched.lock().unwrap().push(destination);
                async { Ok(CoreOutcome::empty()) }
            }));
        assert!(outcome.is_ok());
        assert_eq!(
            fetched.into_inner().unwrap(),
            [ephemeris.as_str(), review.as_str()]
        );
    }

    #[test]
    fn a_tick_run_shows_no_banner_whether_its_fetches_succeed_or_fail() {
        let view = pinned_view(&["ephemeris"]);
        let mut state = contacts(view.clone());

        let (printed, failed) = run(core_of(on_tick(&view, &CX)));
        let answered = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(refresh_each(due(&view), |_| async {
                Ok(CoreOutcome {
                    text: "Working on the parser".into(),
                    warnings: vec!["the card is stale".into()],
                })
            }));
        for outcome in [failed, answered] {
            let outcome = outcome.unwrap();
            assert_eq!(outcome.text, Default::default());
            assert!(outcome.warnings.is_empty());
        }
        assert_eq!(printed, "");
        state.on_result(RunResult {
            output: printed,
            error: None,
            cancelled: false,
        });
        assert!(state.banner.is_none());
    }

    #[test]
    fn a_tick_run_that_ends_after_the_screen_closed_leaves_the_transcript_alone() {
        let view = pinned_view(&["ephemeris"]);
        let mut harness = on_contacts(120, 36, view.clone());
        let job = core_of(on_tick(&view, &CX));
        harness.app.popup_run = Some((RunId(9), PopupId::Mesh));
        press(&mut harness, KeyCode::Esc);
        assert_eq!(harness.app.top_popup(), None);
        let cells = harness.app.transcript.len();

        let (captured, result) = run(job);
        let outcome = TurnOutcome {
            captured,
            warnings: result
                .unwrap()
                .warnings
                .iter()
                .map(|warning| warning.render(crate::config::CommandPrefix::Dot))
                .collect(),
            ..TurnOutcome::default()
        };
        harness.app.finish_popup_run(RunId(9), &outcome);
        assert_eq!(harness.app.transcript.len(), cells);
    }

    #[test]
    fn r_asks_for_the_name_and_an_empty_answer_changes_nothing() {
        let mut state = contacts(fixtures::view());
        select(&mut state, &user_key(Standing::Trusted, "Maki"));
        let job = core_of(state.on_key(PopupKey::Act('r'), &CX));
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Text(String::new())]);

        let (_, result) = run_with(job, &prompter);

        assert_eq!(result.unwrap().text, Default::default());
        let asked = prompter.requests();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].action, PromptAction::Input);
    }

    #[test]
    #[serial]
    fn e_with_nothing_remembered_says_so_and_asks_nothing() {
        let _guard = TestConfigDirGuard::new("contacts-forget-empty");
        let mut state = contacts(fixtures::view());
        select(&mut state, &user_key(Standing::Trusted, "Maki"));
        let job = core_of(state.on_key(PopupKey::Act('e'), &CX));
        let prompter = ScriptedPrompter::refusing();

        let (_, result) = run_with(job, &prompter);

        assert!(!result.unwrap().text.plain().is_empty());
        assert!(prompter.requests().is_empty());
    }

    /// Each action's key pressed on a row it applies to, as the user would.
    #[test]
    fn every_contacts_action_key_does_what_it_says() {
        let maki = user_key(Standing::Trusted, "Maki");
        let presses = [
            ("s", session_key("ephemeris")),
            ("p", session_key("ephemeris")),
            ("n", session_key("ephemeris")),
            ("n", maki.clone()),
            ("r", session_key("ephemeris")),
            ("r", maki.clone()),
            ("i", session_key("ephemeris")),
            ("i", maki.clone()),
            ("w", maki.clone()),
            ("e", maki.clone()),
            ("S", maki.clone()),
            ("o", session_key("ephemeris")),
            ("t", session_key("build-bot")),
            ("t", user_key(Standing::Known, "Jo")),
            ("v", maki.clone()),
            ("b", maki.clone()),
            ("F", maki.clone()),
        ];
        for spec in actions() {
            assert!(
                presses.iter().any(|(key, _)| *key == spec.key),
                "no test presses {}",
                spec.key
            );
        }
        for (key, row) in presses {
            let mut state = contacts(fixtures::view());
            select(&mut state, &row);
            let c = key.chars().next().unwrap();
            let outcome = state.on_key(PopupKey::Act(c), &CX);
            match key {
                "n" => {
                    assert!(matches!(outcome, PopupOutcome::None), "{key} on {row:?}");
                    assert_eq!(
                        state.modal.as_ref().map(|open| open.kind),
                        Some(Modal::Compose),
                        "{key} on {row:?}"
                    );
                }
                "o" => {
                    assert!(matches!(outcome, PopupOutcome::None), "{key} on {row:?}");
                    assert_eq!(
                        state.modal.as_ref().map(|open| open.kind),
                        Some(Modal::KeepOut),
                        "{key} on {row:?}"
                    );
                }
                "S" => {
                    assert!(matches!(outcome, PopupOutcome::None), "{key} on {row:?}");
                    assert!(state.modal.is_none(), "{key} on {row:?}");
                    assert!(state.banner.is_some(), "{key} on {row:?}");
                }
                _ => {
                    core_of(outcome);
                    assert!(state.modal.is_none(), "{key} on {row:?}");
                }
            }
        }
    }

    fn state_target<'a>(state: &'a State, row: &'a RowKey) -> Target<'a> {
        Target {
            key: Some(row),
            view: &state.view.as_ref().unwrap().view,
            now: fixtures::now(),
        }
    }

    /// `n` opens the message form addressed to the highlighted session, or
    /// to a person's only session, and leaves To empty for a person with more.
    #[test]
    fn n_addresses_the_session_or_a_persons_only_session() {
        let cases = [
            (session_key("ephemeris"), Some("ephemeris")),
            (user_key(Standing::Known, "Jo"), Some("build-bot")),
            (user_key(Standing::Trusted, "Maki"), None),
        ];
        for (row, to) in cases {
            let mut state = contacts(fixtures::view());
            select(&mut state, &row);
            state.on_key(PopupKey::Act('n'), &CX);
            let open = state.modal.as_deref().expect("the message form is open");
            assert_eq!(open.kind, Modal::Compose, "{row:?}");
            let expected = to.map(|name| session_id(name).as_str().to_string());
            assert_eq!(compose::addressed_to(open), expected, "{row:?}");
        }
    }

    /// Each key a card's footer names, pressed on that card's session.
    #[test]
    fn every_key_a_cards_footer_names_does_what_it_says() {
        let cards = [
            (fixtures::view(), "ephemeris"),
            (pinned_view(&["ephemeris"]), "ephemeris"),
            (fixtures::view(), "docs-rewrite"),
            (fixtures::view(), "parser-fix"),
        ];
        for (view, name) in cards {
            let row = session_key(name);
            let (_, session) = find_session(&view, &session_id(name)).unwrap();
            let footer = card_footer(session, is_pinned(&view, &session.id));
            assert_eq!(footer.is_empty(), name == "parser-fix", "{name}");
            for entry in footer {
                let mut state = contacts(view.clone());
                select(&mut state, &row);
                let c = entry.chars().next().unwrap();
                match state.on_key(PopupKey::Act(c), &CX) {
                    PopupOutcome::None if c == 'n' => assert_eq!(
                        state.modal.as_ref().map(|open| open.kind),
                        Some(Modal::Compose),
                        "{entry} on {name}"
                    ),
                    outcome => {
                        core_of(outcome);
                    }
                }
            }
        }
    }

    #[test]
    fn a_command_names_a_person_by_name_only_when_no_one_else_answers_to_it() {
        let maki = user_id("Maki");
        let named = |view: &MeshView| {
            let person = view.people.iter().find(|person| person.id == maki).unwrap();
            who(view, person)
        };
        let view = fixtures::view();
        assert_eq!(named(&view), "Maki");

        let clash = fixtures::view_with(|view| {
            let other = view
                .people
                .iter_mut()
                .find(|person| person.id != maki && !person.sessions.is_empty())
                .unwrap();
            other.sessions[0].name = "maki".into();
        });
        assert_eq!(named(&clash), maki.as_str());

        for name in ["Maki Ito", "-maki", "ma/ki", "ma\"ki", "deadbeef", ""] {
            let odd = fixtures::view_with(|view| {
                let person = view
                    .people
                    .iter_mut()
                    .find(|person| person.id == maki)
                    .unwrap();
                person.name = name.into();
            });
            assert_eq!(named(&odd), maki.as_str(), "{name:?}");
        }
    }

    #[test]
    fn a_name_with_a_format_character_in_it_never_reaches_a_command_line() {
        let maki = user_id("Maki");
        let named = |name: &str| {
            let view = fixtures::view_with(|view| {
                let person = view
                    .people
                    .iter_mut()
                    .find(|person| person.id == maki)
                    .unwrap();
                person.name = name.into();
            });
            let person = view.people.iter().find(|person| person.id == maki).unwrap();
            who(&view, person)
        };
        for name in [
            "Ma\u{202e}ik",
            "Ma\u{2066}ki\u{2069}",
            "Ma\u{200b}ki",
            "Ma\u{200d}ki",
            "\u{feff}Maki",
            "Maki\u{e0041}",
            "Ma\u{00ad}ki",
        ] {
            assert_eq!(named(name), maki.as_str(), "{name:?}");
        }
        let family = "Maki\u{1f468}\u{200d}\u{1f469}";
        assert_eq!(named(family), family);
        let persian = "\u{0645}\u{06cc}\u{200c}\u{062e}\u{0648}\u{0627}\u{0645}";
        assert_eq!(named(persian), persian);
    }

    #[test]
    fn an_action_left_out_for_a_row_names_why() {
        let view = fixtures::view();
        let this = session_key("parser-fix");
        for key in ["s", "p", "n", "r", "i", "t"] {
            assert!(action_on(&view, &this, key).disabled.is_some(), "{key}");
        }
        let maki = user_key(Standing::Trusted, "Maki");
        for key in ["s", "p", "t"] {
            assert!(action_on(&view, &maki, key).disabled.is_some(), "{key}");
        }
        let jo = user_key(Standing::Known, "Jo");
        assert!(action_on(&view, &jo, "v").disabled.is_some());
        let ephemeris = session_key("ephemeris");
        for key in ["w", "e", "v", "b", "F"] {
            assert!(
                action_on(&view, &ephemeris, key).disabled.is_some(),
                "{key}"
            );
        }
    }

    /// The keys the menu lists, each firing its action, once the highlight
    /// has moved down to `row`; a key two actions share is listed once.
    fn menu_keys(state: &mut State, row: &RowKey) -> Vec<&'static str> {
        select(state, row);
        let mut keys = Vec::new();
        for spec in actions() {
            let c = spec.key.chars().next().unwrap();
            if state.actions.fire(PopupKey::Act(c)).is_some() && !keys.contains(&spec.key) {
                keys.push(spec.key);
            }
        }
        keys
    }

    #[test]
    fn the_menu_leaves_out_what_does_not_apply_to_the_row() {
        let mut state = contacts(fixtures::view());
        assert!(menu_keys(&mut state, &session_key("parser-fix")).is_empty());
        let maki = user_key(Standing::Trusted, "Maki");
        let person = menu_keys(&mut state, &maki);
        assert_eq!(person, ["n", "r", "i", "w", "e", "S", "v", "b", "F"]);
        let session = menu_keys(&mut state, &session_key("ephemeris"));
        assert_eq!(session, ["s", "p", "n", "r", "i", "o"]);
        let known = menu_keys(&mut state, &session_key("build-bot"));
        assert!(known.contains(&"t"), "{known:?}");
    }

    /// The menu's rows top to bottom, each its key, label and command, read
    /// by walking the highlight down from the first.
    fn menu_rows(state: &mut State, row: &RowKey) -> Vec<(&'static str, String, Option<String>)> {
        select(state, row);
        state.on_key(PopupKey::Space, &CX);
        let mut rows = Vec::new();
        while let Some(action) = state.actions.highlighted() {
            let shown = (action.key, action.named_label(), action.command.clone());
            if rows.contains(&shown) {
                break;
            }
            rows.push(shown);
            state.on_key(PopupKey::Down, &CX);
        }
        state.on_key(PopupKey::Esc, &CX);
        rows
    }

    fn keys_of(rows: &[(&'static str, String, Option<String>)]) -> Vec<&'static str> {
        rows.iter().map(|(key, ..)| *key).collect()
    }

    fn row_of<'a>(
        rows: &'a [(&'static str, String, Option<String>)],
        key: &str,
    ) -> &'a (&'static str, String, Option<String>) {
        rows.iter()
            .find(|(shown, ..)| *shown == key)
            .unwrap_or_else(|| panic!("no row takes {key} in {rows:?}"))
    }

    #[test]
    fn the_person_menu_offers_steering_by_whether_they_hold_a_grant() {
        let maki = user_key(Standing::Trusted, "Maki");
        let granted = menu_rows(&mut contacts(fixtures::steer_view()), &maki);
        assert_eq!(
            keys_of(&granted),
            ["n", "r", "i", "w", "e", "S", "s", "v", "b", "F"]
        );
        let (_, change, line) = row_of(&granted, "S");
        assert_eq!(
            line.as_deref(),
            Some(".mesh steering grant user Maki --max-per-hour N")
        );
        let (_, take_back, line) = row_of(&granted, "s");
        assert_eq!(line.as_deref(), Some(".mesh steering revoke user Maki"));
        assert!(!take_back.ends_with("..."));

        let ungranted = menu_rows(&mut contacts(fixtures::view()), &maki);
        assert_eq!(
            keys_of(&ungranted),
            ["n", "r", "i", "w", "e", "S", "v", "b", "F"]
        );
        let (_, let_steer, line) = row_of(&ungranted, "S");
        assert_ne!(let_steer, change);
        assert_eq!(
            line.as_deref(),
            Some(".mesh steering grant user Maki --max-per-hour N")
        );
    }

    #[test]
    fn the_menu_labels_name_the_person_or_the_session() {
        let labels = |rows: &[(&'static str, String, Option<String>)]| -> Vec<String> {
            rows.iter().map(|(_, label, _)| label.clone()).collect()
        };
        let maki = user_key(Standing::Trusted, "Maki");
        assert_eq!(
            labels(&menu_rows(&mut contacts(fixtures::steer_view()), &maki)),
            [
                "New message to one of Maki's sessions",
                "Rename: your name for Maki",
                "Show what you know about Maki",
                "What can Maki fetch from me?",
                "Forget what your envoy remembers of Maki…", // debris-exempt: the ellipsis is drawn
                "Change how often Maki may steer you…",      // debris-exempt: the ellipsis is drawn
                "Take back Maki's steering grant",
                "Revoke trust for every session of Maki…", // debris-exempt: the ellipsis is drawn
                "Block Maki…",                             // debris-exempt: the ellipsis is drawn
                "Forget everything about Maki…",           // debris-exempt: the ellipsis is drawn
            ]
        );
        let ungranted = menu_rows(&mut contacts(fixtures::view()), &maki);
        assert_eq!(row_of(&ungranted, "S").1, "Let Maki steer you…"); // debris-exempt: the ellipsis is drawn

        let review = menu_rows(&mut contacts(fixtures::view()), &session_key("review"));
        assert_eq!(row_of(&review, "o").1, "Keep review out of steering…"); // debris-exempt: the ellipsis is drawn
        assert_eq!(
            row_of(&review, "n").1,
            "New message to one of their sessions"
        );
        assert_eq!(row_of(&review, "r").1, "Rename: your name for them");
        assert_eq!(row_of(&review, "i").1, "Show what you know");
    }

    #[test]
    fn no_one_blocked_or_off_the_trust_list_is_offered_steering() {
        let mut state = contacts(fixtures::steer_view());
        state.folds.clear();
        let rows: Vec<RowKey> = state
            .tree
            .visible(&state.folds)
            .map(|row| row.key.clone())
            .collect();
        for row in rows {
            let RowKey::User { standing, .. } = row else {
                continue;
            };
            let keys = keys_of(&menu_rows(&mut state, &row));
            assert_eq!(
                keys.contains(&"S"),
                may_steer(standing),
                "{row:?}: {keys:?}"
            );
        }
    }

    #[test]
    fn a_session_menu_keeps_it_out_of_steering_or_allows_it_again() {
        let mut state = contacts(fixtures::steer_view());
        let short = |name: &str| session_id(name).short().to_string();

        let own = menu_rows(&mut state, &session_key("docs-rewrite"));
        assert!(!keys_of(&own).contains(&"o"), "{own:?}");

        let ephemeris = menu_rows(&mut state, &session_key("ephemeris"));
        let (_, keep, line) = row_of(&ephemeris, "o");
        assert_eq!(
            line.as_deref(),
            Some(format!(".mesh steering exclude session {}", short("ephemeris")).as_str())
        );

        let review = menu_rows(&mut state, &session_key("review"));
        let (_, allow, line) = row_of(&review, "o");
        assert_ne!(allow, keep);
        assert_eq!(
            line.as_deref(),
            Some(format!(".mesh steering include session {}", short("review")).as_str())
        );
        assert_eq!(review.iter().filter(|(key, ..)| *key == "o").count(), 1);
    }

    #[test]
    fn o_on_a_session_opens_the_keep_out_choice_on_it() {
        let mut state = contacts(fixtures::view());
        let ephemeris = session_key("ephemeris");
        select(&mut state, &ephemeris);
        assert!(matches!(
            state.on_key(PopupKey::Act('o'), &CX),
            PopupOutcome::None
        ));
        let open = state.modal.as_ref().expect("the keep-out choice is open");
        assert_eq!(open.kind, Modal::KeepOut);
        assert_eq!(open.row.as_deref(), Some(&ephemeris));
    }

    #[test]
    fn allow_again_runs_as_a_call_and_s_on_a_grant_as_a_core() {
        let mut state = contacts(fixtures::steer_view());
        select(&mut state, &user_key(Standing::Trusted, "Maki"));
        core_of(state.on_key(PopupKey::Act('s'), &CX));
        select(&mut state, &session_key("review"));
        assert!(matches!(
            state.on_key(PopupKey::Act('o'), &CX),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
    }

    #[test]
    fn the_person_pane_shows_trust_steering_what_is_kept_out_and_their_sessions() {
        let maki = user_key(Standing::Trusted, "Maki");
        let drawn = |view: MeshView| {
            let mut harness = on_contacts(120, 36, view);
            select(state_of(&mut harness), &maki);
            harness.draw()
        };
        let steering = drawn(fixtures::steer_view());
        for shown in [
            "◆ Maki", // debris-exempt: the glyph is drawn
            "2 sessions",
            "Trusted",
            "every session of Maki",
            "Granted",
            "6 per hour (your default)",
            "Kept out",
            "review, in every session of yours",
            "ephemeris (online)",
            "review (quiet 3 h)",
            PERSON_DETAILS,
            "Steering: a proposal from any session of Maki",
            "S steering",
            "n message",
            "Space all actions",
        ] {
            assert!(steering.contains(shown), "{shown}:\n{steering}");
        }
        for hidden in ["Work", "sends work", "Health", " W ", " w "] {
            let pane: String = steering
                .lines()
                .map(|row| row.chars().skip(58).collect::<String>())
                .collect();
            assert!(!pane.contains(hidden), "{hidden}:\n{steering}");
        }

        let plain = drawn(fixtures::view());
        assert!(plain.contains("every session of Maki"), "{plain}");
        for hidden in ["Granted", "Kept out", "Steering: a proposal"] {
            assert!(!plain.contains(hidden), "{hidden}:\n{plain}");
        }
    }

    #[test]
    fn every_contacts_pane_is_titled_in_one_colour_whoever_it_names() {
        let title_token = |key: &RowKey| {
            let mut harness = on_contacts(120, 36, fixtures::steer_view());
            select(state_of(&mut harness), key);
            let screen = harness.draw();
            let tokens = token_screen(&mut harness, 120, 36);
            let (row, column) = screen
                .lines()
                .enumerate()
                .find_map(|(at, row)| {
                    let cells: Vec<char> = row.chars().collect();
                    let column = (60..cells.len()).find(|&x| cells[x] == '◆')?; // debris-exempt: the glyph is drawn
                    Some((at, column - 1))
                })
                .unwrap_or_else(|| panic!("no pane title in {screen}"));
            tokens
                .lines()
                .nth(row)
                .unwrap()
                .chars()
                .nth(column)
                .unwrap()
        };
        let maki = title_token(&user_key(Standing::Trusted, "Maki"));
        for key in [
            user_key(Standing::Trusted, "Bea"),
            session_key("review"),
            session_key("laptop"),
        ] {
            assert_eq!(title_token(&key), maki, "{key:?}");
        }
    }

    #[test]
    fn the_menus_arrows_move_its_highlight_which_enter_runs_and_c_sends_to_the_composer() {
        let maki = user_key(Standing::Trusted, "Maki");
        let mut state = contacts(fixtures::view());
        select(&mut state, &maki);
        state.on_key(PopupKey::Space, &CX);
        assert_eq!(
            state.actions.highlighted().map(|action| action.key),
            Some("n")
        );
        state.on_key(PopupKey::Down, &CX);
        assert_eq!(state.selected_key(), Some(maki.clone()));
        assert_eq!(
            state.actions.highlighted().map(|action| action.key),
            Some("r")
        );

        let rename = (spec("r").command)(&state_target(&state, &maki)).unwrap();
        let PopupOutcome::ToComposer(line) = state.on_key(PopupKey::Act('c'), &CX) else {
            panic!("c sends nothing to the composer");
        };
        assert_eq!(line, command_line(&rename));

        core_of(state.on_key(PopupKey::Enter, &CX));
    }

    #[test]
    fn the_menu_reopens_on_its_first_enabled_action_for_another_row() {
        let mut state = contacts(fixtures::view());
        select(&mut state, &user_key(Standing::Trusted, "Maki"));
        state.on_key(PopupKey::Space, &CX);
        state.on_key(PopupKey::Down, &CX);
        state.on_key(PopupKey::Esc, &CX);
        select(&mut state, &user_key(Standing::Trusted, "Bea"));
        state.on_key(PopupKey::Space, &CX);
        assert_eq!(
            state.actions.highlighted().map(|action| action.key),
            Some("n")
        );
    }

    #[test]
    fn the_tree_tags_trust_and_marks_this_session_under_a_people_heading() {
        let state = contacts(fixtures::view());
        let row = |key: &RowKey| state.tree.row(state.tree.position(key).unwrap());
        assert!(!row(&user_key(Standing::Trusted, "Maki")).tag.is_empty());
        assert!(!row(&session_key("laptop")).tag.is_empty());
        assert!(!row(&session_key("ephemeris")).tag.is_empty());
        let this = row(&session_key("parser-fix")).line(false);
        assert!(!this.ends_with("parser-fix"), "{this}");

        let screen = on_contacts(120, 36, fixtures::view()).draw();
        assert!(screen.contains(HEADER), "{screen}");
    }

    #[test]
    fn the_card_pane_shows_the_cards_data_and_a_pinned_card_says_so() {
        let ephemeris = session_id("ephemeris");
        let view = fixtures::view();
        let (person, session) = find_session(&view, &ephemeris).unwrap();
        let card = session.card.as_ref().unwrap();
        let drawn = |view: MeshView, key: &RowKey| -> String {
            let mut harness = on_contacts(120, 36, view);
            select(state_of(&mut harness), key);
            harness.draw()
        };

        let unpinned = drawn(view.clone(), &session_key("ephemeris"));
        for shown in [
            session.name.as_str(),
            person.name.as_str(),
            card.objective.as_deref().unwrap(),
            card.about.as_deref().unwrap(),
            card.todo.as_ref().unwrap().goal.as_deref().unwrap(),
        ] {
            assert!(unpinned.contains(shown), "{shown}:\n{unpinned}");
        }

        let marked = drawn(pinned_view(&["ephemeris"]), &session_key("ephemeris"));
        assert!(marked.contains(PINNED), "{marked}");
        let changed = marked
            .lines()
            .zip(unpinned.lines())
            .filter(|(marked, unpinned)| marked != unpinned)
            .count();
        assert!(changed > 1, "only the row's mark changed:\n{marked}");
    }

    /// The area open on `view` with the Contacts tab shown.
    fn on_contacts(width: u16, height: u16, view: MeshView) -> Harness {
        let mut harness = open_on(width, height, view);
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Tab);
        harness.draw();
        assert_eq!(state_of(&mut harness).tab, Tab::Contacts);
        harness
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme
    /// whose tokens are all told apart.
    fn token_screen(harness: &mut Harness, width: u16, height: u16) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    /// Snapshots `state` drawn on `view` at both sizes, and its colour tokens
    /// at the wide one, after `arrange` has set the shown area up.
    fn snapshot(state: &str, view: &MeshView, arrange: impl Fn(&mut Harness)) {
        snapshot_at(state, view, &[(120, 36), (80, 24)], |harness, _| {
            arrange(harness);
        });
    }

    /// The sizes a screen is checked at: the reference size, the smallest
    /// supported and a wide one.
    const SIZES: [(u16, u16); 3] = [(120, 36), (80, 24), (160, 48)];

    /// Snapshots `state` drawn on `view` at each of `sizes`, and its colour
    /// tokens at 120x36, after `arrange` has set the shown area up for the
    /// width it is drawn at.
    fn snapshot_at(
        state: &str,
        view: &MeshView,
        sizes: &[(u16, u16)],
        arrange: impl Fn(&mut Harness, u16),
    ) {
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            for &(width, height) in sizes {
                let mut harness = on_contacts(width, height, view.clone());
                arrange(&mut harness, width);
                insta::assert_snapshot!(format!("{state}_{width}x{height}"), harness.draw());
                if width == 120 {
                    insta::assert_snapshot!(
                        format!("{state}_tokens_{width}x{height}"),
                        token_screen(&mut harness, width, height)
                    );
                }
            }
        });
    }

    #[test]
    fn the_pinned_card_snapshots() {
        snapshot(
            "contacts_pinned_card",
            &pinned_view(&["ephemeris"]),
            |harness| {
                select(state_of(harness), &session_key("ephemeris"));
            },
        );
    }

    #[test]
    fn the_person_actions_menu_snapshots() {
        snapshot_at(
            "contacts_person_actions",
            &fixtures::view(),
            &SIZES,
            |harness, _| {
                select(state_of(harness), &user_key(Standing::Trusted, "Maki"));
                press(harness, KeyCode::Char(' '));
                assert!(state_of(harness).menu);
                press(harness, KeyCode::Down);
            },
        );
    }

    /// Folds the groups of people known and untrusted, as the steering
    /// screens are drawn.
    fn fold_strangers(harness: &mut Harness) {
        let state = state_of(harness);
        state.folds.insert(RowKey::Group(Standing::Known));
        state.folds.insert(RowKey::Group(Standing::Untrusted));
    }

    /// Maki's pane where Maki may steer you and one of Maki's sessions is
    /// kept out; on a narrow screen the pane is given the screen.
    #[test]
    fn the_person_steering_pane_snapshots() {
        snapshot_at(
            "contacts_person_steering",
            &fixtures::steer_view(),
            &SIZES,
            |harness, width| {
                fold_strangers(harness);
                select(state_of(harness), &user_key(Standing::Trusted, "Maki"));
                if !side_by_side(width) {
                    state_of(harness).hub.get_mut().set_detail_open(true);
                }
            },
        );
    }

    /// The menu on a person who may steer you, its highlight on the grant.
    #[test]
    fn the_person_steering_actions_menu_snapshots() {
        snapshot_at(
            "contacts_person_steering_actions",
            &fixtures::steer_view(),
            &SIZES,
            |harness, _| {
                fold_strangers(harness);
                select(state_of(harness), &user_key(Standing::Trusted, "Maki"));
                press(harness, KeyCode::Char(' '));
                highlight(harness, "S");
            },
        );
    }

    /// Moves the open menu's highlight down onto the action keyed `key`.
    fn highlight(harness: &mut Harness, key: &str) {
        let on_key = |harness: &mut Harness| {
            state_of(harness)
                .actions
                .highlighted()
                .map(|action| action.key)
                == Some(key)
        };
        for _ in 0..actions().len() {
            if on_key(harness) {
                break;
            }
            press(harness, KeyCode::Down);
        }
        assert!(on_key(harness), "no action keyed {key}");
    }

    /// Opens the menu on the session `name` with its highlight on the
    /// steering row.
    fn session_steering_menu(harness: &mut Harness, name: &str) {
        fold_strangers(harness);
        select(state_of(harness), &session_key(name));
        press(harness, KeyCode::Char(' '));
        assert!(state_of(harness).menu);
        highlight(harness, "o");
    }

    /// The menu on a session that may steer you, its highlight on keeping
    /// it out.
    #[test]
    fn the_session_steering_actions_menu_snapshots() {
        snapshot_at(
            "contacts_session_steering_actions",
            &fixtures::steer_view(),
            &SIZES,
            |harness, _| session_steering_menu(harness, "ephemeris"),
        );
    }

    /// The menu on a session kept out of steering, its highlight on
    /// allowing it again.
    #[test]
    fn the_session_kept_out_actions_menu_snapshots() {
        snapshot_at(
            "contacts_session_kept_out_actions",
            &fixtures::steer_view(),
            &SIZES,
            |harness, _| session_steering_menu(harness, "review"),
        );
    }

    /// A boxed menu lets a command take up to two thirds of a row, so a
    /// long label shows only its start here.
    #[test]
    fn the_session_steering_row_shows_on_a_small_screen() {
        for (name, label) in [("ephemeris", "Keep ephe"), ("review", "Allow again")] {
            let mut harness = on_contacts(80, 24, fixtures::steer_view());
            session_steering_menu(&mut harness, name);
            let screen = harness.draw();
            let row = screen
                .lines()
                .find(|line| line.contains(label))
                .unwrap_or_else(|| panic!("{label}:\n{screen}"));
            assert!(row.contains(" o "), "{row}");
        }
    }

    /// The keys of the menu on `row`, each asserted to show beside the start
    /// of its label once the menu is open at 80x24.
    fn keys_on_small_screen(view: MeshView, row: &RowKey) -> Vec<&'static str> {
        let rows = menu_rows(&mut contacts(view.clone()), row);
        let mut harness = on_contacts(80, 24, view);
        fold_strangers(&mut harness);
        select(state_of(&mut harness), row);
        press(&mut harness, KeyCode::Char(' '));
        assert!(state_of(&mut harness).menu);
        let screen = harness.draw();
        for (key, label, _) in &rows {
            let start: String = label.chars().take(3).collect();
            let shown = format!(" {key}  {start}");
            assert!(
                screen.lines().any(|line| line.contains(&shown)),
                "{shown:?} is not on screen:\n{screen}"
            );
        }
        keys_of(&rows)
    }

    #[test]
    fn every_person_menu_key_shows_on_a_small_screen() {
        let maki = user_key(Standing::Trusted, "Maki");
        assert_eq!(
            keys_on_small_screen(fixtures::view(), &maki),
            ["n", "r", "i", "w", "e", "S", "v", "b", "F"]
        );
        assert_eq!(
            keys_on_small_screen(fixtures::steer_view(), &maki),
            ["n", "r", "i", "w", "e", "S", "s", "v", "b", "F"]
        );
    }

    #[test]
    fn every_session_menu_key_shows_on_a_small_screen() {
        for name in ["docs-rewrite", "ephemeris", "review"] {
            let keys = keys_on_small_screen(fixtures::steer_view(), &session_key(name));
            assert!(!keys.is_empty(), "{name}");
        }
    }

    /// Each steering line, field and footer key of the person pane still
    /// shows on the smallest screen once the pane is given the screen, and
    /// the note is a scroll away.
    #[test]
    fn the_person_pane_loses_nothing_essential_on_a_small_screen() {
        let mut harness = on_contacts(80, 24, fixtures::steer_view());
        select(state_of(&mut harness), &user_key(Standing::Trusted, "Maki"));
        state_of(&mut harness).hub.get_mut().set_detail_open(true);
        let screen = harness.draw();
        for shown in [
            "Trust",
            "Granted",
            "Kept out",
            "Sessions",
            "S steering",
            "n message",
            "Space all actions",
        ] {
            assert!(screen.contains(shown), "{shown}:\n{screen}");
        }
        let mut screen = screen;
        for _ in 0..24 {
            if screen.contains("first.") {
                break;
            }
            press(&mut harness, KeyCode::Down);
            screen = harness.draw();
        }
        assert!(screen.contains("Steering: a proposal"), "{screen}");
        assert!(screen.contains("first."), "{screen}");
    }

    #[test]
    fn long_steering_lines_wrap_under_the_value_column_on_a_small_screen() {
        let bound = "12 per hour while the parser rewrite is under review and none at weekends";
        let session = "review of the deterministic parser test harness for the nightly build";
        let mut view = fixtures::steer_view();
        for grant in view.steering.grants.values_mut() {
            grant.bound_text = bound.to_string();
        }
        for found in view
            .people
            .iter_mut()
            .flat_map(|person| &mut person.sessions)
        {
            if found.id == session_id("review") {
                found.name = session.to_string();
            }
        }
        let mut harness = on_contacts(80, 24, view);
        select(state_of(&mut harness), &user_key(Standing::Trusted, "Maki"));
        state_of(&mut harness).hub.get_mut().set_detail_open(true);
        let screen = harness.draw();
        let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
        let start = rows
            .iter()
            .position(|row| String::from_iter(row).contains("Steering   Granted"))
            .expect("the steering line is drawn");
        let end = rows
            .iter()
            .position(|row| String::from_iter(row).contains("Sessions   "))
            .expect("the sessions line is drawn");
        let lead = rows[start]
            .windows(8)
            .position(|cells| String::from_iter(cells) == "Steering")
            .unwrap();
        let value = lead + RULED_VALUE_COLUMN;
        assert!(end - start > 3, "both lines wrap:\n{screen}");
        let mut text = String::new();
        for row in &rows[start..end] {
            if row[lead..value].iter().all(|c| *c == ' ') {
                assert_ne!(
                    row[value], ' ',
                    "a continuation starts at the value column:\n{screen}"
                );
            }
            let tail: String = row[value..]
                .iter()
                .map(|c| {
                    if ('\u{2500}'..='\u{257f}').contains(c) {
                        ' '
                    } else {
                        *c
                    }
                })
                .collect();
            text.push_str(&tail);
            text.push(' ');
        }
        let words: Vec<&str> = text
            .split_whitespace()
            .map(|word| word.trim_end_matches(','))
            .collect();
        for word in bound.split(' ').chain(session.split(' ')) {
            assert!(words.contains(&word), "{word}:\n{screen}");
        }
    }

    /// The steering actions run against the trust list of a running node.
    /// Test nodes run on unix only.
    #[cfg(unix)]
    mod live {
        use super::super::super::super::view::{
            Announced, PeerSighting, TempDir, TrustStore, UserId, announced, started_runtime,
        };
        use super::*;
        use crate::config::{RequestContext, WorkingMode};
        use crate::repl::mesh::{steering_grant_confirm, trust_user_core};
        use crate::tui::popups::kit::detail::BannerKind;
        use crate::utils::create_abort_signal;
        use std::sync::Arc;
        use tokio::task::JoinHandle;

        /// A running node, installed in an app, whose trust list trusts one
        /// user that the steering fixture's Maki stands for, with review as
        /// that user's session.
        struct Node {
            app: Arc<AppState>,
            relay: JoinHandle<()>,
            _session: crate::config::Session,
            _tmp: TempDir,
            identity: String,
            destination: String,
        }

        impl Node {
            async fn start(tag: &str) -> Self {
                let started = started_runtime(tag).await;
                let app = AppState::test_with(|_| {});
                app.mesh.install(started.runtime.clone()).unwrap();
                let Announced {
                    destination_hash,
                    identity_hash,
                    name_hash,
                } = announced(tag);
                started.runtime.peers().observe(
                    PeerSighting {
                        destination_hash: destination_hash.clone(),
                        identity_hash: identity_hash.clone(),
                        name_hash,
                        public_key: None,
                        display_name: None,
                        protocol_version: 1,
                    },
                    SystemTime::now(),
                );
                let abort = create_abort_signal();
                let prompter = ScriptedPrompter::refusing();
                let cx = CoreCx {
                    app: &app,
                    abort: &abort,
                    prompter: &prompter,
                };
                trust_user_core(&cx, &identity_hash, Consent::Yes)
                    .await
                    .unwrap();
                Self {
                    app,
                    relay: started.relay_handle,
                    _session: started.session,
                    _tmp: started.tmp,
                    identity: identity_hash,
                    destination: destination_hash,
                }
            }

            fn trust(&self) -> Arc<TrustStore> {
                self.app.mesh.get().unwrap().trust()
            }

            fn maki(&self) -> RowKey {
                RowKey::User {
                    standing: Standing::Trusted,
                    id: UserId::new(&self.identity),
                }
            }

            fn review(&self) -> RowKey {
                RowKey::Session(SessionId::new(&self.destination))
            }

            /// Contacts on the steering fixture, edited by `edit`, with
            /// Maki's ID and review's address the ones this node knows, and
            /// the area holding this node's app.
            fn contacts(&self, edit: impl FnOnce(&mut MeshView)) -> State {
                let mut view = fixtures::steer_view();
                let maki = UserId::new(&self.identity);
                if let Some(grant) = view.steering.grants.remove(&user_id("Maki")) {
                    view.steering.grants.insert(maki.clone(), grant);
                }
                for person in &mut view.people {
                    if person.id == user_id("Maki") {
                        person.id = maki.clone();
                    }
                    for session in &mut person.sessions {
                        if session.id == session_id("review") {
                            session.id = SessionId::new(&self.destination);
                        }
                    }
                }
                edit(&mut view);
                let mut state = contacts(view);
                state.view.as_mut().unwrap().app = Some(Arc::clone(&self.app));
                state
            }

            async fn run(&self, job: PopupJob) -> Result<String> {
                match job {
                    PopupJob::Core(job) => {
                        let abort = create_abort_signal();
                        let prompter = ScriptedPrompter::refusing();
                        let cx = CoreCx {
                            app: &self.app,
                            abort: &abort,
                            prompter: &prompter,
                        };
                        Ok(job(cx).await?.text.plain())
                    }
                    PopupJob::Call(job) => {
                        let mut ctx = RequestContext::new(Arc::clone(&self.app), WorkingMode::Repl);
                        job(&mut ctx).await
                    }
                    _ => panic!("neither a core nor a call"),
                }
            }

            async fn stop(self) {
                assert!(self.app.mesh.stop().await.unwrap());
                self.relay.abort();
            }
        }

        fn kept_in(view: &mut MeshView) {
            for session in view
                .people
                .iter_mut()
                .flat_map(|person| &mut person.sessions)
            {
                session.kept_out = None;
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn s_takes_back_the_grant_of_the_person_highlighted() {
            let _guard = TestConfigDirGuard::new("contacts-steer-revoke");
            let node = Node::start("contacts-steer-revoke").await;
            let trust = node.trust();
            trust
                .grant_steering(&node.identity, Some(6), SystemTime::now())
                .unwrap();
            let mut state = node.contacts(|_| {});
            select(&mut state, &node.maki());

            node.run(core_of(state.on_key(PopupKey::Act('s'), &CX)))
                .await
                .unwrap();

            assert!(trust.steering_grant(&node.identity).is_none());
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn o_keeps_the_session_out_everywhere_and_o_again_allows_it() {
            let _guard = TestConfigDirGuard::new("contacts-steer-keep-out");
            let node = Node::start("contacts-steer-keep-out").await;
            let trust = node.trust();
            let mut state = node.contacts(kept_in);
            select(&mut state, &node.review());
            assert!(matches!(
                state.on_key(PopupKey::Act('o'), &CX),
                PopupOutcome::None
            ));
            assert_eq!(
                state.modal.as_ref().map(|open| open.kind),
                Some(Modal::KeepOut)
            );
            let PopupOutcome::Run(job) = state.on_key(PopupKey::Enter, &CX) else {
                panic!("Enter on the keep-out choice runs nothing");
            };
            node.run(job).await.unwrap();
            assert!(trust.is_excluded(&node.identity, &node.destination));

            let mut state = node.contacts(|_| {});
            select(&mut state, &node.review());
            let PopupOutcome::Run(job @ PopupJob::Call(_)) = state.on_key(PopupKey::Act('o'), &CX)
            else {
                panic!("o on a session kept out runs no call");
            };
            node.run(job).await.unwrap();
            assert!(!trust.is_excluded(&node.identity, &node.destination));
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn s_opens_the_grant_form_whether_or_not_they_hold_a_grant() {
            let _guard = TestConfigDirGuard::new("contacts-steer-grant");
            let node = Node::start("contacts-steer-grant").await;
            let ungranted = |view: &mut MeshView| view.steering.grants.clear();
            for mut state in [node.contacts(|_| {}), node.contacts(ungranted)] {
                select(&mut state, &node.maki());
                assert!(matches!(
                    state.on_key(PopupKey::Act('S'), &CX),
                    PopupOutcome::None
                ));
                assert_eq!(
                    state.modal.as_ref().map(|open| open.kind),
                    Some(Modal::SteerGrant)
                );
            }
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn s_on_someone_the_core_refuses_says_why_and_opens_nothing() {
            let _guard = TestConfigDirGuard::new("contacts-steer-refused");
            let node = Node::start("contacts-steer-refused").await;
            let abort = create_abort_signal();
            let prompter = ScriptedPrompter::refusing();
            let cx = CoreCx {
                app: &node.app,
                abort: &abort,
                prompter: &prompter,
            };
            block_user_core(&cx, &node.identity, None, Consent::Yes)
                .await
                .unwrap();
            let mut state = node.contacts(|_| {});
            select(&mut state, &node.maki());

            assert!(matches!(
                state.on_key(PopupKey::Act('S'), &CX),
                PopupOutcome::None
            ));

            assert!(state.modal.is_none());
            let banner = state
                .banner
                .as_ref()
                .expect("the refusal is on the status line");
            assert_eq!(banner.kind, BannerKind::Error);
            let Err(refusal) =
                steering_grant_confirm(&node.app, &node.trust(), &node.identity, None, None)
            else {
                panic!("the core asks about a grant to someone blocked");
            };
            assert_eq!(banner.paragraphs, [refusal.to_string()]);
            node.stop().await;
        }
    }
}
