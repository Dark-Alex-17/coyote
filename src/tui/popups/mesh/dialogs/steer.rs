//! The steering dialogs: the form that lets every session of a person steer
//! the working model, and the choice that keeps one session out of steering.

use super::super::State;
use super::super::actions::{ActionSpec, Target};
use super::super::tabs::contacts::who;
use super::super::tree::{RowKey, printable};
use super::super::view::{Person, SessionId};
use super::{Answer, Body, DialogSpec, FormEdits, Modal, Next, OpenModal};
use crate::config::AppState;
use crate::repl::mesh::{
    Ask, Confirmation, Consent, MESH_OFF, model_steering_hint_text, steering_exclude_core,
    steering_exclude_this_session, steering_grant_confirm, steering_grant_core,
};
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::detail::{Banner, BannerKind};
use crate::tui::popups::kit::dialog::{Dialog, DialogOption};
use crate::tui::popups::kit::form::{Field, FormDialog, FormState, Value};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::{CoreJob, PopupJob, TypedJob, core_job};
use crate::tui::popups::{PopupCx, PopupKey, PopupOutcome};
use crossterm::event::{KeyCode, KeyModifiers};

pub(super) static GRANT: DialogSpec = DialogSpec {
    actions,
    on_answer: on_grant,
};

pub(super) static KEEP_OUT: DialogSpec = DialogSpec {
    actions,
    on_answer: on_keep_out,
};

pub(super) static GRANT_EDITS: FormEdits = FormEdits {
    key: grant_key,
    changed: rebuild_grant,
};

const GRANT_HINTS: HintLadder = &[
    &[
        "Tab next field",
        "Enter grant",
        "c command to composer",
        "Esc cancel",
    ],
    &["Enter grant", "c command to composer", "Esc cancel"],
];
const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys
const KEEP_OUT_HINTS: HintLadder = &[
    &[
        CHOOSE,
        "Enter keep out",
        "c command to composer",
        "Esc cancel",
    ],
    &["Enter keep out", "c command to composer", "Esc cancel"],
];
/// The columns the grant box takes on a 120-column screen, kept as its
/// share of any other: room for the warning's long user ID and the field's
/// note at its right.
const GRANT_SHARE: u16 = 84;
const NOTE_INDENT: u16 = 2;
const KEEP_OUT_SHARE: u16 = 80;
/// The keep-out title, the session's name then its person's in the slots.
const KEEP_OUT_TITLE: &str = "Keep {} ({}) out of steering";
const AT_MOST: &str = "At most";
/// The grant form's hidden field holding the user ID it grants steering to.
const USER: &str = "User";
/// The grant form's hidden field holding how its command line names them.
const WHO: &str = "Who";
const NO_LIMIT: &str = "0 = no limit";
const STEERING_SWITCH: &str = "Me ▸ Steering"; // debris-exempt: the glyph is drawn
const SAME_AS: &str = "Same as ";
const GRANT_LINE: &str = ".mesh steering grant user";
const MAX_PER_HOUR: &str = "--max-per-hour";
const EXCLUDE_LINE: &str = ".mesh steering exclude session";
const THIS_SESSION_FLAG: &str = "--this-session";
const NOT_A_PERSON: &str = "Steering is granted to a person: choose one in the list.";
/// The keep-out choice's options, in order.
const EVERYWHERE: usize = 0;
const THIS_SESSION: usize = 1;

fn actions() -> &'static [ActionSpec] {
    &[]
}

impl State {
    /// Opens the grant form on the highlighted person with the core's
    /// question and warning, read with the app the view was loaded from, or
    /// shows on the status line why steering cannot be granted to them.
    #[cfg_attr(not(test), expect(dead_code, reason = "TASK-1896: Contacts opens it"))]
    pub(in crate::tui::popups::mesh) fn open_steer_grant(&mut self, cx: &PopupCx) {
        let key = self.selected_key();
        let Some(data) = &self.view else {
            return;
        };
        let opened = match data.app.as_deref() {
            Some(app) => grant_form(&data.target(key.as_ref()), app),
            None => Err(MESH_OFF.to_string()),
        };
        match opened {
            Ok(open) => self.show_modal(open, cx),
            Err(reason) => self.show_status(Some(Banner {
                kind: BannerKind::Error,
                paragraphs: vec![reason],
            })),
        }
    }
}

fn person<'a>(target: &Target<'a>) -> Option<&'a Person> {
    let Some(RowKey::User { id, .. }) = target.key else {
        return None;
    };
    target.view.people.iter().find(|person| person.id == *id)
}

/// The form `.mesh steering grant user` stands for on the highlighted
/// person, under the question and warning its confirmation asks with.
fn grant_form(target: &Target<'_>, app: &AppState) -> Result<OpenModal, String> {
    let person = person(target).ok_or(NOT_A_PERSON)?;
    let identity = person.id.as_str();
    let named = who(target.view, person);
    let Ask { confirm, question } = grant_ask(app, identity, None)?;
    let default = app.config.mesh.steering.max_per_hour;
    let at_most = Field::text(AT_MOST, "")
        .placeholder(&format!("{default} per hour (your default)"))
        .aside(NO_LIMIT);
    let note = format!(
        "Your model only takes steers in a session where steering is on ({STEERING_SWITCH}). \
         Keeping one of {}'s sessions out refuses just that one.",
        printable(&person.name)
    );
    let state = FormState::new(vec![
        Field::hidden(USER, identity),
        Field::hidden(WHO, &named),
        at_most,
        Field::note(&note).indent(NOTE_INDENT),
    ])
    .fit_well_labels()
    .submit_on_enter();
    let mut form = FormDialog::new(question, "", state, GRANT_HINTS)
        .width_share(GRANT_SHARE)
        .above_centre();
    show_grant(&mut form, &confirm.text().plain(), &named, None);
    Ok(granting(Box::new(form)))
}

