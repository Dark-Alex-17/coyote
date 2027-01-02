//! The Requests tab: the contact and access requests waiting on the user.

use super::super::MOVE;
use super::super::actions::{ActionSpec, Target};
use super::super::dialogs::answer;
use super::super::dialogs::compose::{trust_session, trust_user};
use super::super::dialogs::grant::{self, FileRequest, GRANT_LINE, REFUSE_LINE, file_request};
use super::super::glyphs;
use super::super::tree::{Item, RowKey, Tone, printable};
use super::super::view::{MeshView, Person, Request, RequestKind, Session, Standing};
use super::inbox::{self, Sender, ago, barred, note};
use super::{Enter, Filter, Rows, TabSpec};
use crate::repl::mesh::{InfoSubject, Verb, people_info_core};
use crate::tui::popups::kit::detail::{DetailPane, Section};
use crate::tui::popups::kit::frame::HintLadder;
use ratatui::style::Style;
use ratatui::text::{Line, Span};

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::ByPerson {
        items: rows,
        only_with_items: true,
    },
    hints: HINTS,
    detail,
    on_enter,
    filters: FILTERS,
    badge: |view| view.requests.len(),
    empty: "No requests.",
    ..TabSpec::EMPTY
};

const HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "v/1-4 filter",
        "Enter open",
        "Space actions",
        "/ search",
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "v/1-4 filter", "Space actions", "Esc close"],
];

/// Every request, then each kind of request alone.
static FILTERS: &[Filter] = &[
    Filter {
        label: "All",
        keeps: |_, _| true,
    },
    Filter {
        label: "Contact",
        keeps: |view, key| matches!(kind_of(view, key), Some(RequestKind::Contact { .. })),
    },
    Filter {
        label: "Files",
        keeps: |view, key| matches!(kind_of(view, key), Some(RequestKind::Files { .. })),
    },
    Filter {
        label: "Questions",
        keeps: |view, key| matches!(kind_of(view, key), Some(RequestKind::Question { .. })),
    },
];

const NOT_A_CONTACT: &str = "Highlight a contact request";
const NOT_A_FILE_REQUEST: &str = "Highlight a file request";
const NO_PERSON: &str = "The mesh knows no user behind this session yet";
const CONTACT_FOOTER: &[&str] = &["t trust session", "T trust all of them", "i who is this"];
const FILES_FOOTER: &[&str] = &["Enter grant…", "r refuse", "c command"]; // debris-exempt: the ellipsis is drawn
const DETAILS: &str = "Details (d shows addresses)";
const TRUSTING: &str =
    "Trusting it lets it message you, ask your envoy and fetch the files you share.";
/// The paths a request asks for sit under the rule, indented as notes are,
/// and the rows under Details under their heading.
const PATH_INDENT: &str = "  ";
/// The longest name under Details and the gap after it.
const ADDRESS_NAME_COLUMNS: usize = 17;

static ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        verb: Some(Verb::AccessTrust),
        key: "t",
        label: "Trust this session",
        applies: |target, _| contact(target).map(drop),
        command: |target| {
            let request = contact(target).ok()?;
            Some(format!(
                ".mesh access trust session {}",
                request.from.as_str()
            ))
        },
        opens: None,
        job: |target| {
            let request = contact(target).ok()?;
            Some(trust_session(request.from.as_str().to_string()))
        },
        danger: false,
        core_confirms: true,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::AccessTrust),
        key: "T",
        label: "Trust every session of their user",
        applies: |target, _| contact_person(target).map(drop),
        command: |target| {
            let person = contact_person(target).ok()?;
            Some(format!(".mesh access trust user {}", person.id.as_str()))
        },
        opens: None,
        job: |target| {
            let person = contact_person(target).ok()?;
            Some(trust_user(person.id.as_str().to_string()))
        },
        danger: false,
        core_confirms: true,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::PeopleInfo),
        key: "i",
        label: "Who is this?",
        applies: |target, _| contact(target).map(drop),
        command: |target| {
            let request = contact(target).ok()?;
            Some(format!(".mesh people info {}", request.from.as_str()))
        },
        opens: None,
        job: |target| {
            let subject = InfoSubject::Session(contact(target).ok()?.from.as_str().to_string());
            Some(Box::new(move |cx| {
                Box::pin(async move { people_info_core(&cx, &subject).await })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::FilesGrant),
        key: "Enter",
        label: "Grant…", // debris-exempt: the ellipsis is drawn
        applies: |target, _| files(target).map(drop),
        command: |target| Some(format!("{GRANT_LINE} {}", files(target).ok()?.id)),
        opens: Some(grant::open),
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
    ActionSpec {
        verb: Some(Verb::FilesRefuse),
        key: "r",
        label: "Refuse",
        applies: |target, _| files(target).map(drop),
        command: |target| Some(format!("{REFUSE_LINE} {}", files(target).ok()?.id)),
        opens: None,
        job: |target| Some(grant::refuse(files(target).ok()?.id.to_string())),
        danger: false,
        core_confirms: false,
        call: |_| None,
    },
];

pub(crate) fn actions() -> &'static [ActionSpec] {
    ACTIONS
}

/// The kind of the request `key` names, for a row that is one.
fn kind_of<'a>(view: &'a MeshView, key: &RowKey) -> Option<&'a RequestKind> {
    match key {
        RowKey::Request(key) => view.request(key).map(|request| &request.kind),
        _ => None,
    }
}

fn request<'a>(target: &Target<'a>) -> Option<&'a Request> {
    match target.key? {
        RowKey::Request(key) => target.view.request(key),
        _ => None,
    }
}

