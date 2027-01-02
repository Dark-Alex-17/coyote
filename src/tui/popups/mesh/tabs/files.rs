//! The Files tab: the files people offer the user and the ones fetched from them.

use super::super::MOVE;
use super::super::actions::{ActionSpec, Target};
use super::super::glyphs;
use super::super::tree::{self, Item, RowKey, Tone, Tree, printable};
use super::super::view::{
    Downloaded, DownloadsRead, MeshView, Person, Presence, Session, Standing, human_size,
};
use super::inbox::{SEPARATOR, Sender, ago, note};
use super::{Enter, Rows, TabSpec};
use crate::repl::mesh::{
    Consent, CoreCx, CoreOutcome, FilesListArgs, RemoteListArgs, Verb, confirmed, list_core,
    purge_inbox_files_core, purge_inbox_files_question,
};
use crate::tui::popups::PopupCx;
use crate::tui::popups::kit::detail::{DetailPane, Section};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::CoreJob;
use anyhow::Result;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::SystemTime;

/// Their files: the trusted sessions, each listed on Enter.
pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::Tree(trusted),
    hints: HINTS,
    detail,
    on_enter,
    empty: "No trusted sessions yet.",
    opens_result: true,
    ..TabSpec::EMPTY
};

/// Downloaded: what was fetched, under the sessions it came from.
pub(super) static DOWNLOADED: TabSpec = TabSpec {
    actions: downloaded_actions,
    rows: Rows::Tree(downloaded_tree),
    hints: DOWNLOADED_HINTS,
    detail: downloaded_detail,
    empty: "Nothing downloaded yet.",
    ..TabSpec::EMPTY
};

const VIEWS_HINT: &str = "v/1-3 their files/downloaded/my shares";
const HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "Enter list",
        VIEWS_HINT,
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "Enter list", "Esc close"],
];
const DOWNLOADED_HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        VIEWS_HINT,
        "P purge",
        "Space actions",
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "P purge", "Space actions", "Esc close"],
];
const LIST_FOOTER: &[&str] = &["Enter list"];
const SESSION_FOOTER: &[&str] = &["d details", "Esc back"];
/// The ellipsis marks the key that asks before it acts.
const DOWNLOADED_FOOTER: &[&str] = &["P purge downloads…", "d details", "Esc back"]; // debris-exempt: the ellipsis is drawn
const EMPTY_FOOTER: &[&str] = &["Esc back"];
const UNLISTED_FOOTER: &[&str] = &["P purge downloads…", "Esc back"]; // debris-exempt: the ellipsis is drawn
const SESSION_DETAILS: &str = "Details (d shows the full addresses)";
const FILE_DETAILS: &str = "Details (d shows where it is saved)";
const FILE: &str = "▫"; // debris-exempt: the glyph is drawn
const PURGE: &str = ".mesh messaging inbox --purge-files";
const NOTHING_DOWNLOADED: &str = "nothing is downloaded";
const NOT_DOWNLOADED: &str = "highlight a downloaded file";
const DOWNLOAD_FOLDER_NOTE: &str =
    "A file you fetch lands in this session's download folder, never your working tree.";
const PARTIAL_NOTE: &str =
    "The folder is too large to list whole; P still removes everything in it.";
const NOTHING_DOWNLOADED_NOTE: &str = "Nothing is downloaded into this session's folder.";
const UNREADABLE_NOTE: &str =
    "The download folder could not be read; P still removes everything in it.";

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

static DOWNLOADED_ACTIONS: &[ActionSpec] = &[ActionSpec {
    verb: Some(Verb::MessagingInbox),
    key: "P",
    label: "purge downloads",
    applies: anything_downloaded,
    command: |_| Some(PURGE.to_string()),
    opens: None,
    job: |_| Some(Box::new(|cx| Box::pin(async move { purge(&cx).await }))),
    danger: true,
    core_confirms: true,
    call: |_| None,
}];

pub(crate) fn downloaded_actions() -> &'static [ActionSpec] {
    DOWNLOADED_ACTIONS
}

/// A folder read only in part, or not at all, may hold files no row shows.
fn anything_downloaded(target: &Target<'_>, _: &PopupCx) -> Result<(), &'static str> {
    if target.view.downloaded.is_empty() && target.view.downloads == DownloadsRead::Whole {
        return Err(NOTHING_DOWNLOADED);
    }
    Ok(())
}

/// Empties the download folder as `.mesh messaging inbox --purge-files` does: what it
/// holds is counted when the job runs, and asked about unless there is nothing.
async fn purge(cx: &CoreCx<'_>) -> Result<CoreOutcome> {
    let Some(question) = purge_inbox_files_question(cx)? else {
        return Ok(CoreOutcome {
            text: "Nothing is downloaded; nothing to remove.".into(),
            ..CoreOutcome::empty()
        });
    };
    confirmed(cx, question, |consent| purge_inbox_files_core(cx, consent)).await
}

/// The trusted sessions alone, under the people they belong to.
fn trusted(view: &MeshView, now: SystemTime) -> Tree {
    let trusted = sessions_where(view, |session| session.standing == Standing::Trusted);
    tree::people(&trusted, &[], false, now)
}

/// `view`'s people with only the sessions `keep` accepts.
fn sessions_where(view: &MeshView, keep: impl Fn(&Session) -> bool) -> MeshView {
    let people = view
        .people
        .iter()
        .map(|person| Person {
            id: person.id.clone(),
            name: person.name.clone(),
            every_session: person.every_session,
            sessions: person
                .sessions
                .iter()
                .filter(|s| keep(s))
                .cloned()
                .collect(),
        })
        .collect();
    MeshView {
        people,
        ..MeshView::default()
    }
}

fn trusted_session<'a>(target: &Target<'a>) -> Option<(&'a Person, &'a Session)> {
    let Some(RowKey::Session(id)) = target.key else {
        return None;
    };
    target.view.people.iter().find_map(|person| {
        person
            .sessions
            .iter()
            .find(|session| session.id == *id && session.standing == Standing::Trusted)
            .map(|session| (person, session))
    })
}