fn granting(form: Box<FormDialog>) -> OpenModal {
    OpenModal {
        kind: Modal::SteerGrant,
        body: Body::Form(form),
        on_yes: None,
        row: None,
    }
}

/// What `steering_grant_confirm` asks before a grant to `identity` of
/// `max_per_hour`, or why it asks nothing: its refusal, or what it settled.
fn grant_ask(app: &AppState, identity: &str, max_per_hour: Option<u32>) -> Result<Ask, String> {
    let store = app.mesh.get().ok_or(MESH_OFF)?.trust();
    match steering_grant_confirm(app, &store, identity, None, max_per_hour) {
        Ok(Confirmation::Needed(ask)) => Ok(ask),
        Ok(Confirmation::Settled(lines)) => Err(lines
            .iter()
            .map(|line| line.plain())
            .collect::<Vec<_>>()
            .join(" ")),
        Err(error) => Err(error.to_string()),
    }
}

/// The warning and the command line of a grant of `max_per_hour` to the
/// person the line names `named`, which Enter makes.
fn show_grant(form: &mut FormDialog, warning: &str, named: &str, max_per_hour: Option<u32>) {
    form.set_warning(vec![warning.to_string()]);
    form.set_accent_note(SAME_AS, grant_line(named, max_per_hour));
}

fn grant_line(named: &str, max_per_hour: Option<u32>) -> String {
    let line = match max_per_hour {
        Some(bound) => format!("{GRANT_LINE} {named} {MAX_PER_HOUR} {bound}"),
        None => format!("{GRANT_LINE} {named}"),
    };
    command_line(&line)
}

/// The bound the field holds: `None` while it is blank, for the config's
/// default; `Err` says why the text is not one, as the REPL reads the flag.
fn bound(text: &str) -> Result<Option<u32>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse()
        .map(Some)
        .map_err(|_| format!("'{text}' is not a whole number from 0 up; 0 is no limit."))
}

fn hidden(form: &FormDialog, field: &str) -> Option<String> {
    match form.state.value(field) {
        Some(Value::Text(text)) => Some(text),
        _ => None,
    }
}

/// `c` sends the grant's command line to the composer while the field holds
/// a bound or nothing; a letter is never a bound, so once the field holds
/// something else `c` is typed into it like any other letter.
fn grant_key(form: &FormDialog, key: PopupKey) -> Option<PopupOutcome> {
    let c = match key {
        PopupKey::Act(c) => c == 'c',
        PopupKey::Text(event) => {
            event.code == KeyCode::Char('c') && event.modifiers == KeyModifiers::NONE
        }
        _ => false,
    };
    if !c {
        return None;
    }
    let max_per_hour = bound(&form.state.text(AT_MOST)).ok()?;
    let named = hidden(form, WHO)?;
    Some(PopupOutcome::ToComposer(grant_line(&named, max_per_hour)))
}

/// Shows the warning and the command line of the grant the field now
/// names, or under a field that names none, why, keeping the last ones.
fn rebuild_grant(form: &mut FormDialog, app: &AppState) {
    let (Some(identity), Some(named)) = (hidden(form, USER), hidden(form, WHO)) else {
        return;
    };
    let asked = bound(&form.state.text(AT_MOST)).and_then(|max_per_hour| {
        grant_ask(app, &identity, max_per_hour).map(|ask| (ask, max_per_hour))
    });
    match asked {
        Ok((Ask { confirm, .. }, max_per_hour)) => {
            show_grant(form, &confirm.text().plain(), &named, max_per_hour);
        }
        Err(reason) => form.state.set_error(AT_MOST, Some(reason)),
    }
}

/// Enter is the yes to the warning: it grants the bound the field holds, to
/// the person the form opened on, as `.mesh steering grant` does once
/// answered yes.
fn on_grant(answer: Answer, target: &Target<'_>, _aside: Option<Box<OpenModal>>) -> Next {
    let Answer::Submitted(mut form) = answer else {
        return Next::outcome(PopupOutcome::None);
    };
    let Some(identity) = hidden(&form, USER) else {
        return Next::outcome(PopupOutcome::None);
    };
    match bound(&form.state.text(AT_MOST)) {
        Ok(max_per_hour) => {
            let session = &target.view.steering.session;
            let hint = model_steering_hint_text(session.model_can_steer, &session.model);
            Next::outcome(PopupOutcome::Run(core_job(grant(
                identity,
                max_per_hour,
                hint,
            ))))
        }
        Err(reason) => {
            form.state.set_error(AT_MOST, Some(reason));
            Next::open(granting(form))
        }
    }
}

fn grant(identity: String, max_per_hour: Option<u32>, model_hint: Option<String>) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            steering_grant_core(&cx, &identity, max_per_hour, model_hint, Consent::Yes)
        })
    })
}