/// The highlighted request, when a session asks to be trusted.
fn contact<'a>(target: &Target<'a>) -> Result<&'a Request, &'static str> {
    request(target)
        .filter(|request| matches!(request.kind, RequestKind::Contact { .. }))
        .ok_or(NOT_A_CONTACT)
}

/// The user behind the session asking to be trusted.
fn contact_person<'a>(target: &Target<'a>) -> Result<&'a Person, &'static str> {
    let request = contact(target)?;
    target
        .view
        .session(&request.from)
        .map(|(person, _)| person)
        .ok_or(NO_PERSON)
}

fn files<'a>(target: &Target<'a>) -> Result<FileRequest<'a>, &'static str> {
    file_request(target).ok_or(NOT_A_FILE_REQUEST)
}

/// Every request waits on the user, so each is new and needs them.
pub(super) fn items(view: &MeshView) -> Vec<Item> {
    view.requests
        .iter()
        .map(|request| Item {
            key: RowKey::Request(request.key.clone()),
            session: request.from.clone(),
            at: request.at,
            new: true,
            glyph: glyphs::request(&request.kind),
            text: printable(&match &request.kind {
                RequestKind::Question { envoy_question, .. } => envoy_question.clone(),
                RequestKind::Files { paths, .. } => paths.join(", "),
                RequestKind::Contact { intro } => intro.clone().unwrap_or_default(),
            }),
            tone: Tone::Attention,
            tag: Some(("needs you", Tone::Attention)),
            column: None,
            model_unread: false,
        })
        .collect()
}

/// The Requests tab's own rows: what each request asks for, with only its
/// age at the right, since every row here waits on the user.
fn rows(view: &MeshView) -> Vec<Item> {
    view.requests
        .iter()
        .map(|request| Item {
            key: RowKey::Request(request.key.clone()),
            session: request.from.clone(),
            at: request.at,
            new: true,
            glyph: glyphs::request(&request.kind),
            text: printable(&match &request.kind {
                RequestKind::Question { envoy_question, .. } => envoy_question.clone(),
                RequestKind::Files { paths, .. } if paths.len() == 1 => "Wants 1 file".to_string(),
                RequestKind::Files { paths, .. } => format!("Wants {} files", paths.len()),
                RequestKind::Contact { .. } => "Asks you to trust this session".to_string(),
            }),
            tone: Tone::Attention,
            tag: None,
            column: None,
            model_unread: false,
        })
        .collect()
}

/// Enter on a question the user's envoy passed on opens the dialog that
/// answers it, and on a request for files the dialog that grants it.
pub(super) fn on_enter(target: &Target<'_>) -> Option<Enter> {
    match request(target)?.kind {
        RequestKind::Question { .. } => Some(Enter::Modal(answer::open(target))),
        RequestKind::Files { .. } => Some(Enter::Modal(grant::open(target))),
        RequestKind::Contact { .. } => None,
    }
}

/// A question reads as it does in the Inbox; a contact or file request
/// shows who asks, what for, and the keys that answer it.
fn detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let request = request(target)?;
    match &request.kind {
        RequestKind::Question { .. } => (inbox::SPEC.detail)(target, tone),
        RequestKind::Contact { intro } => {
            Some(contact_pane(target, request, intro.as_deref(), tone))
        }
        RequestKind::Files { .. } => {
            let asked = file_request(target)?;
            Some(files_pane(target, request, &asked, tone))
        }
    }
}

/// The pane's title row: the request's mark and kind, and how long it has
/// waited.
fn titled(
    target: &Target<'_>,
    request: &Request,
    kind: &str,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    DetailPane::new(format!("{} {kind}", glyphs::request(&request.kind)))
        .ruled()
        .title_style(tone(Tone::Attention))
        .status(Span::styled(ago(request.at, target.now), tone(Tone::Faded)))
}

/// Who sent it, the names in plain text and the address quiet.
fn from(sender: &Sender<'_>, tone: &dyn Fn(Tone) -> Style) -> Section {
    Section::new("").field_line(
        "From",
        Line::from(vec![
            Span::styled(
                format!("{} ({})", sender.session, sender.user),
                tone(Tone::Text),
            ),
            Span::styled(
                format!("{}{}", inbox::SEPARATOR, printable(sender.id.short())),
                tone(Tone::Faded),
            ),
        ]),
    )
}

/// The full addresses behind the request, which `d` shows.
fn details(sender: &Sender<'_>, tone: &dyn Fn(Tone) -> Style) -> Section {
    let details = Section::collapsible(DETAILS).line(address(
        "Session address",
        printable(sender.id.as_str()),
        tone,
    ));
    match sender.user_id {
        Some(user) => details.line(address("User ID", printable(user), tone)),
        None => details,
    }
}

/// One row under Details, set in under its heading with names wider than
/// the pane's own fields leave room for.
fn address(name: &str, value: String, tone: &dyn Fn(Tone) -> Style) -> Line<'static> {
    Line::from(vec![
        Span::raw(PATH_INDENT),
        Span::styled(format!("{name:<ADDRESS_NAME_COLUMNS$}"), tone(Tone::Faded)),
        Span::styled(value, tone(Tone::Text)),
    ])
}

fn contact_pane(
    target: &Target<'_>,
    request: &Request,
    intro: Option<&str>,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let view = target.view;
    let sender = Sender::of(view, &request.from);
    let found = view.session(&request.from);
    let mut facts = from(&sender, tone);
    if let Some((person, session)) = found {
        facts = facts.field("Who", standing_text(person, session));
    }
    let mut details = details(&sender, tone);
    if let Some((_, session)) = found {
        details = details.line(address("Last seen", heard_text(target, session), tone));
    }
    let said = match intro {
        Some(intro) => sender.said("wrote:", intro, tone).line(Line::default()),
        None => Section::new("").rule(),
    };
    titled(target, request, "Contact request", tone)
        .footer(CONTACT_FOOTER)
        .section(facts)
        .section(details)
        .section(note(said, TRUSTING, tone))
}

