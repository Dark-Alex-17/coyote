//! The Contacts tab: the people the user knows, by how far they are trusted,
//! each session's status card, and the sessions whose cards the user pinned.

use super::super::MOVE;
use super::super::actions::{ActionSpec, Target};
use super::super::dialogs::compose::{
    message_form, settled, trust_session, trust_store, trust_user,
};
use super::super::tree::{self, PeopleOptions, RowKey, Segment, Tone, Tree, printable};
use super::super::view::{
    Activity, Card, MeshView, Person, Presence, Session, SessionId, Standing,
};
use super::me::forget_memory;
use super::{MenuSpec, Rows, TabSpec};
use crate::config::mesh_pins::MeshPinStore;
use crate::repl::mesh::{
    Ask, Confirmation, Consent, CoreCx, CoreOutcome, FilesListArgs, ForgetScope, InfoSubject,
    UserTarget, Verb, asked_text, block_user_confirm, block_user_core, capture_core, confirmed,
    forget_confirm, forget_core, list_core, people_info_core, people_name_core, people_status_core,
    untrust_user_confirm, untrust_user_core,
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
const RENAME_PLACEHOLDER: &str = "\"…\""; // debris-exempt: the glyph is drawn
const HEADER: &str = "People";
const MENU_TITLE: &str = "actions";

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::Tree(rows),
    hints: HINTS,
    detail,
    on_tick,
    menu: Some(MenuSpec {
        title: menu_title,
        shown,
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
        label: "New message to one of their sessions",
        applies: |target, _| message_to(target).map(drop),
        command: |target| Some(format!(".mesh messaging send {}", message_to(target).ok()?)),
        opens: Some(|target| message_form(target.view, addressee(target))),
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::PeopleName),
        key: "r",
        label: "Rename: your name for them",
        applies: |target, _| renamed(target).map(drop),
        command: |target| {
            let person = renamed(target).ok()?;
            Some(format!(
                ".mesh people name {} {RENAME_PLACEHOLDER}",
                who(target.view, person)
            ))
        },
        opens: None,
        job: |target| {
            let person = renamed(target).ok()?;
            let identity = person.id.as_str().to_string();
            let name = printable(&person.name);
            Some(Box::new(move |cx| {
                Box::pin(async move { rename(&cx, &identity, &name).await })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::PeopleInfo),
        key: "i",
        label: "Show what you know",
        applies: |target, _| described(target).map(drop),
        command: |target| Some(format!(".mesh people info {}", described(target).ok()?.0)),
        opens: None,
        job: |target| {
            let (_, subject) = described(target).ok()?;
            Some(Box::new(move |cx| {
                Box::pin(async move { people_info_core(&cx, &subject).await })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::FilesList),
        key: "w",
        label: "What can they fetch from me?",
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
        label: "Forget what your envoy remembers of them...",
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
        label: "Revoke trust for every session...",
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
        label: "Block them...",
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
        label: "Forget everything about them...",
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
/// name out.
pub(in crate::tui::popups::mesh) fn who(view: &MeshView, person: &Person) -> String {
    let name = person.name.as_str();
    let one_word = !name.is_empty()
        && !name.starts_with('-')
        && !name.chars().all(|c| c.is_ascii_hexdigit())
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | '"' | '\''));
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
        RowKey::User { id, .. } => {
            let person = view.people.iter().find(|person| person.id == *id)?;
            let pane = DetailPane::new(format!("{TITLE_MARK} {}", printable(&person.name))).ruled();
            let online = person
                .sessions
                .iter()
                .any(|session| session.presence == Presence::Online);
            Some(if online {
                pane.title_style(
                    tone(Tone::Presence(Presence::Online)).add_modifier(Modifier::BOLD),
                )
            } else {
                pane
            })
        }
        _ => None,
    }
}

/// A session's last card, how it stands with the user and when it was last
/// heard, and whether it is pinned; only what the mesh holds is shown. The
/// title takes the session's presence colour.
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
    .title_style(tone(Tone::Presence(session.presence)).add_modifier(Modifier::BOLD))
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
    let (trust, why) = trust_text(person, session);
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

/// How the session stands with the user, and the scope of that trust.
fn trust_text(person: &Person, session: &Session) -> (String, Option<String>) {
    match session.standing {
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
    /// has moved down to `row`.
    fn menu_keys(state: &mut State, row: &RowKey) -> Vec<&'static str> {
        select(state, row);
        actions()
            .iter()
            .filter(|spec| {
                let c = spec.key.chars().next().unwrap();
                state.actions.fire(PopupKey::Act(c)).is_some()
            })
            .map(|spec| spec.key)
            .collect()
    }

    #[test]
    fn the_menu_leaves_out_what_does_not_apply_to_the_row() {
        let mut state = contacts(fixtures::view());
        assert!(menu_keys(&mut state, &session_key("parser-fix")).is_empty());
        let maki = user_key(Standing::Trusted, "Maki");
        let person = menu_keys(&mut state, &maki);
        assert_eq!(person, ["n", "r", "i", "w", "e", "v", "b", "F"]);
        let session = menu_keys(&mut state, &session_key("ephemeris"));
        assert_eq!(session, ["s", "p", "n", "r", "i"]);
        let known = menu_keys(&mut state, &session_key("build-bot"));
        assert!(known.contains(&"t"), "{known:?}");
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
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            for (width, height) in [(120, 36), (80, 24)] {
                let mut harness = on_contacts(width, height, view.clone());
                arrange(&mut harness);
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
        snapshot("contacts_person_actions", &fixtures::view(), |harness| {
            select(state_of(harness), &user_key(Standing::Trusted, "Maki"));
            press(harness, KeyCode::Char(' '));
            assert!(state_of(harness).menu);
            press(harness, KeyCode::Down);
        });
    }
}