/// The ways to keep the highlighted session out of steering, each with the
/// command line it stands for under the options while it is highlighted.
/// The answers act on that session whatever is highlighted by then.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1896: Contacts opens it"))]
pub(in crate::tui::popups::mesh) fn keep_out(target: &Target<'_>) -> OpenModal {
    let found = match target.key {
        Some(RowKey::Session(id)) => target.view.session(id),
        _ => None,
    };
    let dialog = match found {
        Some((person, session)) => {
            let user = printable(&person.name);
            let name = printable(&session.name);
            let mut lead = String::new();
            if target.view.grant(person).is_some() {
                lead.push_str(&format!("{user} may steer you. "));
            }
            lead.push_str(&format!(
                "Proposals from {name} will come to you as ordinary questions, never to your model."
            ));
            let here = match &target.view.me.this {
                Some(this) => format!("this session only ({})", printable(&this.name)),
                None => "this session only".to_string(),
            };
            let option = |label: String| DialogOption {
                label,
                danger: false,
            };
            let options = vec![option("every session of yours".to_string()), option(here)];
            Dialog::new(KEEP_OUT_TITLE, vec![lead], options, KEEP_OUT_HINTS)
                .menu()
                .title_names(vec![name.clone(), user.clone()])
                .radio()
                .wrap_details()
                .width_share(KEEP_OUT_SHARE)
                .bold_span(name.clone())
                .detail(
                    EVERYWHERE,
                    format!("now and after a restart; kept if {user}'s grant is taken back"),
                )
                .detail(
                    THIS_SESSION,
                    format!(
                        "saved with this session; your other sessions still take {name}'s steers"
                    ),
                )
                .option_note(EVERYWHERE, SAME_AS, exclude_line(&session.id, false))
                .option_note(THIS_SESSION, SAME_AS, exclude_line(&session.id, true))
        }
        None => Dialog::new(
            Modal::KeepOut.title(),
            Vec::new(),
            Vec::new(),
            KEEP_OUT_HINTS,
        ),
    };
    OpenModal {
        kind: Modal::KeepOut,
        body: Body::Choice(dialog),
        on_yes: None,
        row: found.and(target.key.cloned()).map(Box::new),
    }
}

fn exclude_line(session: &SessionId, this_session: bool) -> String {
    let line = format!("{EXCLUDE_LINE} {}", session.short());
    if this_session {
        command_line(&format!("{line} {THIS_SESSION_FLAG}"))
    } else {
        command_line(&line)
    }
}

/// Enter keeps the session out as the highlighted option says, asking
/// nothing more, as `.mesh steering exclude session` asks nothing; `c` puts
/// the option's command line in the composer.
fn on_keep_out(answer: Answer, target: &Target<'_>, _aside: Option<Box<OpenModal>>) -> Next {
    let Some(RowKey::Session(id)) = target.key else {
        return Next::outcome(PopupOutcome::None);
    };
    let destination = id.as_str().to_string();
    let outcome = match answer {
        Answer::Chose(EVERYWHERE) => PopupOutcome::Run(core_job(exclude_everywhere(destination))),
        Answer::Chose(THIS_SESSION) => PopupOutcome::Run(PopupJob::Call(exclude_here(destination))),
        Answer::Command(index @ (EVERYWHERE | THIS_SESSION)) => {
            PopupOutcome::ToComposer(exclude_line(id, index == THIS_SESSION))
        }
        Answer::Chose(_)
        | Answer::Command(_)
        | Answer::Typed(_)
        | Answer::Submitted(_)
        | Answer::Picked(_)
        | Answer::Dismissed => PopupOutcome::None,
    };
    Next::outcome(outcome)
}

fn exclude_everywhere(destination: String) -> CoreJob {
    Box::new(move |cx| Box::pin(async move { steering_exclude_core(&cx, &destination) }))
}

/// The exclusion is saved with the session, which only the context can
/// rewrite.
fn exclude_here(destination: String) -> TypedJob {
    Box::new(move |ctx| {
        Box::pin(async move {
            let outcome = steering_exclude_this_session(ctx, &destination)?;
            Ok(outcome.text.render(ctx.command_prefix()))
        })
    })
}

#[cfg(test)]
mod tests {
    use super::super::super::Tab;
    use super::super::super::fixtures::{self, session_id, user_id};
    use super::super::super::test_support::{CX, open_on, press, select, state_of};
    use super::super::super::tests::hint_keys;
    use super::super::super::view::{MeshView, Standing, UserId};
    use super::*;
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::{KeyCode, KeyEvent};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::style::Modifier;

    const WIDTH: u16 = 120;
    const HEIGHT: u16 = 36;

    fn bea() -> RowKey {
        RowKey::User {
            standing: Standing::Trusted,
            id: user_id("Bea"),
        }
    }

    fn review() -> RowKey {
        RowKey::Session(session_id("review"))
    }

    /// Contacts on the steering fixture, the known and untrusted groups
    /// folded.
    fn on_contacts(width: u16, height: u16) -> Harness {
        on_contacts_over(width, height, fixtures::steer_view())
    }

    fn on_contacts_over(width: u16, height: u16, view: MeshView) -> Harness {
        let mut harness = open_on(width, height, view);
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Tab);
        harness.draw();
        let state = state_of(&mut harness);
        assert_eq!(state.tab, Tab::Contacts);
        for group in [Standing::Known, Standing::Untrusted] {
            state.folds.insert(RowKey::Group(group));
        }
        harness.draw();
        harness
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme whose
    /// tokens are all told apart.
    fn token_screen(harness: &mut Harness) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(WIDTH, HEIGHT)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    /// The text inside the box whose top border starts with `title`, row by
    /// row, from the blank by its left border to its right border.
    fn box_rows(screen: &str, title: &str) -> Vec<String> {
        let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
        let corner: Vec<char> = format!("┌ {title}").chars().collect(); // debris-exempt: the box's drawn corner
        let (top, left) = rows
            .iter()
            .enumerate()
            .find_map(|(at, row)| {
                let left = row.windows(corner.len()).position(|run| run == corner)?;
                Some((at, left))
            })
            .unwrap_or_else(|| panic!("no box titled {title} in {screen}"));
        let right = (left..rows[top].len())
            .find(|&at| rows[top][at] == '┐') // debris-exempt: the box's drawn corner
            .unwrap_or_else(|| panic!("the box titled {title} has no right corner"));
        rows[top + 1..]
            .iter()
            .take_while(|row| row[left] != '└') // debris-exempt: the box's drawn corner
            .map(|row| row[left + 1..right].iter().collect())
            .collect()
    }