/// How the user stands with the session's user, short enough for one row.
fn standing_text(person: &Person, session: &Session) -> String {
    let user = printable(&person.name);
    let trusted_elsewhere = person
        .sessions
        .iter()
        .any(|other| other.id != session.id && other.standing == Standing::Trusted);
    match session.standing {
        Standing::Me => "One of your own sessions".to_string(),
        Standing::Trusted => "Trusted already".to_string(),
        Standing::Blocked => format!("You blocked {user}"),
        Standing::Known | Standing::Untrusted if trusted_elsewhere => {
            format!("You trust {user}; this session is new")
        }
        Standing::Known => format!("You know {user}, but trust no session yet"),
        Standing::Untrusted => format!("{user} is new to you"),
    }
}

/// How far away the session is and when it was last heard.
fn heard_text(target: &Target<'_>, session: &Session) -> String {
    let heard = session
        .last_heard
        .map_or_else(|| "not seen yet".to_string(), |at| ago(at, target.now));
    match session.hops {
        Some(1) => format!("1 hop away, {heard}"),
        Some(hops) => format!("{hops} hops away, {heard}"),
        None => heard,
    }
}

fn files_pane(
    target: &Target<'_>,
    request: &Request,
    asked: &FileRequest<'_>,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let sender = Sender::of(target.view, &request.from);
    let details = details(&sender, tone).line(address("Request", printable(asked.id), tone));
    let mut asks = asked
        .paths
        .iter()
        .fold(Section::new("").rule(), |section, path| {
            section.line(Line::from(vec![
                Span::raw(PATH_INDENT),
                Span::styled(printable(path), tone(Tone::Text)),
            ]))
        });
    if !asked.reason.is_empty() {
        let heading = vec![
            Span::styled(sender.user.clone(), tone(Tone::Name)),
            Span::styled(format!(" ({}) wrote:", sender.session), tone(Tone::Text)),
        ];
        asks = barred(
            asks.line(Line::default()),
            tone(Tone::Text),
            heading,
            asked.reason,
            tone(Tone::Text),
        );
    }
    titled(target, request, "File request", tone)
        .footer(FILES_FOOTER)
        .section(from(&sender, tone))
        .section(details)
        .section(asks)
}

#[cfg(test)]
mod tests {
    use super::super::super::dialogs::Modal;
    use super::super::super::fixtures::{self, session_id};
    use super::super::super::test_support::{CX, loaded, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::view::{MessageId, RequestKey};
    use super::super::super::{State, Tab, tone_style};
    use super::*;
    use crate::tui::Command;
    use crate::tui::keys::{HelpContext, KEY_HELP, OverlayKind, PopupPane};
    use crate::tui::popups::kit::actions::command_line;
    use crate::tui::popups::run::PopupJob;
    use crate::tui::popups::{PopupKey, PopupOutcome};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::tui::theme::Theme;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn question() -> RowKey {
        RowKey::Request(RequestKey::Inbound(MessageId::new("q3")))
    }

    fn file_ask() -> RowKey {
        RowKey::Request(RequestKey::Inbound(MessageId::new("fr")))
    }

    fn knock() -> RowKey {
        RowKey::Request(RequestKey::Knock(session_id("build-bot")))
    }

    fn requests(view: MeshView) -> State {
        let mut state = loaded(view);
        state.on_key(PopupKey::Tab, &CX);
        assert_eq!(state.tab, Tab::Requests);
        state
    }

    fn shown_requests(state: &State) -> Vec<RowKey> {
        state
            .tree
            .visible(&state.folds)
            .filter(|row| matches!(row.key, RowKey::Request(_)))
            .map(|row| row.key.clone())
            .collect()
    }

    fn target<'a>(view: &'a MeshView, key: &'a RowKey) -> Target<'a> {
        Target {
            key: Some(key),
            view,
            now: fixtures::now(),
        }
    }

    fn spec(key: &str) -> &'static ActionSpec {
        actions()
            .iter()
            .find(|spec| spec.key == key)
            .unwrap_or_else(|| panic!("no action takes {key}"))
    }