/// A quiet session may still answer; one that left or was never heard cannot.
fn listable(session: &Session) -> bool {
    matches!(session.presence, Presence::Online | Presence::Quiet)
}

/// Enter on a session that can answer asks it for its listing, which opens
/// in the Result dialog.
fn on_enter(target: &Target<'_>) -> Option<Enter> {
    let (_, session) = trusted_session(target).filter(|(_, session)| listable(session))?;
    Some(Enter::Run(list(session)))
}

fn list(session: &Session) -> CoreJob {
    let args = RemoteListArgs {
        destination: session.id.as_str().to_string(),
        session: session.id.short().to_string(),
        prefix: None,
        cursor: None,
    };
    Box::new(move |cx| {
        Box::pin(async move { list_core(&cx, FilesListArgs::Remote(args), Consent::Yes).await })
    })
}

/// A trusted session: who it is, whether it can answer now, and what Enter
/// asks it.
fn detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let (person, session) = trusted_session(target)?;
    Some(session_pane(person, session, target.now, tone))
}

fn session_pane(
    person: &Person,
    session: &Session,
    now: SystemTime,
    tone: &dyn Fn(Tone) -> Style,
) -> DetailPane {
    let name = printable(&session.name);
    let user = printable(&person.name);
    let (status, footer, said) = if listable(session) {
        (
            "Enter to list",
            LIST_FOOTER,
            format!("Enter asks {name} which files it shares with you. {DOWNLOAD_FOLDER_NOTE}"),
        )
    } else {
        (
            "offline: can't list",
            &[][..],
            format!(
                "{name} is not online to say which files it shares with you. {DOWNLOAD_FOLDER_NOTE}"
            ),
        )
    };
    let who = Line::from(vec![
        Span::styled(format!("{name} ({user})"), tone(Tone::Text)),
        Span::styled(
            format!("{SEPARATOR}{}", printable(session.id.short())),
            tone(Tone::Faded),
        ),
    ]);
    let facts = Section::new("").field_line("Session", who).field_styled(
        "Presence",
        presence(session, now),
        tone(Tone::Presence(session.presence)),
    );
    let details = Section::collapsible(SESSION_DETAILS)
        .field("Session", printable(session.id.as_str()))
        .field("User", printable(person.id.as_str()));
    DetailPane::new(format!("{} {name}", glyphs::presence(session.presence)))
        .ruled()
        .title_style(tone(Tone::Name).add_modifier(Modifier::BOLD))
        .status(Span::styled(status, tone(Tone::Faded)))
        .footer(SESSION_FOOTER)
        .footer_until_focused(footer)
        .section(facts)
        .section(details)
        .section(note(Section::new("").rule(), &said, tone))
}

fn presence(session: &Session, now: SystemTime) -> String {
    let heard = |lead: &str, at: Option<SystemTime>| match at {
        Some(at) => format!("{lead} {}", ago(at, now)),
        None => lead.to_string(),
    };
    match session.presence {
        Presence::ThisSession | Presence::Online => "Online".to_string(),
        Presence::Quiet => heard("Quiet, last seen", session.last_heard),
        Presence::Left => heard("Left", session.left_at),
        Presence::Unheard => "Never seen".to_string(),
    }
}

/// What was fetched, under the session whose folder holds it. With nothing
/// to list, this session's own row stands in, so its pane can say why.
fn downloaded_tree(view: &MeshView, now: SystemTime) -> Tree {
    if !view.downloaded.is_empty() {
        return tree::people(view, &downloads(view), true, now);
    }
    let Some(this) = &view.me.this else {
        return Tree::default();
    };
    tree::people(
        &sessions_where(view, |session| session.id == this.id),
        &[],
        false,
        now,
    )
}

/// A folder named for no session the view knows has no row to sit under.
fn downloads(view: &MeshView) -> Vec<Item> {
    view.downloaded
        .iter()
        .map(|file| Item {
            key: RowKey::Downloaded(file.id.clone()),
            session: file.from.clone(),
            at: file.modified,
            new: false,
            glyph: FILE,
            text: printable(&file.path),
            tone: Tone::Text,
            tag: None,
            column: None,
            model_unread: false,
        })
        .collect()
}

fn highlighted<'a>(target: &Target<'a>) -> Result<&'a Downloaded, &'static str> {
    let Some(RowKey::Downloaded(id)) = target.key else {
        return Err(NOT_DOWNLOADED);
    };
    target
        .view
        .downloaded
        .iter()
        .find(|file| file.id == *id)
        .ok_or(NOT_DOWNLOADED)
}