    /// Whether every cell of the word that opens the first `needle` on a
    /// screen `size` columns by rows is bold.
    fn is_bold(harness: &mut Harness, size: (u16, u16), needle: &str) -> bool {
        let word = needle.split(' ').next().unwrap_or(needle);
        let screen = harness.draw();
        // Each printed row opens with a quote mark.
        let (x, y) = screen
            .lines()
            .zip(0u16..)
            .find_map(|(row, y)| {
                let at = row.find(needle)?;
                Some((u16::try_from(row[..at].chars().count()).unwrap() - 1, y))
            })
            .unwrap_or_else(|| panic!("no {needle} in {screen}"));
        let mut terminal = Terminal::new(TestBackend::new(size.0, size.1)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        let buf = terminal.backend().buffer();
        (x..x + u16::try_from(word.len()).unwrap())
            .all(|at| buf[(at, y)].modifier.contains(Modifier::BOLD))
    }

    /// The keep-out choice open on Maki's review session over Contacts.
    fn keeping_out() -> Harness {
        keeping_out_at(WIDTH, HEIGHT)
    }

    fn keeping_out_at(width: u16, height: u16) -> Harness {
        keeping_out_over(on_contacts(width, height), &review())
    }

    /// The keep-out choice open on the session `key` over `harness`.
    fn keeping_out_over(mut harness: Harness, key: &RowKey) -> Harness {
        let state = state_of(&mut harness);
        select(state, key);
        let key = state.selected_key();
        let open = keep_out(&state.view.as_ref().unwrap().target(key.as_ref()));
        state.show_modal(open, &CX);
        harness.draw();
        harness
    }

    fn modal_kind(harness: &mut Harness) -> Option<Modal> {
        state_of(harness).modal.as_ref().map(|open| open.kind)
    }

    /// The command line `c` sends on the keep-out option `index`.
    fn keep_out_line(index: usize) -> String {
        let mut harness = keeping_out();
        for _ in 0..index {
            press(&mut harness, KeyCode::Down);
        }
        match state_of(&mut harness).on_key(PopupKey::Act('c'), &CX) {
            PopupOutcome::ToComposer(line) => line,
            _ => panic!("c on option {index} sends nothing to the composer"),
        }
    }

    /// The job Enter runs on the keep-out option `index`.
    fn keep_out_job(index: usize) -> PopupJob {
        keep_out_job_over(keeping_out(), index)
    }

    fn keep_out_job_over(mut harness: Harness, index: usize) -> PopupJob {
        for _ in 0..index {
            press(&mut harness, KeyCode::Down);
        }
        let outcome = state_of(&mut harness).on_key(PopupKey::Enter, &CX);
        assert_eq!(modal_kind(&mut harness), None);
        match outcome {
            PopupOutcome::Run(job) => job,
            _ => panic!("Enter on option {index} runs nothing"),
        }
    }

    #[test]
    fn the_keep_out_choice_snapshot() {
        let mut harness = keeping_out();
        assert_eq!(modal_kind(&mut harness), Some(Modal::KeepOut));
        insta::assert_snapshot!("steer_keep_out_120x36", harness.draw());
        insta::assert_snapshot!("steer_keep_out_tokens_120x36", token_screen(&mut harness));
        assert!(is_bold(&mut harness, (WIDTH, HEIGHT), "review will"));
        assert!(!is_bold(&mut harness, (WIDTH, HEIGHT), "Proposals"));
    }

    #[test]
    fn each_keep_out_option_stands_for_its_command_line() {
        let line = ".mesh steering exclude session 5be0e913";
        assert_eq!(keep_out_line(EVERYWHERE), command_line(line));
        assert_eq!(
            keep_out_line(THIS_SESSION),
            command_line(&format!("{line} --this-session"))
        );
    }

    #[test]
    fn the_keep_out_choice_keeps_its_title_marked_options_line_and_keys_at_every_size() {
        let title = "Keep review (Maki) out of steering";
        for (width, height) in [(80, 24), (WIDTH, HEIGHT), (160, 48)] {
            let mut harness = keeping_out_at(width, height);
            let screen = harness.draw();
            for essential in [title, "Proposals from", "Enter keep out", "Esc cancel"] {
                assert!(screen.contains(essential), "{width}x{height}: {screen}");
            }
            let rows = box_rows(&screen, title);
            let shown = |text: &str| rows.iter().any(|row| row.contains(text));
            for marked in [
                "▸ ●  every session of yours".to_string(), // debris-exempt: the drawn radio marks
                "  ○  this session only (parser-fix)".to_string(), // debris-exempt: the drawn radio mark
                "Same as .mesh steering exclude session 5be0e913".to_string(),
            ] {
                assert!(shown(&marked), "{width}x{height}: {marked} in {rows:#?}");
            }
            assert!(is_bold(&mut harness, (width, height), "review will"));
            if (width, height) != (WIDTH, HEIGHT) {
                insta::assert_snapshot!(format!("steer_keep_out_{width}x{height}"), screen);
            }
        }
    }

    #[test]
    fn moving_to_this_session_only_moves_the_filled_mark_and_the_command_line() {
        let title = "Keep review (Maki) out of steering";
        let mut harness = keeping_out();
        press(&mut harness, KeyCode::Down);
        let screen = harness.draw();
        let rows = box_rows(&screen, title);
        for marked in [
            "  ○  every session of yours", // debris-exempt: the drawn radio mark
            "▸ ●  this session only (parser-fix)", // debris-exempt: the drawn radio marks
        ] {
            assert!(
                rows.iter().any(|row| row.contains(marked)),
                "{marked} in {rows:#?}"
            );
        }
        let same_as = rows
            .iter()
            .map(|row| row.trim())
            .find(|row| row.starts_with(SAME_AS))
            .unwrap_or_else(|| panic!("no Same as line in {rows:#?}"));
        assert_eq!(
            same_as,
            format!("{SAME_AS}{}", exclude_line(&session_id("review"), true))
        );
        assert!(same_as.ends_with(THIS_SESSION_FLAG), "{same_as}");
    }

    #[test]
    fn long_names_fill_the_keep_out_title_where_they_fit_and_leave_line_and_details_whole() {
        let session = "nightly-regression-sweep-on-staging";
        let user = "Maximiliana Okonkwo-Tanabe";
        let mut view = fixtures::steer_view();
        for person in &mut view.people {
            if person.id == user_id("Maki") {
                person.name = user.to_string();
            }
            for shown in &mut person.sessions {
                if shown.id == session_id("review") {
                    shown.name = session.to_string();
                }
            }
        }
        for (width, height, title) in [
            (
                80,
                24,
                "Keep nightly-regression-swee… (Maximiliana Okonkwo-Tan…) out of steering" // debris-exempt: the drawn cut mark
                    .to_string(),
            ),
            (160, 48, format!("Keep {session} ({user}) out of steering")),
        ] {
            let mut harness =
                keeping_out_over(on_contacts_over(width, height, view.clone()), &review());
            let screen = harness.draw();
            let rows = box_rows(&screen, &format!("{title} "));
            let joined = rows
                .iter()
                .map(|row| row.trim())
                .collect::<Vec<_>>()
                .join(" ");
            for whole in [
                format!("{SAME_AS}{}", exclude_line(&session_id("review"), false)),
                format!("now and after a restart; kept if {user}'s grant is taken back"),
                format!(
                    "saved with this session; your other sessions still take {session}'s steers"
                ),
            ] {
                assert!(
                    joined.contains(&whole),
                    "{whole} at {width}x{height} in {rows:#?}"
                );
            }
            assert!(!joined.contains('…'), "{rows:#?}"); // debris-exempt: the drawn cut mark
        }
    }

    #[test]
    fn keeping_out_everywhere_runs_a_core_and_this_session_only_a_call() {
        assert!(matches!(keep_out_job(EVERYWHERE), PopupJob::Core(_)));
        assert!(matches!(keep_out_job(THIS_SESSION), PopupJob::Call(_)));
    }

    #[test]
    fn every_key_the_keep_out_choice_names_does_what_it_says() {
        for key in hint_keys(KEEP_OUT_HINTS) {
            match key {
                k if k == CHOOSE.split(' ').next().unwrap() => {
                    let mut harness = keeping_out();
                    press(&mut harness, KeyCode::Down);
                    press(&mut harness, KeyCode::Up);
                    let outcome = state_of(&mut harness).on_key(PopupKey::Enter, &CX);
                    assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))));
                }
                "Enter" => assert!(matches!(keep_out_job(THIS_SESSION), PopupJob::Call(_))),
                "c" => assert!(keep_out_line(THIS_SESSION).ends_with(THIS_SESSION_FLAG)),
                "Esc" => {
                    let mut harness = keeping_out();
                    let outcome = state_of(&mut harness).on_key(PopupKey::Esc, &CX);
                    assert!(matches!(outcome, PopupOutcome::None));
                    assert_eq!(modal_kind(&mut harness), None);
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    #[test]
    fn without_a_running_mesh_no_grant_form_opens_and_the_status_line_says_why() {
        let mut harness = on_contacts(WIDTH, HEIGHT);
        let state = state_of(&mut harness);
        select(state, &bea());
        state.open_steer_grant(&CX);
        assert!(state.modal.is_none());
        let banner = state
            .banner
            .as_ref()
            .expect("the refusal is on the status line");
        assert_eq!(banner.kind, BannerKind::Error);
        assert_eq!(banner.paragraphs, [MESH_OFF]);
    }

    #[test]
    fn a_limit_is_blank_or_a_whole_number() {
        assert_eq!(bound(""), Ok(None));
        assert_eq!(bound(" "), Ok(None));
        assert_eq!(bound("0"), Ok(Some(0)));
        assert_eq!(bound("3"), Ok(Some(3)));
        for refused in ["abc", "-1", "1.5", "3x", "99999999999"] {
            assert!(bound(refused).is_err(), "{refused}");
        }
        assert!(!bound("abc").unwrap_err().contains('\n'));
        for refused in ["-1", "99999999999"] {
            assert_eq!(
                bound(refused),
                Err(format!(
                    "'{refused}' is not a whole number from 0 up; 0 is no limit."
                ))
            );
        }
    }

    #[test]
    fn the_grant_line_names_a_bound_only_once_one_is_typed() {
        let line = ".mesh steering grant user Bea";
        assert_eq!(grant_line("Bea", None), command_line(line));
        assert_eq!(
            grant_line("Bea", Some(3)),
            command_line(&format!("{line} --max-per-hour 3"))
        );
    }

    fn text_key(c: char) -> PopupKey {
        PopupKey::Text(KeyEvent::from(KeyCode::Char(c)))
    }

    /// The tests that read the trust list of a running node: the grant form
    /// opens only through the core's confirmation, and the keep-out jobs
    /// reach the cores. Test nodes run on unix only.
    #[cfg(unix)]
    mod live {
        use super::super::super::super::view::{
            Announced, PeerSighting, TempDir, announced, started_runtime,
        };
        use super::*;
        use crate::config::{AppConfig, RequestContext, Session, WorkingMode};
        use crate::prompt::ScriptedPrompter;
        use crate::repl::mesh::{CoreCx, block_user_core, people_name_core, trust_user_core};
        use crate::testing::TestConfigDirGuard;
        use crate::utils::create_abort_signal;
        use serial_test::serial;
        use std::collections::{BTreeMap, BTreeSet};
        use std::sync::Arc;
        use std::time::SystemTime;
        use tokio::task::JoinHandle;

        /// Bea's identity as the grant screen spells it in full; the
        /// fixtures give her another with the same short form.
        fn bea_id() -> UserId {
            UserId::new("c41d77a0e5b2f19c03d8a6e7f4b21c90")
        }

        fn bea_key() -> RowKey {
            RowKey::User {
                standing: Standing::Trusted,
                id: bea_id(),
            }
        }

        /// A running node, installed in an app, whose trust list knows Bea by
        /// name.
        struct Node {
            app: Arc<AppState>,
            relay: JoinHandle<()>,
            _session: Session,
            _tmp: TempDir,
        }

        impl Node {
            async fn start(tag: &str) -> Self {
                Self::start_with(tag, |_| {}).await
            }

            async fn start_with(tag: &str, tweak: impl FnOnce(&mut AppConfig)) -> Self {
                let started = started_runtime(tag).await;
                let app = AppState::test_with(tweak);
                app.mesh.install(started.runtime.clone()).unwrap();
                let bea = bea_id();
                let abort = create_abort_signal();
                let prompter = ScriptedPrompter::refusing();
                let cx = CoreCx {
                    app: &app,
                    abort: &abort,
                    prompter: &prompter,
                };
                trust_user_core(&cx, bea.as_str(), Consent::Yes)
                    .await
                    .unwrap();
                people_name_core(&cx, bea.as_str(), Some("Bea"))
                    .await
                    .unwrap();
                Self {
                    app,
                    relay: started.relay_handle,
                    _session: started.session,
                    _tmp: started.tmp,
                }
            }

            async fn block_bea(&self) {
                let abort = create_abort_signal();
                let prompter = ScriptedPrompter::refusing();
                let cx = CoreCx {
                    app: &self.app,
                    abort: &abort,
                    prompter: &prompter,
                };
                block_user_core(&cx, bea_id().as_str(), None, Consent::Yes)
                    .await
                    .unwrap();
            }

            /// Contacts on Bea, the area holding this node's app.
            fn on_bea(&self) -> Harness {
                self.on_bea_at(WIDTH, HEIGHT)
            }

            fn on_bea_at(&self, width: u16, height: u16) -> Harness {
                let mut view = fixtures::steer_view();
                for person in &mut view.people {
                    if person.id == user_id("Bea") {
                        person.id = bea_id();
                    }
                }
                let mut harness = on_contacts_over(width, height, view);
                let state = state_of(&mut harness);
                select(state, &bea_key());
                state.view.as_mut().unwrap().app = Some(Arc::clone(&self.app));
                harness
            }

            /// The grant form open on Bea.
            fn granting(&self) -> Harness {
                self.granting_at(WIDTH, HEIGHT)
            }

            fn granting_at(&self, width: u16, height: u16) -> Harness {
                let mut harness = self.on_bea_at(width, height);
                state_of(&mut harness).open_steer_grant(&CX);
                assert_eq!(modal_kind(&mut harness), Some(Modal::SteerGrant));
                harness.draw();
                harness
            }

            /// What the core's confirmation warns of before a grant to Bea of
            /// `max_per_hour`, its words one space apart.
            fn warning(&self, max_per_hour: Option<u32>) -> String {
                let ask = grant_ask(&self.app, bea_id().as_str(), max_per_hour).unwrap();
                spaced(&ask.confirm.text().plain())
            }

            async fn run(&self, job: PopupJob) -> anyhow::Result<String> {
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

        fn spaced(text: &str) -> String {
            text.split_whitespace().collect::<Vec<_>>().join(" ")
        }

        /// The warning lines the screen shows, without their marks, one space
        /// apart.
        fn warning_shown(screen: &str) -> String {
            const MARKED: &str = "│ ! "; // debris-exempt: the box's drawn border
            let lines: Vec<&str> = screen
                .lines()
                .filter_map(|row| {
                    let rest = &row[row.find(MARKED)? + MARKED.len()..];
                    Some(&rest[..rest.find('│').unwrap_or(rest.len())]) // debris-exempt: the box's drawn border
                })
                .collect();
            spaced(&lines.join(" "))
        }

        /// The accent note from "Same as" on, its wrapped rows joined.
        fn accent_shown(screen: &str) -> String {
            const SIDE: char = '│'; // debris-exempt: the box's drawn border
            const LEAD: &str = "Same as ";
            let rows: Vec<Vec<char>> = screen.lines().map(|row| row.chars().collect()).collect();
            let lead: Vec<char> = LEAD.chars().collect();
            let Some((first, column)) = rows.iter().enumerate().find_map(|(at, row)| {
                let column = row.windows(lead.len()).position(|run| run == lead)?;
                Some((at, column))
            }) else {
                return String::new();
            };
            let parts: Vec<String> = rows[first..]
                .iter()
                .map(|row| {
                    let rest: String = row.iter().skip(column).collect();
                    let inside = &rest[..rest.find(SIDE).unwrap_or(rest.len())];
                    inside.trim().to_string()
                })
                .take_while(|part| !part.is_empty() && !part.contains('─')) // debris-exempt: the box's drawn border
                .collect();
            spaced(&parts.join(" "))
        }

        fn type_into(harness: &mut Harness, text: &str) {
            for c in text.chars() {
                press(harness, KeyCode::Char(c));
            }
        }

        fn erase(harness: &mut Harness, count: usize) {
            for _ in 0..count {
                press(harness, KeyCode::Backspace);
            }
        }

        fn typed(harness: &mut Harness) -> String {
            match state_of(harness).modal.as_ref().map(|open| &open.body) {
                Some(Body::Form(form)) => form.state.text(AT_MOST),
                _ => panic!("the grant form is not open"),
            }
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_grant_form_over_contacts_snapshot() {
            let _guard = TestConfigDirGuard::new("steer-grant-screen");
            let node = Node::start("steer-grant-screen").await;
            let mut harness = node.granting();
            let screen = harness.draw();
            let question = grant_ask(&node.app, bea_id().as_str(), None)
                .unwrap()
                .question;
            assert!(screen.contains(&format!("┌ {question} ")), "{screen}"); // debris-exempt: the box's drawn corner
            assert_eq!(warning_shown(&screen), node.warning(None));
            insta::assert_snapshot!("steer_grant_120x36", screen);
            insta::assert_snapshot!("steer_grant_tokens_120x36", token_screen(&mut harness));
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_grant_form_keeps_its_question_warning_field_and_keys_at_every_size() {
            let _guard = TestConfigDirGuard::new("steer-grant-sizes");
            let node = Node::start("steer-grant-sizes").await;
            let question = grant_ask(&node.app, bea_id().as_str(), None)
                .unwrap()
                .question;
            for (width, height) in [(80, 24), (WIDTH, HEIGHT), (160, 48)] {
                let screen = node.granting_at(width, height).draw();
                assert!(screen.contains(&question), "{width}x{height}: {screen}");
                assert_eq!(warning_shown(&screen), node.warning(None), "{screen}");
                for essential in ["Enter grant", "Esc cancel"] {
                    assert!(screen.contains(essential), "{width}x{height}: {screen}");
                }
                let rows = box_rows(&screen, &question);
                let warned = rows.iter().take_while(|row| row.starts_with(" ! ")).count();
                assert!(warned > 0, "{width}x{height}: {rows:#?}");
                let after = rows[warned].trim();
                assert!(
                    after.is_empty() || after.starts_with(AT_MOST),
                    "{width}x{height}: {rows:#?}"
                );
                let field = rows
                    .iter()
                    .find(|row| row.trim_start().starts_with(AT_MOST))
                    .unwrap_or_else(|| panic!("{width}x{height}: no field in {rows:#?}"));
                assert!(
                    field.trim_end().ends_with(NO_LIMIT),
                    "{width}x{height}: {rows:#?}"
                );
                let line = grant_line(bea_id().as_str(), None);
                assert_eq!(
                    accent_shown(&screen),
                    format!("Same as {line}"),
                    "{width}x{height}: {screen}"
                );
                if (width, height) != (WIDTH, HEIGHT) {
                    insta::assert_snapshot!(format!("steer_grant_{width}x{height}"), screen);
                }
            }
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_limit_field_refuses_what_is_no_bound_and_enter_grants_the_bound_warned_of() {
            let _guard = TestConfigDirGuard::new("steer-grant-limit");
            let node = Node::start("steer-grant-limit").await;
            let mut harness = node.granting();
            let default = node.warning(None);

            type_into(&mut harness, "abc");
            let screen = harness.draw();
            let refusal: String = bound("abc").unwrap_err().chars().take(20).collect();
            assert!(screen.contains(&refusal), "{screen}");
            assert_eq!(warning_shown(&screen), default);
            let outcome = state_of(&mut harness).on_key(PopupKey::Enter, &CX);
            assert!(matches!(outcome, PopupOutcome::None));
            assert_eq!(modal_kind(&mut harness), Some(Modal::SteerGrant));

            erase(&mut harness, 3);
            let screen = harness.draw();
            assert!(!screen.contains(&refusal), "{screen}");
            assert_eq!(warning_shown(&screen), default);

            type_into(&mut harness, "0");
            let screen = harness.draw();
            assert!(!screen.contains(&refusal), "{screen}");
            assert_eq!(warning_shown(&screen), node.warning(Some(0)));

            erase(&mut harness, 1);
            type_into(&mut harness, "3");
            let screen = harness.draw();
            assert!(warning_shown(&screen).contains("3 per hour"), "{screen}");
            assert_eq!(warning_shown(&screen), node.warning(Some(3)));
            // "Bea" is all hex digits, which the REPL reads as an ID prefix, so
            // the line names her by her whole hash.
            let line = grant_line(bea_id().as_str(), Some(3));
            assert_eq!(accent_shown(&screen), format!("Same as {line}"), "{screen}");
            let outcome = state_of(&mut harness).on_key(text_key('c'), &CX);
            assert!(matches!(outcome, PopupOutcome::ToComposer(sent) if sent == line));

            let outcome = state_of(&mut harness).on_key(PopupKey::Enter, &CX);
            assert_eq!(modal_kind(&mut harness), None);
            let PopupOutcome::Run(job) = outcome else {
                panic!("Enter grants nothing");
            };
            assert!(matches!(job, PopupJob::Core(_)));
            node.run(job).await.unwrap();
            let granted = node
                .app
                .mesh
                .get()
                .unwrap()
                .trust()
                .steering_grant(bea_id().as_str())
                .expect("Bea holds the grant");
            assert_eq!(granted.max_per_hour, Some(3));
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn the_default_bound_the_form_offers_is_the_configs() {
            let _guard = TestConfigDirGuard::new("steer-grant-config");
            let node = Node::start_with("steer-grant-config", |config| {
                config.mesh.steering.max_per_hour = 4;
            })
            .await;
            let screen = node.granting().draw();
            let default = "4 per hour (your default)";
            let field = screen
                .lines()
                .find(|row| row.contains(AT_MOST))
                .unwrap_or_else(|| panic!("no field in {screen}"));
            assert!(field.contains(default), "{field}");
            assert!(warning_shown(&screen).contains(default), "{screen}");
            assert_eq!(warning_shown(&screen), node.warning(None));
            node.stop().await;
        }

        /// The text the grant Enter makes returns, on a view whose model can
        /// steer or not.
        async fn granted_text(node: &Node, model_can_steer: bool) -> String {
            let mut harness = node.granting();
            let session = &mut state_of(&mut harness)
                .view
                .as_mut()
                .unwrap()
                .view
                .steering
                .session;
            session.model_can_steer = model_can_steer;
            session.model = "openai:gpt-3.5-turbo".to_string();
            let PopupOutcome::Run(job) = state_of(&mut harness).on_key(PopupKey::Enter, &CX) else {
                panic!("Enter grants nothing");
            };
            node.run(job).await.unwrap()
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_grant_says_when_the_views_model_cannot_steer_and_only_then() {
            let _guard = TestConfigDirGuard::new("steer-grant-hint");
            let node = Node::start("steer-grant-hint").await;
            let hint = model_steering_hint_text(false, "openai:gpt-3.5-turbo").unwrap();
            let text = granted_text(&node, false).await;
            assert!(text.contains(&format!("({hint})")), "{text}");
            let text = granted_text(&node, true).await;
            assert!(!text.contains("steering-capable"), "{text}");
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn every_key_the_grant_form_names_does_what_it_says() {
            let _guard = TestConfigDirGuard::new("steer-grant-keys");
            let node = Node::start("steer-grant-keys").await;
            for key in hint_keys(GRANT_HINTS) {
                let mut harness = node.granting();
                match key {
                    "Tab" => {
                        press(&mut harness, KeyCode::Tab);
                        type_into(&mut harness, "4");
                        assert_eq!(typed(&mut harness), "4");
                    }
                    "Enter" => {
                        let outcome = state_of(&mut harness).on_key(PopupKey::Enter, &CX);
                        assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))));
                        assert_eq!(modal_kind(&mut harness), None);
                    }
                    "c" => {
                        press(&mut harness, KeyCode::Char('c'));
                        let line = grant_line(bea_id().as_str(), None);
                        assert_eq!(harness.app.composer_text(), line);
                    }
                    "Esc" => {
                        let outcome = state_of(&mut harness).on_key(PopupKey::Esc, &CX);
                        assert!(matches!(outcome, PopupOutcome::None));
                        assert_eq!(modal_kind(&mut harness), None);
                    }
                    key => panic!("no test presses {key}"),
                }
            }
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_person_who_cannot_be_granted_steering_gets_the_cores_refusal_and_no_form() {
            let _guard = TestConfigDirGuard::new("steer-grant-blocked");
            let node = Node::start("steer-grant-blocked").await;
            node.block_bea().await;
            let mut harness = node.on_bea();
            let state = state_of(&mut harness);
            state.open_steer_grant(&CX);
            assert!(state.modal.is_none());
            let banner = state
                .banner
                .as_ref()
                .expect("the refusal is on the status line");
            assert_eq!(banner.kind, BannerKind::Error);
            let Err(refusal) = grant_ask(&node.app, bea_id().as_str(), None) else {
                panic!("the core asks about a grant to a blocked person");
            };
            assert_eq!(banner.paragraphs, [refusal]);
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn each_way_of_keeping_out_reaches_its_core_with_the_session() {
            let _guard = TestConfigDirGuard::new("steer-keep-out");
            let node = Node::start("steer-keep-out").await;
            let destination = session_id("review");
            for index in [EVERYWHERE, THIS_SESSION] {
                let Err(error) = node.run(keep_out_job(index)).await else {
                    panic!("a session of no user the trust list knows was kept out");
                };
                let error = error.to_string();
                assert!(error.contains(destination.as_str()), "{index}: {error}");
            }
            node.stop().await;
        }

        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn each_way_of_keeping_out_a_known_session_changes_only_its_own_list() {
            let _guard = TestConfigDirGuard::new("steer-keep-out-known");
            let node = Node::start("steer-keep-out-known").await;
            let Announced {
                destination_hash,
                identity_hash,
                name_hash,
            } = announced("steer-keep-out-known");
            let runtime = node.app.mesh.get().unwrap();
            runtime.peers().observe(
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
                app: &node.app,
                abort: &abort,
                prompter: &prompter,
            };
            trust_user_core(&cx, &identity_hash, Consent::Yes)
                .await
                .unwrap();
            let session = SessionId::new(&destination_hash);
            let job = |index| {
                let mut view = fixtures::steer_view();
                for shown in view
                    .people
                    .iter_mut()
                    .flat_map(|person| &mut person.sessions)
                {
                    if shown.id == session_id("review") {
                        shown.id = session.clone();
                    }
                }
                let harness = on_contacts_over(WIDTH, HEIGHT, view);
                let key = RowKey::Session(session.clone());
                keep_out_job_over(keeping_out_over(harness, &key), index)
            };
            let trust = runtime.trust();

            let PopupJob::Call(here) = job(THIS_SESSION) else {
                panic!("this session only runs no call");
            };
            let mut ctx = RequestContext::new(Arc::clone(&node.app), WorkingMode::Repl);
            ctx.session = Some(Session::default());
            here(&mut ctx).await.unwrap();
            assert_eq!(
                ctx.session_exclusions(),
                BTreeSet::from([destination_hash.clone()])
            );
            assert!(!trust.is_excluded(&identity_hash, &destination_hash));
            assert!(trust.steering_records().exclusions.is_empty());

            node.run(job(EVERYWHERE)).await.unwrap();
            assert!(trust.is_excluded(&identity_hash, &destination_hash));
            assert_eq!(
                trust.steering_records().exclusions,
                BTreeMap::from([(
                    identity_hash.clone(),
                    BTreeSet::from([destination_hash.clone()])
                )])
            );
            node.stop().await;
        }
    }
}