    fn core_of(outcome: PopupOutcome) {
        assert!(
            matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))),
            "no core job was asked for"
        );
    }

    fn modal_kind(state: &State) -> Option<Modal> {
        state.modal.as_ref().map(|open| open.kind)
    }

    /// The heading row over the list, as drawn.
    fn heading_row(harness: &mut Harness) -> String {
        let screen = harness.draw();
        let label = FILTERS[0].label;
        screen
            .lines()
            .find(|line| line.contains(&format!("{label} ")))
            .unwrap_or_else(|| panic!("no heading names {label}:\n{screen}"))
            .to_string()
    }

    #[test]
    fn the_heading_counts_each_kind_of_request() {
        let mut harness = open_on(120, 36, fixtures::view());
        press(&mut harness, KeyCode::Tab);
        let row = heading_row(&mut harness);
        for (filter, count) in FILTERS.iter().zip([3, 1, 1, 1]) {
            let counted = format!("{} {count}", filter.label);
            assert!(row.contains(&counted), "{counted} in {row}");
        }
        let fewer = fixtures::view_with(|view| {
            view.requests
                .retain(|request| !matches!(request.kind, RequestKind::Files { .. }));
        });
        let mut harness = open_on(120, 36, fewer);
        press(&mut harness, KeyCode::Tab);
        let row = heading_row(&mut harness);
        for (filter, count) in FILTERS.iter().zip([2, 1, 0, 1]) {
            let counted = format!("{} {count}", filter.label);
            assert!(row.contains(&counted), "{counted} in {row}");
        }
    }

    #[test]
    fn each_digit_narrows_the_list_to_its_kind_and_one_shows_them_all() {
        let mut state = requests(fixtures::view());
        let all = vec![question(), file_ask(), knock()];
        assert_eq!(shown_requests(&state), all);
        for (digit, shown) in [
            ('2', vec![knock()]),
            ('3', vec![file_ask()]),
            ('4', vec![question()]),
            ('1', all.clone()),
        ] {
            assert!(matches!(
                state.on_key(PopupKey::Act(digit), &CX),
                PopupOutcome::None
            ));
            assert_eq!(shown_requests(&state), shown, "{digit}");
        }
        state.on_key(PopupKey::Act('3'), &CX);
        state.on_key(PopupKey::Act('5'), &CX);
        assert_eq!(shown_requests(&state), vec![file_ask()], "5 is no filter");
    }

    #[test]
    fn the_shown_filter_is_drawn_in_the_accent_and_the_others_faded() {
        let theme = dark_truecolor_theme();
        let mut state = requests(fixtures::view());
        state.on_key(PopupKey::Act('3'), &CX);
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal
            .draw(|frame| state.render(frame, frame.area(), &theme))
            .unwrap();
        let buf = terminal.backend().buffer();
        let counted_at = |counted: &str| {
            (0..buf.area.height)
                .find_map(|y| {
                    let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                    row.find(counted).map(|at| {
                        let x = u16::try_from(row[..at].chars().count()).unwrap();
                        (x, y)
                    })
                })
                .unwrap_or_else(|| panic!("{counted} is not drawn"))
        };
        for (at, (filter, count)) in FILTERS.iter().zip([3, 1, 1, 1]).enumerate() {
            let style = if at == 2 {
                theme.your_turn
            } else {
                theme.faded
            };
            let cell = counted_at(&format!("{} {count}", filter.label));
            assert_eq!(buf[cell].fg, style.fg.unwrap(), "{}", filter.label);
        }
    }

    #[test]
    fn another_tab_resets_the_filter() {
        let mut state = requests(fixtures::view());
        state.on_key(PopupKey::Act('2'), &CX);
        state.on_key(PopupKey::Tab, &CX);
        state.on_key(PopupKey::BackTab, &CX);
        assert_eq!(state.tab, Tab::Requests);
        assert_eq!(shown_requests(&state).len(), 3);
    }

    #[test]
    fn digits_filter_only_while_the_list_has_the_keys() {
        let mut state = requests(fixtures::view());
        select(&mut state, &knock());
        state.on_key(PopupKey::Right, &CX);
        assert_eq!(state.pane(), PopupPane::Detail);
        state.on_key(PopupKey::Act('3'), &CX);
        assert_eq!(shown_requests(&state).len(), 3);

        let mut state = requests(fixtures::view());
        state.on_key(PopupKey::Space, &CX);
        state.on_key(PopupKey::Act('3'), &CX);
        assert_eq!(shown_requests(&state).len(), 3);
    }

    #[test]
    fn a_digit_in_the_grant_dialog_picks_its_option_and_leaves_the_filter() {
        let mut state = requests(fixtures::view());
        select(&mut state, &file_ask());
        state.on_key(PopupKey::Enter, &CX);
        assert_eq!(modal_kind(&state), Some(Modal::Grant));
        core_of(state.on_key(PopupKey::Act('2'), &CX));
        assert!(state.modal.is_none());
        assert_eq!(shown_requests(&state).len(), 3);
    }

    #[test]
    fn a_digit_typed_into_the_search_leaves_the_filter() {
        let mut harness = open_on(120, 36, fixtures::view());
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Char('/'));
        assert!(state_of(&mut harness).hub.get_mut().filtering());
        press(&mut harness, KeyCode::Char('3'));
        let state = state_of(&mut harness);
        assert_eq!(state.filter, 0);
        assert_eq!(shown_requests(state).len(), 3);
        let screen = harness.draw();
        assert!(
            screen.contains("/ 3"),
            "the digit went to the search:\n{screen}"
        );
    }

    #[test]
    fn a_filter_that_keeps_nothing_draws_the_empty_list() {
        fn below_heading(harness: &mut Harness) -> Vec<String> {
            let screen = harness.draw();
            let label = FILTERS[0].label;
            screen
                .lines()
                .skip_while(|line| !line.contains(&format!("{label} ")))
                .skip(2)
                .map(str::to_string)
                .collect()
        }
        let no_files = fixtures::view_with(|view| {
            view.requests
                .retain(|request| !matches!(request.kind, RequestKind::Files { .. }));
        });
        let mut harness = open_on(120, 36, no_files);
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Char('3'));
        assert!(heading_row(&mut harness).contains(&format!("{} 0", FILTERS[2].label)));
        assert_eq!(shown_requests(state_of(&mut harness)), vec![]);
        let emptied = below_heading(&mut harness);

        let none = fixtures::view_with(|view| view.requests.clear());
        let mut harness = open_on(120, 36, none);
        press(&mut harness, KeyCode::Tab);
        let empty = below_heading(&mut harness);
        assert_eq!(emptied, empty);
        let first = emptied[0].split('│').nth(1).unwrap_or_default();
        assert!(!first.trim().is_empty(), "the list is blank: {first:?}");
    }

    #[test]
    fn every_action_applies_only_to_its_kind_of_request() {
        let view = fixtures::view();
        let kinds = [
            ("t", knock()),
            ("T", knock()),
            ("i", knock()),
            ("Enter", file_ask()),
            ("r", file_ask()),
        ];
        for spec in actions() {
            let (_, own) = kinds
                .iter()
                .find(|(key, _)| *key == spec.key)
                .unwrap_or_else(|| panic!("nothing says where {} applies", spec.key));
            for row in [question(), file_ask(), knock()] {
                let target = target(&view, &row);
                let applies = (spec.applies)(&target, &CX);
                assert_eq!(applies.is_ok(), row == *own, "{} on {row:?}", spec.key);
                assert_eq!(
                    (spec.command)(&target).is_some(),
                    row == *own,
                    "{}",
                    spec.key
                );
            }
        }
    }

    /// Each key the Requests hints name, pressed on the file request.
    #[test]
    fn every_key_the_requests_hints_name_does_what_it_says() {
        for key in hint_keys(SPEC.hints) {
            let mut harness = open_on(120, 36, fixtures::view());
            press(&mut harness, KeyCode::Tab);
            select(state_of(&mut harness), &file_ask());
            harness.draw();
            match key {
                "Tab" => {
                    press(&mut harness, KeyCode::Tab);
                    assert_eq!(state_of(&mut harness).tab, Tab::Contacts);
                }
                "v/1-4" => {
                    assert_eq!(FILTERS.len(), 4, "the hint names every filter");
                    for (at, digit) in ['1', '2', '3', '4'].into_iter().enumerate() {
                        press(&mut harness, KeyCode::Char(digit));
                        assert_eq!(state_of(&mut harness).filter, at, "{digit}");
                    }
                    press(&mut harness, KeyCode::Char('v'));
                    assert_eq!(state_of(&mut harness).filter, 0);
                }
                "Enter" => {
                    press(&mut harness, KeyCode::Enter);
                    assert_eq!(modal_kind(state_of(&mut harness)), Some(Modal::Grant));
                }
                "Space" => {
                    press(&mut harness, KeyCode::Char(' '));
                    assert!(state_of(&mut harness).menu);
                }
                "/" => {
                    press(&mut harness, KeyCode::Char('/'));
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::Filter);
                }
                "?" => {
                    press(&mut harness, KeyCode::Char('?'));
                    assert!(matches!(
                        harness.app.overlay_kind(),
                        Some(OverlayKind::Help)
                    ));
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                _ if MOVE.starts_with(key) => {
                    press(&mut harness, KeyCode::Down);
                    harness.draw();
                    assert_ne!(
                        state_of(&mut harness).hub.get_mut().selected(),
                        Some(&file_ask())
                    );
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn each_command_is_spelled_as_its_verbs_usage() {
        let view = fixtures::view();
        let build_bot = session_id("build-bot");
        let jo = fixtures::user_id("Jo");
        let cases = [
            (
                "t",
                knock(),
                format!(".mesh access trust session {}", build_bot.as_str()),
            ),
            (
                "T",
                knock(),
                format!(".mesh access trust user {}", jo.as_str()),
            ),
            (
                "i",
                knock(),
                format!(".mesh people info {}", build_bot.as_str()),
            ),
            ("Enter", file_ask(), ".mesh files grant fr".to_string()),
            ("r", file_ask(), ".mesh files refuse fr".to_string()),
        ];
        for (key, row, line) in cases {
            assert_eq!(
                (spec(key).command)(&target(&view, &row)),
                Some(line),
                "{key}"
            );
        }
    }

    #[test]
    fn trusting_all_of_a_user_the_mesh_has_not_named_says_why_not() {
        let view = fixtures::view_with(|view| {
            view.people.retain(|person| person.name != "Jo");
        });
        let row = knock();
        assert_eq!(
            (spec("T").applies)(&target(&view, &row), &CX),
            Err(NO_PERSON)
        );
        assert!((spec("t").applies)(&target(&view, &row), &CX).is_ok());
    }

    /// Each action's key pressed on the request it applies to, as the user would.
    #[test]
    fn every_action_key_does_what_it_says() {
        for (key, row) in [
            ("t", knock()),
            ("T", knock()),
            ("i", knock()),
            ("r", file_ask()),
        ] {
            let mut state = requests(fixtures::view());
            select(&mut state, &row);
            let c = key.chars().next().unwrap();
            core_of(state.on_key(PopupKey::Act(c), &CX));
            assert!(state.modal.is_none(), "{key} asks nothing of the frame's");
        }
        let mut state = requests(fixtures::view());
        select(&mut state, &file_ask());
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::None
        ));
        assert_eq!(modal_kind(&state), Some(Modal::Grant));
    }

    /// Each key a contact or file request's pane names, pressed with the
    /// pane holding the keys.
    #[test]
    fn every_key_a_panes_footer_names_does_what_it_says() {
        for (row, footer) in [(knock(), CONTACT_FOOTER), (file_ask(), FILES_FOOTER)] {
            for entry in footer {
                let mut state = requests(fixtures::view());
                select(&mut state, &row);
                state.on_key(PopupKey::Right, &CX);
                assert_eq!(state.pane(), PopupPane::Detail, "{entry}");
                let key = entry.split(' ').next().unwrap();
                let pressed = match key {
                    "Enter" => PopupKey::Enter,
                    key => PopupKey::Act(key.chars().next().unwrap()),
                };
                let outcome = state.on_key(pressed, &CX);
                match key {
                    "Enter" => assert_eq!(modal_kind(&state), Some(Modal::Grant)),
                    "c" => {
                        let PopupOutcome::ToComposer(line) = outcome else {
                            panic!("c on {row:?} sends nothing to the composer");
                        };
                        assert_eq!(line, command_line(".mesh files grant fr"));
                    }
                    _ => core_of(outcome),
                }
            }
        }
    }

    #[test]
    fn each_kind_of_request_reads_in_its_own_pane() {
        let view = fixtures::view();
        let theme = Theme::fallback(false);
        let pane = |row: &RowKey| {
            detail(&target(&view, row), &|tone| tone_style(tone, &theme))
                .unwrap_or_else(|| panic!("{row:?} has no pane"))
        };
        assert_eq!(
            pane(&knock())
                .focused_section()
                .map(|(heading, _)| heading.to_string()),
            Some(DETAILS.to_string())
        );
        assert!(pane(&file_ask()).focused_section().is_some());
        let question_pane = (inbox::SPEC.detail)(&target(&view, &question()), &|tone| {
            tone_style(tone, &theme)
        });
        assert_eq!(
            pane(&question())
                .focused_section()
                .map(|(heading, _)| heading.to_string()),
            question_pane.and_then(|pane| pane
                .focused_section()
                .map(|(heading, _)| heading.to_string()))
        );
    }

    #[test]
    fn peer_text_in_a_request_never_reaches_the_screen_unescaped() {
        let injected = "\u{1b}[2Jowned\u{7}";
        let view = fixtures::view_with(|view| {
            for request in &mut view.requests {
                match &mut request.kind {
                    RequestKind::Contact { intro } => *intro = Some(injected.to_string()),
                    RequestKind::Files { paths, reason } => {
                        paths.push(injected.to_string());
                        *reason = injected.to_string();
                    }
                    RequestKind::Question { .. } => {}
                }
            }
        });
        for row in [knock(), file_ask()] {
            let mut harness = open_on(120, 36, view.clone());
            press(&mut harness, KeyCode::Tab);
            select(state_of(&mut harness), &row);
            press(&mut harness, KeyCode::Right);
            if row == file_ask() {
                press(&mut harness, KeyCode::Enter);
            }
            let screen = harness.draw();
            assert!(!screen.contains('\u{1b}'), "{screen}");
            assert!(!screen.contains('\u{7}'), "{screen}");
            assert!(screen.contains("owned"), "{screen}");
        }
    }

    #[test]
    fn a_requests_reason_and_intro_keep_their_lines_in_the_pane_and_one_row_in_the_list() {
        const LINES: &str = "first line\n\nsecond paragraph\n- item";
        let view = fixtures::view_with(|view| {
            for request in &mut view.requests {
                match &mut request.kind {
                    RequestKind::Contact { intro } => *intro = Some(LINES.to_string()),
                    RequestKind::Files { reason, .. } => *reason = LINES.to_string(),
                    RequestKind::Question { .. } => {}
                }
            }
        });
        let lines = ["first line", "", "second paragraph", "- item"];
        for row in [knock(), file_ask()] {
            let mut harness = open_on(120, 36, view.clone());
            press(&mut harness, KeyCode::Tab);
            select(state_of(&mut harness), &row);
            press(&mut harness, KeyCode::Right);
            let screen = harness.draw();
            let said: Vec<&str> = screen
                .lines()
                .filter_map(|line| line.split_once(inbox::BAR.trim_end()))
                .map(|(_, said)| said.split('│').next().unwrap_or_default().trim()) // debris-exempt: the border is drawn
                .collect();
            assert!(
                said.windows(lines.len()).any(|window| window == lines),
                "{row:?}: {said:#?}\n{screen}"
            );
        }
        let item = items(&view)
            .into_iter()
            .find(|item| item.key == knock())
            .expect("the contact request has a row");
        assert_eq!(item.text, "first line  second paragraph - item");
    }

    #[test]
    fn a_file_requests_pane_shows_each_path_and_the_reason_printable() {
        let path = "docs/\u{1b}[2Jevil.md";
        let reason = "Before\u{7} Thursday";
        let view = fixtures::view_with(|view| {
            for request in &mut view.requests {
                if let RequestKind::Files { paths, reason: why } = &mut request.kind {
                    paths[0] = path.to_string();
                    *why = reason.to_string();
                }
            }
        });
        let mut harness = open_on(120, 36, view);
        press(&mut harness, KeyCode::Tab);
        select(state_of(&mut harness), &file_ask());
        press(&mut harness, KeyCode::Right);
        let state = state_of(&mut harness);
        assert_eq!(state.pane(), PopupPane::Detail);
        assert!(state.modal.is_none());
        let screen = harness.draw();
        for shown in [
            printable(path).as_str(),
            "docs/rollout.md",
            "Before Thursday",
        ] {
            assert!(screen.contains(shown), "{shown} in:\n{screen}");
        }
        assert!(!screen.contains('\u{1b}'), "{screen}");
        assert!(!screen.contains('\u{7}'), "{screen}");
    }

    /// Every chord the pop-up rows of `?` name and every action key,
    /// pressed with the file request highlighted, or the contact request
    /// for an action of contact requests.
    #[test]
    fn every_key_the_key_help_lists_works_on_requests() {
        let chords: Vec<&str> = KEY_HELP
            .iter()
            .filter(|row| row.context == HelpContext::Popups)
            .flat_map(|row| row.keys.split(" / "))
            .flat_map(|keys| match keys {
                "v/1-9" => vec!["v", "1-9"],
                keys => vec![keys],
            })
            .chain(actions().iter().map(|spec| spec.key))
            .collect();
        fn send(harness: &mut Harness, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
            let command = harness.app.handle_key(KeyEvent::new(code, modifiers));
            harness.draw();
            command
        }
        for chord in chords {
            let leaf = if matches!(chord, "t" | "T" | "i") {
                knock()
            } else {
                file_ask()
            };
            let mut harness = open_on(120, 36, fixtures::view());
            press(&mut harness, KeyCode::Tab);
            select(state_of(&mut harness), &leaf);
            harness.draw();
            let plain = KeyModifiers::NONE;
            let (code, modifiers, setup) = match chord {
                "j" => (KeyCode::Char('j'), plain, None),
                "k" => (KeyCode::Char('k'), plain, Some(KeyCode::Down)),
                "Down" => (KeyCode::Down, plain, None),
                "Up" => (KeyCode::Up, plain, Some(KeyCode::Down)),
                "PgDn" => (KeyCode::PageDown, plain, None),
                "PgUp" => (KeyCode::PageUp, plain, Some(KeyCode::PageDown)),
                "Right" => (KeyCode::Right, plain, None),
                "Left" => (KeyCode::Left, plain, Some(KeyCode::Right)),
                "Tab" => (KeyCode::Tab, plain, None),
                "Shift+Tab" => (KeyCode::BackTab, KeyModifiers::SHIFT, None),
                "Enter" => (KeyCode::Enter, plain, None),
                "Space" => (KeyCode::Char(' '), plain, None),
                "Alt+M" => (KeyCode::Char('m'), KeyModifiers::ALT, None),
                "Alt+Q" => (KeyCode::Char('q'), KeyModifiers::ALT, None),
                "Ctrl+C" => (KeyCode::Char('c'), KeyModifiers::CONTROL, None),
                "Esc" => (KeyCode::Esc, plain, None),
                "1-9" => (KeyCode::Char('3'), plain, None),
                key => {
                    let mut chars = key.chars();
                    let (Some(c), None) = (chars.next(), chars.next()) else {
                        panic!("no test presses {key}");
                    };
                    (KeyCode::Char(c), plain, None)
                }
            };
            if let Some(setup) = setup {
                send(&mut harness, setup, plain);
            }
            let before = state_of(&mut harness).hub.get_mut().selected().cloned();
            let command = send(&mut harness, code, modifiers);
            let runs = matches!(command, Some(Command::RunPopup(_)));
            if matches!(chord, "Alt+M" | "Esc" | "q" | "Alt+Q" | "Ctrl+C") {
                assert_eq!(harness.app.top_popup(), None, "{chord}");
                continue;
            }
            if chord == "?" {
                assert!(
                    matches!(harness.app.overlay_kind(), Some(OverlayKind::Help)),
                    "{chord}"
                );
                continue;
            }
            if chord == "c" {
                assert_eq!(harness.app.top_popup(), None, "{chord}");
                assert_eq!(
                    harness.app.composer_text(),
                    command_line(".mesh files grant fr"),
                    "{chord}"
                );
                continue;
            }
            let state = state_of(&mut harness);
            let highlighted = state.hub.get_mut().selected().cloned();
            match chord {
                "j" | "k" | "Down" | "Up" | "PgDn" | "PgUp" => {
                    assert_ne!(highlighted, before, "{chord}");
                }
                "Right" => assert_eq!(state.pane(), PopupPane::Detail, "{chord}"),
                "Left" => assert_eq!(state.pane(), PopupPane::List, "{chord}"),
                "Tab" => assert_eq!(state.tab, Tab::Contacts, "{chord}"),
                "Shift+Tab" => assert_eq!(state.tab, Tab::Inbox, "{chord}"),
                "Enter" => {
                    assert!(!runs, "{chord}");
                    assert_eq!(modal_kind(state), Some(Modal::Grant), "{chord}");
                }
                "Space" => assert!(state.menu, "{chord}"),
                "/" => assert_eq!(state.pane(), PopupPane::Filter, "{chord}"),
                "r" | "t" | "T" | "i" => assert!(runs, "{chord}"),
                "v" => assert_eq!(state.filter, 1, "{chord}"),
                "1-9" => assert_eq!(state.filter, 2, "{chord}"),
                key => panic!("nothing checks what {key} does"),
            }
        }
    }

    /// The area open on the Requests tab with `row` highlighted and its
    /// pane holding the keys.
    fn on_requests(width: u16, height: u16, row: &RowKey) -> Harness {
        let mut harness = open_on(width, height, snapshot_view());
        press(&mut harness, KeyCode::Tab);
        harness.draw();
        assert_eq!(state_of(&mut harness).tab, Tab::Requests);
        select(state_of(&mut harness), row);
        press(&mut harness, KeyCode::Right);
        harness
    }

    /// The fixture, the file request giving a reason long enough to wrap
    /// behind the grant dialog.
    fn snapshot_view() -> MeshView {
        fixtures::view_with(|view| {
            for request in &mut view.requests {
                if let RequestKind::Files { reason, .. } = &mut request.kind {
                    *reason = "For the rollout review before Thursday's deploy.".to_string();
                }
            }
        })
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

    /// Snapshots `state` at both sizes, and its colour tokens at the wide
    /// one, with `row`'s pane holding the keys and `arrange` run after.
    fn snapshot(state: &str, row: &RowKey, arrange: impl Fn(&mut Harness)) {
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            for (width, height) in [(120, 36), (80, 24)] {
                let mut harness = on_requests(width, height, row);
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
    fn a_contact_request_with_its_details_open_snapshots() {
        snapshot("requests_contact_details", &knock(), |harness| {
            press(harness, KeyCode::Char('d'));
        });
    }

    #[test]
    fn the_grant_dialog_over_a_file_request_snapshots() {
        snapshot("requests_grant_dialog", &file_ask(), |harness| {
            press(harness, KeyCode::Enter);
            press(harness, KeyCode::Down);
            assert_eq!(modal_kind(state_of(harness)), Some(Modal::Grant));
        });
    }

    #[test]
    fn a_file_requests_pane_snapshots() {
        snapshot("requests_files_pane", &file_ask(), |harness| {
            let state = state_of(harness);
            assert_eq!(state.pane(), PopupPane::Detail);
            assert!(state.modal.is_none());
        });
    }

    fn listed_on(width: u16, height: u16, row: &RowKey) -> Harness {
        let mut harness = open_on(width, height, fixtures::view());
        press(&mut harness, KeyCode::Tab);
        assert_eq!(state_of(&mut harness).tab, Tab::Requests);
        select(state_of(&mut harness), row);
        harness.draw();
        harness
    }

    #[test]
    fn enter_on_a_question_opens_the_answer_dialog() {
        let mut harness = listed_on(120, 36, &question());
        press(&mut harness, KeyCode::Enter);
        assert_eq!(modal_kind(state_of(&mut harness)), Some(Modal::Answer));
    }

    #[test]
    fn the_grant_dialogs_same_as_line_follows_the_highlight() {
        let lines = [
            ".mesh files grant fr --for 30m",
            ".mesh files grant fr --for 2h",
            ".mesh files grant fr --for 1d",
            ".mesh files grant fr --for <up to 30d>",
            ".mesh files grant fr --standing --workspace",
            ".mesh files grant fr --standing --global",
            ".mesh files refuse fr",
        ];
        for (width, height) in [(120, 36), (80, 24)] {
            let mut harness = listed_on(width, height, &file_ask());
            press(&mut harness, KeyCode::Enter);
            assert_eq!(modal_kind(state_of(&mut harness)), Some(Modal::Grant));
            for (at, line) in lines.iter().enumerate() {
                if at > 0 {
                    press(&mut harness, KeyCode::Down);
                }
                let screen = harness.draw();
                let same_as = screen
                    .lines()
                    .find(|row| row.contains("Same as "))
                    .unwrap_or_else(|| panic!("no Same as line at {width}x{height}:\n{screen}"));
                assert!(
                    same_as.contains(&format!("Same as {line} ")),
                    "option {} at {width}x{height}: {same_as}",
                    at + 1
                );
                for digit in 1..=7 {
                    assert!(
                        screen.contains(&format!(" {digit}  ")),
                        "option {digit} is not drawn at {width}x{height}:\n{screen}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_list_narrowed_to_files_still_grants_from_its_one_row() {
        let mut harness = open_on(120, 36, fixtures::view());
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Char('3'));
        assert_eq!(shown_requests(state_of(&mut harness)), vec![file_ask()]);
        select(state_of(&mut harness), &file_ask());
        harness.draw();
        press(&mut harness, KeyCode::Enter);
        assert_eq!(modal_kind(state_of(&mut harness)), Some(Modal::Grant));
        press(&mut harness, KeyCode::Esc);
        let state = state_of(&mut harness);
        assert!(state.modal.is_none());
        assert_eq!(state.filter, 2, "cancelling the dialog keeps the filter");
        assert_eq!(shown_requests(state), vec![file_ask()]);
    }

    #[test]
    fn no_hidden_entry_shows_on_requests_or_its_key_help() {
        let hidden = [
            "Health check",
            "health check",
            "setup wizard",
            "S setup",
            "p public nodes",
            "Invite someone",
            "Connect with a code",
            "Accept a reply code",
        ];
        let mut screens = Vec::new();
        for row in [question(), file_ask(), knock()] {
            let mut harness = listed_on(120, 36, &row);
            screens.push(harness.draw());
            press(&mut harness, KeyCode::Right);
            screens.push(harness.draw());
            press(&mut harness, KeyCode::Char('?'));
            screens.push(harness.draw());
        }
        let mut harness = listed_on(120, 36, &file_ask());
        press(&mut harness, KeyCode::Char(' '));
        screens.push(harness.draw());
        for screen in &screens {
            for entry in hidden {
                assert!(!screen.contains(entry), "{entry} is shown:\n{screen}");
            }
        }
    }

    #[test]
    fn with_no_requests_every_key_is_quiet() {
        let none = fixtures::view_with(|view| view.requests.clear());
        let mut state = requests(none);
        assert_eq!(shown_requests(&state), vec![]);
        for key in [
            PopupKey::Enter,
            PopupKey::Act('t'),
            PopupKey::Act('T'),
            PopupKey::Act('i'),
            PopupKey::Act('r'),
            PopupKey::Act('c'),
            PopupKey::Act('2'),
            PopupKey::Act('4'),
            PopupKey::Act('1'),
        ] {
            let outcome = state.on_key(key, &CX);
            assert!(
                !matches!(outcome, PopupOutcome::Run(_) | PopupOutcome::ToComposer(_)),
                "a key acted on no request"
            );
            assert!(state.modal.is_none(), "a dialog opened on no request");
        }
        let mut harness = open_on(80, 24, fixtures::view_with(|view| view.requests.clear()));
        press(&mut harness, KeyCode::Tab);
        let row = heading_row(&mut harness);
        for filter in FILTERS {
            let counted = format!("{} 0", filter.label);
            assert!(row.contains(&counted), "{counted} in {row}");
        }
    }
}