/// A downloaded file: from whom, how big, when it changed and where it is.
fn downloaded_detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let Ok(file) = highlighted(target) else {
        return unlisted_detail(target, tone);
    };
    let from = Sender::of(target.view, &file.from);
    let who = Line::from(vec![
        Span::styled(
            format!("{} ({})", from.session, from.user),
            tone(Tone::Text),
        ),
        Span::styled(
            format!("{SEPARATOR}{}", printable(from.id.short())),
            tone(Tone::Faded),
        ),
    ]);
    let facts = Section::new("")
        .field_line("From", who)
        .field_styled("Size", human_size(file.size), tone(Tone::Name))
        .field("Changed", ago(file.modified, target.now))
        .field("Here", "in this session's download folder");
    let details = Section::collapsible(FILE_DETAILS).field("Saved as", printable(file.id.as_str()));
    let mut pane = DetailPane::new(format!("{FILE} {}", printable(&file.path)))
        .ruled()
        .title_style(tone(Tone::Kind).add_modifier(Modifier::BOLD))
        .status(Span::styled("downloaded", tone(Tone::Faded)))
        .footer(DOWNLOADED_FOOTER)
        .section(facts)
        .section(details)
        .section(note(
            Section::new("").rule(),
            "P removes everything downloaded into this session's folder, after asking.",
            tone,
        ));
    if target.view.downloads == DownloadsRead::Partial {
        pane = pane.section(note(Section::new(""), PARTIAL_NOTE, tone));
    }
    Some(pane)
}

/// This session's row, which stands in when no file is listed: why none is.
fn unlisted_detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let this = target.view.me.this.as_ref()?;
    let shown =
        target.view.downloaded.is_empty() && target.key == Some(&RowKey::Session(this.id.clone()));
    if !shown {
        return None;
    }
    let (footer, said) = match target.view.downloads {
        DownloadsRead::Whole => (EMPTY_FOOTER, NOTHING_DOWNLOADED_NOTE),
        DownloadsRead::Partial => (UNLISTED_FOOTER, PARTIAL_NOTE),
        DownloadsRead::Unreadable => (UNLISTED_FOOTER, UNREADABLE_NOTE),
    };
    Some(
        DetailPane::new(format!(
            "{} {}",
            glyphs::presence(Presence::ThisSession),
            printable(&this.name)
        ))
        .ruled()
        .title_style(tone(Tone::Name).add_modifier(Modifier::BOLD))
        .footer(footer)
        .section(note(Section::new(""), said, tone)),
    )
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{CX, loaded, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::view::{DownloadId, SessionId};
    use super::super::super::{STRIP, Tab, fixtures, tone_style};
    use super::*;
    use crate::config::AppState;
    use crate::prompt::ScriptedPrompter;
    use crate::repl::mesh::COMMANDS;
    use crate::tui::Command;
    use crate::tui::keys::{HelpContext, KEY_HELP, OverlayKind, PopupPane};
    use crate::tui::popups::kit::detail::DetailView;
    use crate::tui::popups::run::PopupJob;
    use crate::tui::popups::{PopupId, PopupKey, PopupOutcome, RunResult};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::tui::theme::Theme;
    use crate::utils::create_abort_signal;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use ratatui::widgets::Widget;
    use std::collections::HashSet;

    const INJECTED: &str = "\u{1b}[2J\u{1b}]0;owned\u{7}x\u{9b}31m\u{8}\u{0}y";
    /// The keys the frame keeps for itself, and the one that opens the details.
    const FRAME_KEYS: [&str; 6] = ["h", "l", "v", "c", "j", "d"];

    fn session(name: &str) -> RowKey {
        RowKey::Session(fixtures::session_id(name))
    }

    fn download(from: &str, path: &str) -> RowKey {
        let from = fixtures::session_id(from);
        RowKey::Downloaded(DownloadId::new(&format!("{}/{path}", from.as_str())))
    }

    fn notes() -> RowKey {
        download("ephemeris", "docs/parser-notes.md")
    }

    fn downloaded_view() -> MeshView {
        fixtures::view_with(fixtures::with_downloads)
    }

    fn target<'a>(view: &'a MeshView, key: &'a RowKey) -> Target<'a> {
        Target {
            key: Some(key),
            view,
            now: fixtures::now(),
        }
    }

    /// The area open on the Files tab of `view`, `v` pressed `views` times
    /// and `key` highlighted.
    fn files_on(width: u16, height: u16, view: MeshView, views: usize, key: &RowKey) -> Harness {
        let mut harness = open_on(width, height, view);
        for _ in 0..3 {
            press(&mut harness, KeyCode::Tab);
        }
        for _ in 0..views {
            press(&mut harness, KeyCode::Char('v'));
        }
        harness.draw();
        let shown = [Tab::Files, Tab::Downloaded][views];
        assert_eq!(state_of(&mut harness).tab, shown);
        select(state_of(&mut harness), key);
        harness.draw();
        harness
    }

    fn their_files_on(width: u16, height: u16, view: MeshView, key: &RowKey) -> Harness {
        files_on(width, height, view, 0, key)
    }

    fn downloaded_on(width: u16, height: u16, view: MeshView, key: &RowKey) -> Harness {
        files_on(width, height, view, 1, key)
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

    fn shown_keys(view: &MeshView, spec: &TabSpec) -> Vec<RowKey> {
        tree::build(view, spec, fixtures::now())
            .visible(&HashSet::new())
            .map(|row| row.key.clone())
            .collect()
    }

    fn pane_of(view: &MeshView, key: &RowKey, spec: &TabSpec) -> DetailPane {
        let theme = Theme::fallback(false);
        (spec.detail)(&target(view, key), &|tone| tone_style(tone, &theme))
            .expect("the row has a pane")
    }

    fn draw(pane: &mut DetailPane, area: Rect) -> Buffer {
        let mut buf = Buffer::empty(area);
        DetailView {
            pane,
            actions: None,
            theme: &Theme::fallback(false),
        }
        .render(area, &mut buf);
        buf
    }

    #[test]
    fn their_files_snapshots() {
        let ephemeris = session("ephemeris");
        let mut harness = their_files_on(120, 36, fixtures::view(), &ephemeris);
        insta::assert_snapshot!("files_their_files_120x36", harness.draw());
        insta::assert_snapshot!(
            "files_their_files_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );

        let mut harness = their_files_on(80, 24, fixtures::view(), &ephemeris);
        insta::assert_snapshot!("files_their_files_80x24", harness.draw());
    }

    #[test]
    fn downloaded_snapshots() {
        let mut harness = downloaded_on(120, 36, downloaded_view(), &notes());
        insta::assert_snapshot!("files_downloaded_120x36", harness.draw());
        insta::assert_snapshot!(
            "files_downloaded_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );

        let mut harness = downloaded_on(80, 24, downloaded_view(), &notes());
        insta::assert_snapshot!("files_downloaded_80x24", harness.draw());
    }

    #[test]
    fn their_files_lists_only_the_trusted_sessions() {
        let shown = shown_keys(&fixtures::view(), &SPEC);
        let sessions: Vec<&RowKey> = shown
            .iter()
            .filter(|key| matches!(key, RowKey::Session(_)))
            .collect();
        assert_eq!(
            sessions,
            [
                &session("ephemeris"),
                &session("review"),
                &session("laptop")
            ]
        );
        let groups: Vec<&RowKey> = shown
            .iter()
            .filter(|key| matches!(key, RowKey::Group(_)))
            .collect();
        assert_eq!(groups, [&RowKey::Group(Standing::Trusted)]);
    }

    #[test]
    fn downloads_sit_under_the_session_they_came_from() {
        let view = fixtures::view_with(|view| {
            fixtures::with_downloads(view);
            let stranger = "ab".repeat(16);
            view.downloaded.push(Downloaded {
                id: DownloadId::new(&format!("{stranger}/lost.txt")),
                from: SessionId::new(&stranger),
                path: "lost.txt".to_string(),
                size: 1,
                modified: fixtures::now(),
            });
        });
        let shown = shown_keys(&view, &DOWNLOADED);
        let at = |key: &RowKey| shown.iter().position(|shown| shown == key).unwrap();
        let ephemeris = at(&session("ephemeris"));
        let laptop = at(&session("laptop"));
        let rollout = at(&download("laptop", "notes/rollout.txt"));
        assert_eq!(at(&download("ephemeris", "docs/ci.md")), ephemeris + 1);
        assert_eq!(at(&notes()), ephemeris + 2);
        assert_eq!(rollout, laptop + 1);
        assert!(!shown.contains(&session("review")), "{shown:?}");
        let files = shown
            .iter()
            .filter(|key| matches!(key, RowKey::Downloaded(_)))
            .count();
        assert_eq!(files, 3, "a folder of no known session has no row");
    }

    #[test]
    fn enter_lists_a_session_that_can_answer_and_only_focuses_one_that_cannot() {
        let view = fixtures::view();
        for (key, lists) in [
            (session("ephemeris"), true),
            (session("review"), true),
            (session("laptop"), false),
            (session("build-bot"), false),
            (RowKey::Group(Standing::Trusted), false),
        ] {
            let enter = on_enter(&target(&view, &key));
            assert_eq!(matches!(enter, Some(Enter::Run(_))), lists, "{key:?}");
            assert_eq!(enter.is_some(), lists, "{key:?}");
        }

        let mut harness = their_files_on(120, 36, fixtures::view(), &session("laptop"));
        assert_eq!(
            harness
                .app
                .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            None
        );
        assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail);
        let mut harness = their_files_on(120, 36, fixtures::view(), &session("ephemeris"));
        assert!(matches!(
            harness
                .app
                .handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Command::RunPopup(_))
        ));
    }

    #[test]
    fn a_session_pane_says_whether_enter_can_list_it() {
        let view = fixtures::view();
        let rows = |key: &RowKey| -> Vec<String> {
            let mut pane = pane_of(&view, key, &SPEC);
            let buf = draw(&mut pane, Rect::new(0, 0, 58, 30));
            (0..buf.area.height)
                .map(|y| {
                    let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
                    row.trim().to_string()
                })
                .collect()
        };
        let online = rows(&session("ephemeris"));
        let offline = rows(&session("laptop"));
        assert!(online[0].contains("ephemeris"), "{online:#?}");
        assert!(offline[0].contains("laptop"), "{offline:#?}");
        assert_ne!(online[0], offline[0], "the status tells them apart");
        assert!(
            online.iter().any(|row| row.contains("Enter list")),
            "{online:#?}"
        );
        assert!(
            !offline.iter().any(|row| row.contains("Enter list")),
            "{offline:#?}"
        );
        for rows in [&online, &offline] {
            assert!(
                rows.iter()
                    .any(|row| row.contains("a71c04d2") || row.contains("88f2b0c4")),
                "{rows:#?}"
            );
        }
        let target = target(&view, &RowKey::Group(Standing::Trusted));
        assert!(detail(&target, &|_| Style::new()).is_none());
    }

    const LISTING_SIZES: [(u16, u16); 3] = [(80, 24), (120, 36), (160, 48)];
    const LISTING_HEAD: &str = "ephemeris shares 24 files with you:";
    const LAST_PATH: &str = "rollout.md";

    /// More lines than the dialog holds at 80x24, the last a path wider than the box.
    fn listing() -> String {
        let mut lines = vec![LISTING_HEAD.to_string()];
        lines.extend((1..=23).map(|n| format!("docs/chapter-{n:02}.md  2 KB")));
        lines.push(format!(
            "notes/{}{LAST_PATH}  1 KB",
            "a-folder-with-a-long-name/".repeat(4)
        ));
        lines.join("\n")
    }

    /// The Files tab at `width` by `height` after Enter on ephemeris ran its
    /// listing and the listing came back.
    fn listed(width: u16, height: u16) -> Harness {
        let mut harness = their_files_on(width, height, fixtures::view(), &session("ephemeris"));
        assert!(matches!(
            send(&mut harness, KeyCode::Enter),
            Some(Command::RunPopup(_))
        ));
        state_of(&mut harness).on_result(RunResult {
            output: listing(),
            error: None,
            cancelled: false,
        });
        harness
    }

    #[test]
    fn a_listing_opens_whole_in_the_result_dialog() {
        for (width, height) in LISTING_SIZES {
            let mut harness = listed(width, height);
            assert_eq!(state_of(&mut harness).pane(), PopupPane::Dialog);
            insta::assert_snapshot!(format!("files_listing_{width}x{height}"), harness.draw());
        }
    }

    #[test]
    fn a_long_listing_pages_to_its_last_line() {
        let mut harness = listed(80, 24);
        let first = harness.draw();
        assert!(first.contains(LISTING_HEAD), "{first}");
        assert!(first.contains("Lines 1-"), "{first}");
        assert!(!first.contains(LAST_PATH), "{first}");
        send(&mut harness, KeyCode::PageDown);
        let paged = harness.draw();
        assert!(!paged.contains("Lines 1-"), "{paged}");
        assert!(!paged.contains(LISTING_HEAD), "{paged}");
        for _ in 0..listing().lines().count() {
            if harness.draw().contains(LAST_PATH) {
                break;
            }
            send(&mut harness, KeyCode::PageDown);
        }
        let last = harness.draw();
        assert!(last.contains(LAST_PATH), "{last}");
        send(&mut harness, KeyCode::PageUp);
        assert!(!harness.draw().contains(LAST_PATH));
    }

    #[test]
    fn esc_closes_the_listing_and_leaves_the_status_line() {
        for (width, height) in LISTING_SIZES {
            let mut harness = listed(width, height);
            assert_eq!(send(&mut harness, KeyCode::Esc), None);
            assert_eq!(harness.app.top_popup(), Some(PopupId::Mesh));
            let state = state_of(&mut harness);
            assert_eq!(state.pane(), PopupPane::Detail);
            assert!(state.banner.is_some());
            let screen = harness.draw();
            assert!(screen.contains(LISTING_HEAD), "{screen}");
            assert!(!screen.contains("docs/chapter-02.md"), "{screen}");
        }
    }

    #[test]
    fn a_failed_listing_stays_on_the_status_line() {
        let mut harness = their_files_on(120, 36, fixtures::view(), &session("ephemeris"));
        send(&mut harness, KeyCode::Enter);
        let state = state_of(&mut harness);
        state.on_result(RunResult {
            output: String::new(),
            error: Some("ephemeris did not list its files".to_string()),
            cancelled: false,
        });
        assert_eq!(state.pane(), PopupPane::Detail);
        assert!(state.banner.is_some());
    }

    #[test]
    fn a_downloaded_pane_names_the_sender_and_the_size() {
        let view = downloaded_view();
        let mut pane = pane_of(&view, &notes(), &DOWNLOADED);
        let buf = draw(&mut pane, Rect::new(0, 0, 58, 30));
        let screen: String = (0..buf.area.height)
            .flat_map(|y| (0..buf.area.width).map(move |x| (x, y)))
            .map(|at| buf[at].symbol().to_string())
            .collect();
        for shown in ["parser-notes.md", "ephemeris (Maki)", &human_size(4_096)] {
            assert!(screen.contains(shown), "{shown}: {screen}");
        }
        let session = session("ephemeris");
        let target = target(&view, &session);
        assert!(downloaded_detail(&target, &|_| Style::new()).is_none());
    }

    fn pane_says(view: &MeshView, key: &RowKey, said: &str) -> bool {
        let mut pane = pane_of(view, key, &DOWNLOADED);
        let buf = draw(&mut pane, Rect::new(0, 0, 160, 30));
        (0..buf.area.height).any(|y| {
            let row: String = (0..buf.area.width).map(|x| buf[(x, y)].symbol()).collect();
            row.contains(said)
        })
    }

    #[test]
    fn a_downloaded_pane_says_when_the_list_is_partial() {
        assert!(!pane_says(&downloaded_view(), &notes(), PARTIAL_NOTE));
        let partial = fixtures::view_with(|view| {
            fixtures::with_downloads(view);
            view.downloads = DownloadsRead::Partial;
        });
        assert!(pane_says(&partial, &notes(), PARTIAL_NOTE));
    }

    #[test]
    fn an_empty_list_shows_this_sessions_row_saying_why_it_is_empty() {
        let this = RowKey::Session(fixtures::view().me.this.unwrap().id);
        for (read, said, purges) in [
            (DownloadsRead::Whole, NOTHING_DOWNLOADED_NOTE, false),
            (DownloadsRead::Partial, PARTIAL_NOTE, true),
            (DownloadsRead::Unreadable, UNREADABLE_NOTE, true),
        ] {
            let view = fixtures::view_with(|view| view.downloads = read);
            let sessions: Vec<RowKey> = shown_keys(&view, &DOWNLOADED)
                .into_iter()
                .filter(|key| matches!(key, RowKey::Session(_)))
                .collect();
            assert_eq!(sessions, std::slice::from_ref(&this), "{read:?}");
            for note in [NOTHING_DOWNLOADED_NOTE, PARTIAL_NOTE, UNREADABLE_NOTE] {
                assert_eq!(pane_says(&view, &this, note), note == said, "{read:?}");
            }
            let [spec] = downloaded_actions() else {
                panic!("the Downloaded view offers the purge alone");
            };
            assert_eq!((spec.applies)(&target(&view, &this), &CX).is_ok(), purges);

            let mut harness = downloaded_on(120, 36, view, &this);
            let screen = harness.draw();
            assert_eq!(
                screen.contains("P purge downloads"),
                purges,
                "{read:?}:\n{screen}"
            );
        }
        let view = fixtures::view();
        let other = session("ephemeris");
        let target = target(&view, &other);
        assert!(downloaded_detail(&target, &|_| Style::new()).is_none());
    }

    #[test]
    fn v_steps_through_their_files_downloaded_and_my_shares() {
        let mut state = loaded(fixtures::view());
        for _ in 0..3 {
            state.on_key(PopupKey::Tab, &CX);
        }
        assert_eq!(state.tab, Tab::Files);
        for next in [Tab::Downloaded, Tab::Shares, Tab::Files] {
            state.on_key(PopupKey::Act('v'), &CX);
            assert_eq!(state.tab, next);
            assert_eq!(STRIP[state.tabs.active()].1, Tab::Files, "{next:?}");
        }
    }

    #[test]
    fn purge_applies_only_while_something_is_downloaded() {
        let [spec] = downloaded_actions() else {
            panic!("the Downloaded view offers the purge alone");
        };
        let key = notes();
        let empty = fixtures::view();
        let full = downloaded_view();
        assert!((spec.applies)(&target(&empty, &key), &CX).is_err());
        assert_eq!((spec.applies)(&target(&full, &key), &CX), Ok(()));
        assert_eq!((spec.command)(&target(&full, &key)).as_deref(), Some(PURGE));
        assert!(spec.danger && spec.core_confirms);
        assert!(actions().is_empty());
    }

    #[test]
    fn no_files_action_claims_a_key_the_frame_keeps() {
        for spec in actions().iter().chain(downloaded_actions()) {
            assert!(!FRAME_KEYS.contains(&spec.key), "{}", spec.key);
        }
    }

    /// The job counts what is staged itself, so with no mesh it refuses
    /// before it asks anything.
    #[tokio::test]
    async fn the_purge_job_asks_through_its_core_and_refuses_with_no_mesh() {
        let view = downloaded_view();
        let key = notes();
        let job = (downloaded_actions()[0].job)(&target(&view, &key)).expect("the purge has a job");
        let app = AppState::test_with(|_| {});
        let prompter = ScriptedPrompter::new(Vec::new());
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &prompter,
        };

        assert!(job(cx).await.is_err());
        assert!(prompter.requests().is_empty());
    }

    #[test]
    fn each_command_is_spelled_as_its_verbs_usage() {
        let view = downloaded_view();
        let key = notes();
        for spec in downloaded_actions() {
            let line = (spec.command)(&target(&view, &key)).expect("each action names its command");
            let verb = COMMANDS
                .iter()
                .find(|verb| line.starts_with(&format!(".mesh {} {} ", verb.group, verb.verb)))
                .unwrap_or_else(|| panic!("no verb runs {line}"));
            let head = format!(".mesh {} {}", verb.group, verb.verb);
            for word in line[head.len()..].split_whitespace() {
                assert!(verb.usage.contains(word), "{line}: {}", verb.usage);
            }
        }
    }

    #[test]
    fn peer_text_never_reaches_the_screen_unescaped() {
        let path = format!("docs/notes{INJECTED}.md");
        let key = download("ephemeris", &path);
        let view = fixtures::view_with(|view| {
            for person in &mut view.people {
                person.name.push_str(INJECTED);
                for session in &mut person.sessions {
                    session.name.push_str(INJECTED);
                }
            }
            let RowKey::Downloaded(id) = &key else {
                unreachable!()
            };
            view.downloaded.push(Downloaded {
                id: id.clone(),
                from: fixtures::session_id("ephemeris"),
                path: path.clone(),
                size: 10,
                modified: fixtures::now(),
            });
        });
        for (key, spec) in [(session("ephemeris"), &SPEC), (key.clone(), &DOWNLOADED)] {
            let mut pane = pane_of(&view, &key, spec);
            assert!(pane.toggle(), "{key:?}: the details open");
            let buf = draw(&mut pane, Rect::new(0, 0, 58, 30));
            for cell in buf.content() {
                assert!(
                    !cell.symbol().chars().any(char::is_control),
                    "{key:?}: {:?}",
                    cell.symbol()
                );
            }
        }
        for (views, key) in [(0, session("ephemeris")), (1, key)] {
            let mut harness = files_on(120, 36, view.clone(), views, &key);
            let screen = harness.draw();
            assert!(
                !screen.chars().any(|c| c.is_control() && c != '\n'),
                "{screen:?}"
            );
        }
    }

    /// The 80-column hint rows have no room for `? keys`; the key still works.
    #[test]
    fn the_question_mark_opens_the_key_help_at_80x24() {
        for views in [0, 1] {
            let key = [session("ephemeris"), notes()][views].clone();
            let mut harness = files_on(80, 24, downloaded_view(), views, &key);
            press(&mut harness, KeyCode::Char('?'));
            assert!(matches!(
                harness.app.overlay_kind(),
                Some(OverlayKind::Help)
            ));
        }
    }

    fn send(harness: &mut Harness, code: KeyCode) -> Option<Command> {
        harness
            .app
            .handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    /// Each key the Their files hints name, pressed on a session that can
    /// answer.
    #[test]
    fn every_key_the_their_files_hints_name_does_what_it_says() {
        let leaf = session("ephemeris");
        for key in hint_keys(SPEC.hints) {
            let mut harness = their_files_on(120, 36, fixtures::view(), &leaf);
            match key {
                "Tab" => {
                    send(&mut harness, KeyCode::Tab);
                    assert_eq!(state_of(&mut harness).tab, Tab::Me);
                }
                "Enter" => {
                    assert!(matches!(
                        send(&mut harness, KeyCode::Enter),
                        Some(Command::RunPopup(_))
                    ));
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail);
                }
                "v/1-3" => {
                    send(&mut harness, KeyCode::Char('v'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Downloaded);
                    for (digit, tab) in [('3', Tab::Shares), ('1', Tab::Files)] {
                        send(&mut harness, KeyCode::Char(digit));
                        assert_eq!(state_of(&mut harness).tab, tab, "{digit}");
                    }
                }
                "?" => {
                    send(&mut harness, KeyCode::Char('?'));
                    assert!(matches!(
                        harness.app.overlay_kind(),
                        Some(OverlayKind::Help)
                    ));
                }
                "Esc" => {
                    send(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                _ if MOVE.starts_with(key) => {
                    send(&mut harness, KeyCode::Down);
                    harness.draw();
                    assert_ne!(state_of(&mut harness).hub.get_mut().selected(), Some(&leaf));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// Each key the Downloaded hints name, pressed on a downloaded file.
    #[test]
    fn every_key_the_downloaded_hints_name_does_what_it_says() {
        let leaf = notes();
        for key in hint_keys(DOWNLOADED.hints) {
            let mut harness = downloaded_on(120, 36, downloaded_view(), &leaf);
            match key {
                "Tab" => {
                    send(&mut harness, KeyCode::Tab);
                    assert_eq!(state_of(&mut harness).tab, Tab::Me);
                }
                "v/1-3" => {
                    send(&mut harness, KeyCode::Char('v'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Shares);
                    send(&mut harness, KeyCode::Char('2'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Downloaded);
                }
                "P" => assert!(matches!(
                    send(&mut harness, KeyCode::Char('P')),
                    Some(Command::RunPopup(_))
                )),
                "Space" => {
                    send(&mut harness, KeyCode::Char(' '));
                    assert!(state_of(&mut harness).menu);
                }
                "?" => {
                    send(&mut harness, KeyCode::Char('?'));
                    assert!(matches!(
                        harness.app.overlay_kind(),
                        Some(OverlayKind::Help)
                    ));
                }
                "Esc" => {
                    send(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                _ if MOVE.starts_with(key) => {
                    send(&mut harness, KeyCode::Down);
                    harness.draw();
                    assert_ne!(state_of(&mut harness).hub.get_mut().selected(), Some(&leaf));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    fn footer_key(entry: &str) -> KeyCode {
        match entry.split(' ').next().unwrap() {
            "Esc" => KeyCode::Esc,
            "Enter" => KeyCode::Enter,
            key => KeyCode::Char(key.chars().next().unwrap()),
        }
    }

    /// Each key a session pane's footer names: Enter while the list has the
    /// keys, the rest once the pane has them.
    #[test]
    fn every_key_the_session_footer_names_does_what_it_says() {
        let leaf = session("ephemeris");
        for entry in LIST_FOOTER {
            let mut harness = their_files_on(120, 36, fixtures::view(), &leaf);
            let screen = harness.draw();
            assert!(screen.contains(entry), "{screen}");
            assert!(matches!(
                send(&mut harness, footer_key(entry)),
                Some(Command::RunPopup(_))
            ));
        }
        for entry in SESSION_FOOTER {
            let mut harness = their_files_on(120, 36, fixtures::view(), &session("laptop"));
            send(&mut harness, KeyCode::Enter);
            let screen = harness.draw();
            assert!(screen.contains("Esc back"), "{screen}");
            send(&mut harness, footer_key(entry));
            let screen = harness.draw();
            match footer_key(entry) {
                KeyCode::Char('d') => assert!(screen.contains("▾ Details"), "{screen}"), // debris-exempt: the open mark is drawn
                KeyCode::Esc => assert_eq!(state_of(&mut harness).pane(), PopupPane::List),
                key => panic!("no test presses {key:?}"),
            }
        }
    }

    /// Each key a downloaded file's pane footer names, once the pane has the
    /// keys.
    #[test]
    fn every_key_the_downloaded_footer_names_does_what_it_says() {
        for entry in DOWNLOADED_FOOTER {
            let mut harness = downloaded_on(120, 36, downloaded_view(), &notes());
            send(&mut harness, KeyCode::Enter);
            let screen = harness.draw();
            assert!(screen.contains("Esc back"), "{screen}");
            let command = send(&mut harness, footer_key(entry));
            let screen = harness.draw();
            match footer_key(entry) {
                KeyCode::Char('P') => assert!(matches!(command, Some(Command::RunPopup(_)))),
                KeyCode::Char('d') => assert!(screen.contains("▾ Details"), "{screen}"), // debris-exempt: the open mark is drawn
                KeyCode::Esc => assert_eq!(state_of(&mut harness).pane(), PopupPane::List),
                key => panic!("no test presses {key:?}"),
            }
        }
    }

    /// Every chord the pop-up rows of `?` name and every action key of the
    /// view, pressed with `leaf` highlighted; `enter_runs` says whether
    /// Enter there runs a core.
    fn every_help_key_works(views: usize, leaf: &RowKey, table: &[ActionSpec], enter_runs: bool) {
        let chords: Vec<&str> = KEY_HELP
            .iter()
            .filter(|row| row.context == HelpContext::Popups)
            .flat_map(|row| row.keys.split(" / "))
            .flat_map(|keys| match keys {
                "v/1-9" => vec!["v", "1-9"],
                keys => vec![keys],
            })
            .chain(table.iter().map(|spec| spec.key))
            .collect();
        fn send(harness: &mut Harness, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
            let command = harness.app.handle_key(KeyEvent::new(code, modifiers));
            harness.draw();
            command
        }
        for chord in chords {
            let mut harness = files_on(120, 36, downloaded_view(), views, leaf);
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
                match table.first() {
                    Some(_) => {
                        assert_eq!(harness.app.top_popup(), None, "{chord}");
                        assert!(
                            harness.app.composer_text().starts_with(PURGE),
                            "{chord}: {}",
                            harness.app.composer_text()
                        );
                    }
                    None => {
                        assert!(command.is_none(), "{chord}");
                        assert!(harness.app.top_popup().is_some(), "{chord}");
                    }
                }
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
                "Tab" => assert_eq!(state.tab, Tab::Me, "{chord}"),
                "Shift+Tab" => assert_eq!(state.tab, Tab::Contacts, "{chord}"),
                "Enter" => {
                    assert_eq!(runs, enter_runs, "{chord}");
                    assert_eq!(state.pane(), PopupPane::Detail, "{chord}");
                }
                "Space" => assert_eq!(state.menu, !table.is_empty(), "{chord}"),
                "/" => assert_eq!(state.pane(), PopupPane::Filter, "{chord}"),
                "r" => {
                    assert!(command.is_none(), "{chord}");
                    assert_eq!(state.pane(), PopupPane::List, "{chord}");
                    assert_eq!(highlighted.as_ref(), Some(leaf), "{chord}");
                }
                "P" => assert!(runs, "{chord}"),
                "v" => assert_eq!(state.tab, [Tab::Downloaded, Tab::Shares][views], "{chord}"),
                "1-9" => assert_eq!(state.tab, Tab::Shares, "{chord}"),
                key => panic!("nothing checks what {key} does"),
            }
        }
    }

    #[test]
    fn every_key_the_key_help_lists_works_on_their_files() {
        every_help_key_works(0, &session("ephemeris"), actions(), true);
    }

    #[test]
    fn every_key_the_key_help_lists_works_on_downloaded() {
        every_help_key_works(1, &notes(), downloaded_actions(), false);
    }

    #[test]
    fn p_runs_the_purge_core_without_a_dialog_of_the_frames() {
        let mut state = loaded(downloaded_view());
        for _ in 0..3 {
            state.on_key(PopupKey::Tab, &CX);
        }
        state.on_key(PopupKey::Act('v'), &CX);
        select(&mut state, &notes());
        assert!(matches!(
            state.on_key(PopupKey::Act('P'), &CX),
            PopupOutcome::Run(PopupJob::Core(_))
        ));
        assert!(state.modal.is_none());
    }
}
