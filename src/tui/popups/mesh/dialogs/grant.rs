//! The dialog that answers a session's request for files: a grant once for
//! a while or always through a share list, or a refusal.

use super::super::actions::{ActionSpec, Target};
use super::super::tree::{RowKey, printable};
use super::super::view::{MeshView, RequestKey, RequestKind, SessionId, WriteScope};
use super::{Answer, Body, DialogSpec, Modal, Next, OpenModal};
use crate::repl::mesh::{
    Consent, FilesGrantArgs, FilesRefuseArgs, GRANT_FOR_MAX, grant_core, parse_duration_text,
    refuse_core,
};
use crate::tui::popups::PopupOutcome;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::dialog::{Dialog, DialogOption};
use crate::tui::popups::kit::form::{Field, FormDialog, FormState, Value};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::{CoreJob, core_job};
use std::time::Duration;

pub(super) static SPEC: DialogSpec = DialogSpec { actions, on_answer };

const CHOOSE: &str = "↑↓ choose"; // debris-exempt: the arrows are the keys
const HINTS: HintLadder = &[
    &[
        CHOOSE,
        "Enter select",
        "c command to composer",
        "Esc cancel",
    ],
    &["Enter select", "c command to composer", "Esc cancel"],
];
const FORM_HINTS: HintLadder = &[&["Ctrl+S grant", "Esc cancel"]];
/// Room for each option's label and the flags at its right end.
const WIDTH: u16 = 80;
const LENGTH: &str = "Length";
const SAME_AS: &str = "Same as ";
pub(in crate::tui::popups::mesh) const GRANT_LINE: &str = ".mesh files grant";
pub(in crate::tui::popups::mesh) const REFUSE_LINE: &str = ".mesh files refuse";
const MINUTE: u64 = 60;
const HOUR: u64 = 60 * MINUTE;
const DAY: u64 = 24 * HOUR;

/// The share list an always grant writes its allow rules to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShareList {
    Workspace,
    Global,
}

/// One way the dialog answers the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    /// A one-off grant lasting `ttl`, which `--for <flag>` spells.
    Once {
        ttl: Duration,
        flag: &'static str,
    },
    /// A one-off grant for a length the user types.
    OtherLength,
    /// An allow rule per path, standing until taken back.
    Always(ShareList),
    Refuse,
}

/// The options in the order the dialog lists them.
const CHOICES: [(&str, Choice); 7] = [
    (
        "Once, for 30 minutes",
        Choice::Once {
            ttl: Duration::from_secs(30 * MINUTE),
            flag: "30m",
        },
    ),
    (
        "Once, for 2 hours",
        Choice::Once {
            ttl: Duration::from_secs(2 * HOUR),
            flag: "2h",
        },
    ),
    (
        "Once, for 1 day",
        Choice::Once {
            ttl: Duration::from_secs(DAY),
            flag: "1d",
        },
    ),
    ("Once, for another length…", Choice::OtherLength), // debris-exempt: the ellipsis is drawn
    (
        "Always, in this workspace's share list",
        Choice::Always(ShareList::Workspace),
    ),
    (
        "Always, in your global share list",
        Choice::Always(ShareList::Global),
    ),
    ("Refuse", Choice::Refuse),
];

impl Choice {
    /// The flags the choice adds to the request's grant line; `None` for
    /// the refusal, which has a line of its own.
    fn flags(self) -> Option<String> {
        match self {
            Choice::Once { flag, .. } => Some(format!("--for {flag}")),
            Choice::OtherLength => Some(format!("--for <up to {}>", longest())),
            Choice::Always(ShareList::Workspace) => Some("--standing --workspace".to_string()),
            Choice::Always(ShareList::Global) => Some("--standing --global".to_string()),
            Choice::Refuse => None,
        }
    }

    /// The command line the choice stands for on the request `id`, as typed.
    fn line(self, id: &str) -> String {
        match self.flags() {
            Some(flags) => command_line(&format!("{GRANT_LINE} {id} {flags}")),
            None => command_line(&format!("{REFUSE_LINE} {id}")),
        }
    }

    /// What the option's row shows at its right end: its flags, or the
    /// refusal's whole line.
    fn aside(self, id: &str) -> String {
        self.flags().unwrap_or_else(|| self.line(id))
    }
}

/// The access request a row stands for, by the id the inbound store files
/// it under, which `grant_core` and `refuse_core` take.
pub(in crate::tui::popups::mesh) struct FileRequest<'a> {
    pub(in crate::tui::popups::mesh) id: &'a str,
    pub(in crate::tui::popups::mesh) from: &'a SessionId,
    pub(in crate::tui::popups::mesh) paths: &'a [String],
    pub(in crate::tui::popups::mesh) reason: &'a str,
}

/// The highlighted row's request for files, if it is one.
pub(in crate::tui::popups::mesh) fn file_request<'a>(
    target: &Target<'a>,
) -> Option<FileRequest<'a>> {
    let Some(RowKey::Request(key @ RequestKey::Inbound(id))) = target.key else {
        return None;
    };
    let request = target.view.request(key)?;
    let RequestKind::Files { paths, reason } = &request.kind else {
        return None;
    };
    Some(FileRequest {
        id: id.as_str(),
        from: &request.from,
        paths,
        reason,
    })
}

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

/// The ways to answer the highlighted request for files, each with the
/// flags it adds and, under the options, the command line of the one
/// highlighted.
pub(crate) fn open(target: &Target<'_>) -> OpenModal {
    let dialog = match file_request(target) {
        Some(request) => choices(target.view, &request),
        None => Dialog::new(Modal::Grant.title(), Vec::new(), Vec::new(), HINTS),
    };
    OpenModal {
        kind: Modal::Grant,
        body: Body::Choice(dialog),
        on_yes: None,
    }
}

fn choices(view: &MeshView, request: &FileRequest<'_>) -> Dialog {
    let (session, user) = names(view, request.from);
    let paths: Vec<String> = request.paths.iter().map(|path| printable(path)).collect();
    let count = match paths.len() {
        1 => "1 path".to_string(),
        n => format!("{n} paths"),
    };
    let lead = format!(
        "{session} ({user}) asks for {count}: {}. It's all or nothing: to give fewer, \
         refuse and let {user} ask again.",
        paths.join(", ")
    );
    let options = CHOICES
        .iter()
        .map(|(label, choice)| DialogOption {
            label: label.to_string(),
            danger: *choice == Choice::Refuse,
        })
        .collect();
    let mut dialog = Dialog::new(title(&user), vec![lead], options, HINTS)
        .menu()
        .plain_frame()
        .width(WIDTH);
    for (index, (_, choice)) in CHOICES.iter().enumerate() {
        dialog = dialog.aside(index, choice.aside(request.id)).option_note(
            index,
            SAME_AS,
            choice.line(request.id),
        );
    }
    dialog
}

fn title(user: &str) -> String {
    format!("Grant {user}'s request?")
}

/// The session's name and its user's, or its short address for both when
/// the view lists no person for it.
fn names(view: &MeshView, from: &SessionId) -> (String, String) {
    match view.session(from) {
        Some((person, session)) => (printable(&session.name), printable(&person.name)),
        None => (printable(from.short()), printable(from.short())),
    }
}

fn on_answer(answer: Answer, target: &Target<'_>, _aside: Option<Box<OpenModal>>) -> Next {
    let Some(request) = file_request(target) else {
        return Next::outcome(PopupOutcome::None);
    };
    let chosen = |index: usize| CHOICES.get(index).map(|&(_, choice)| choice);
    match answer {
        Answer::Chose(index) => match chosen(index) {
            Some(Choice::OtherLength) => Next::open(length_form(target.view, &request)),
            Some(choice) => job(request.id, choice).map_or_else(
                || Next::outcome(PopupOutcome::None),
                |core| Next::outcome(PopupOutcome::Run(core_job(core))),
            ),
            None => Next::outcome(PopupOutcome::None),
        },
        Answer::Command(index) => {
            Next::outcome(chosen(index).map_or(PopupOutcome::None, |choice| {
                PopupOutcome::ToComposer(choice.line(request.id))
            }))
        }
        Answer::Submitted(form) => submitted(form, request.id),
        Answer::Typed(_) | Answer::Picked(_) | Answer::Dismissed => {
            Next::outcome(PopupOutcome::None)
        }
    }
}

/// The core `choice` runs on the request `id`: a grant as the choice spells
/// it, or the refusal; none for a length still to be typed.
fn job(id: &str, choice: Choice) -> Option<CoreJob> {
    match choice {
        Choice::Refuse => Some(refuse(id.to_string())),
        choice => grant_args(id, choice).map(grant),
    }
}

/// What `.mesh files grant` would be given for `choice` on the request `id`.
fn grant_args(id: &str, choice: Choice) -> Option<FilesGrantArgs> {
    let (standing, scope, ttl) = match choice {
        Choice::Once { ttl, .. } => (false, WriteScope::Auto, Some(ttl)),
        Choice::Always(ShareList::Workspace) => (true, WriteScope::Workspace, None),
        Choice::Always(ShareList::Global) => (true, WriteScope::Global, None),
        Choice::OtherLength | Choice::Refuse => return None,
    };
    Some(FilesGrantArgs {
        id: id.to_string(),
        standing,
        scope,
        ttl,
    })
}

/// The choice itself is the consent, as `.mesh files grant` asks nothing.
fn grant(args: FilesGrantArgs) -> CoreJob {
    Box::new(move |cx| Box::pin(async move { grant_core(&cx, args, Consent::Yes).await }))
}

/// The choice itself is the consent, as `.mesh files refuse` asks nothing.
pub(in crate::tui::popups::mesh) fn refuse(id: String) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move { refuse_core(&cx, FilesRefuseArgs { id }, Consent::Yes).await })
    })
}

/// The form that takes the length of a one-off grant.
fn length_form(view: &MeshView, request: &FileRequest<'_>) -> OpenModal {
    let (_, user) = names(view, request.from);
    let length = Field::text(LENGTH, "")
        .required()
        .placeholder("such as 90m, 12h or 3d");
    let form = FormDialog::new(
        title(&user),
        format!("once, for up to {}", longest()),
        FormState::new(vec![length]),
        FORM_HINTS,
    );
    lengthening(Box::new(form))
}

fn lengthening(form: Box<FormDialog>) -> OpenModal {
    OpenModal {
        kind: Modal::Grant,
        body: Body::Form(form),
        on_yes: None,
    }
}

/// Grants once for the length the form holds, or keeps the form open
/// saying why that length will not do.
fn submitted(mut form: Box<FormDialog>, id: &str) -> Next {
    let typed = match form.state.value(LENGTH) {
        Some(Value::Text(text)) => text,
        _ => String::new(),
    };
    match length_grant_args(id, typed.trim()) {
        Ok(args) => Next::outcome(PopupOutcome::Run(core_job(grant(args)))),
        Err(error) => {
            form.state.set_error(LENGTH, Some(error));
            Next::open(lengthening(form))
        }
    }
}

/// What `.mesh files grant <id> --for <text>` would be given.
fn length_grant_args(id: &str, text: &str) -> Result<FilesGrantArgs, String> {
    length(text).map(|ttl| FilesGrantArgs {
        id: id.to_string(),
        standing: false,
        scope: WriteScope::Auto,
        ttl: Some(ttl),
    })
}

/// The length `text` names as `.mesh files grant --for` reads one.
fn length(text: &str) -> Result<Duration, String> {
    let ttl = parse_duration_text(text).map_err(|error| error.to_string())?;
    if ttl > GRANT_FOR_MAX {
        return Err(format!(
            "A one-off grant lasts at most {}; choose Always for longer.",
            longest()
        ));
    }
    Ok(ttl)
}

/// `GRANT_FOR_MAX` as a length is typed.
fn longest() -> String {
    format!("{}d", GRANT_FOR_MAX.as_secs() / DAY)
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{CX, loaded, select};
    use super::super::super::view::MessageId;
    use super::super::super::{State, Tab, fixtures};
    use super::*;
    use crate::tui::popups::PopupKey;
    use crate::tui::popups::run::PopupJob;
    use crate::tui::theme::Theme;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn file_ask() -> RowKey {
        RowKey::Request(RequestKey::Inbound(MessageId::new("fr")))
    }

    /// The grant dialog open over the fixture's file request.
    fn granting() -> State {
        let mut state = loaded(fixtures::view());
        state.on_key(PopupKey::Tab, &CX);
        assert_eq!(state.tab, Tab::Requests);
        select(&mut state, &file_ask());
        state.on_key(PopupKey::Enter, &CX);
        assert_eq!(
            state.modal.as_ref().map(|open| open.kind),
            Some(Modal::Grant)
        );
        state
    }

    fn ran_a_core(outcome: &PopupOutcome) -> bool {
        matches!(outcome, PopupOutcome::Run(PopupJob::Core(_)))
    }

    fn type_into(state: &mut State, text: &str) {
        for c in text.chars() {
            state.on_key(PopupKey::Text(KeyEvent::from(KeyCode::Char(c))), &CX);
        }
    }

    fn submit(state: &mut State) -> PopupOutcome {
        let save = KeyEvent::new(KeyCode::Char('s'), KeyModifiers::CONTROL);
        state.on_key(PopupKey::Text(save), &CX)
    }

    fn in_form(state: &State) -> bool {
        state
            .modal
            .as_ref()
            .is_some_and(|open| matches!(open.body, Body::Form(_)))
    }

    fn screen(state: &State) -> String {
        let mut terminal = Terminal::new(TestBackend::new(120, 36)).unwrap();
        terminal
            .draw(|frame| state.render(frame, frame.area(), &Theme::fallback(true)))
            .unwrap();
        terminal.backend().to_string()
    }

    #[test]
    fn each_grant_option_gives_the_grant_its_flags_say() {
        let thirty_minutes = Some(Duration::from_secs(30 * 60));
        let two_hours = Some(Duration::from_secs(2 * 3_600));
        let one_day = Some(Duration::from_secs(24 * 3_600));
        let expected = [
            Some((false, WriteScope::Auto, thirty_minutes)),
            Some((false, WriteScope::Auto, two_hours)),
            Some((false, WriteScope::Auto, one_day)),
            None,
            Some((true, WriteScope::Workspace, None)),
            Some((true, WriteScope::Global, None)),
            None,
        ];
        for ((_, choice), expected) in CHOICES.iter().zip(expected) {
            let args = grant_args("fr", *choice);
            assert!(args.as_ref().is_none_or(|args| args.id == "fr"));
            let got = args.map(|args| (args.standing, args.scope, args.ttl));
            assert_eq!(got, expected, "{choice:?}");
        }
    }

    #[test]
    fn each_option_stands_for_its_command_line() {
        let lines: Vec<String> = CHOICES
            .iter()
            .map(|(_, choice)| choice.line("fr"))
            .collect();
        let expected = [
            ".mesh files grant fr --for 30m",
            ".mesh files grant fr --for 2h",
            ".mesh files grant fr --for 1d",
            ".mesh files grant fr --for <up to 30d>",
            ".mesh files grant fr --standing --workspace",
            ".mesh files grant fr --standing --global",
            ".mesh files refuse fr",
        ]
        .map(command_line);
        assert_eq!(lines, expected);
        for (_, choice) in CHOICES {
            if let Choice::Once { ttl, flag } = choice {
                assert_eq!(length(flag), Ok(ttl), "{flag}");
            }
        }
    }

    #[test]
    fn c_sends_the_highlighted_options_line_to_the_composer() {
        for (index, (_, choice)) in CHOICES.iter().enumerate() {
            let mut state = granting();
            for _ in 0..index {
                state.on_key(PopupKey::Down, &CX);
            }
            let PopupOutcome::ToComposer(line) = state.on_key(PopupKey::Act('c'), &CX) else {
                panic!("c on option {index} sends nothing to the composer");
            };
            assert_eq!(line, choice.line("fr"));
        }
    }

    #[test]
    fn each_option_but_another_length_runs_its_core_at_once() {
        for digit in '1'..='7' {
            let mut state = granting();
            let outcome = state.on_key(PopupKey::Act(digit), &CX);
            if digit == '4' {
                assert!(!ran_a_core(&outcome), "{digit}");
                assert!(in_form(&state), "{digit} opens no form");
            } else {
                assert!(ran_a_core(&outcome), "{digit} runs nothing");
                assert!(state.modal.is_none(), "{digit}");
            }
        }
    }

    #[test]
    fn the_length_form_refuses_what_the_repl_refuses_and_grants_what_it_takes() {
        let mut state = granting();
        state.on_key(PopupKey::Act('4'), &CX);
        for bad in ["31d", "0m", "12", "5s", "5x"] {
            type_into(&mut state, bad);
            assert!(!ran_a_core(&submit(&mut state)), "{bad}");
            assert!(in_form(&state), "{bad} closed the form");
            let error = length(bad).unwrap_err();
            let shown: String = error.chars().take(20).collect();
            assert!(screen(&state).contains(&shown), "{bad} is not refused");
            for _ in bad.chars() {
                let back = KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE);
                state.on_key(PopupKey::Text(back), &CX);
            }
        }
        type_into(&mut state, "30d");
        assert!(ran_a_core(&submit(&mut state)));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_length_the_repl_parser_refuses_is_refused_with_its_words() {
        for bad in ["0m", "5s", "5x", "", "12"] {
            let repl = parse_duration_text(bad).unwrap_err().to_string();
            assert_eq!(length(bad), Err(repl), "{bad:?}");
        }
        assert!(parse_duration_text("31d").is_ok());
        assert!(length("31d").is_err());
    }

    #[test]
    fn a_typed_length_grants_once_for_that_long() {
        let args = length_grant_args("fr", "90m").unwrap();
        assert_eq!(args.id, "fr");
        assert!(!args.standing);
        assert_eq!(args.scope, WriteScope::Auto);
        assert_eq!(args.ttl, Some(Duration::from_secs(90 * 60)));

        let mut state = granting();
        state.on_key(PopupKey::Act('4'), &CX);
        type_into(&mut state, "90m");
        assert!(ran_a_core(&submit(&mut state)));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_length_is_a_whole_count_of_minutes_hours_or_days_up_to_the_cap() {
        for (text, secs) in [("90m", 90 * 60), ("12h", 12 * 3_600), ("30d", 30 * 86_400)] {
            assert_eq!(length(text), Ok(Duration::from_secs(secs)), "{text}");
        }
        for text in [
            "",
            "m",
            "0d",
            "-1h",
            "1.5h",
            "2w",
            "31d",
            "721h",
            "43201m",
            "9999999999999999999d",
        ] {
            assert!(length(text).is_err(), "{text}");
        }
    }

    #[test]
    fn the_dialog_names_who_asks_and_every_path() {
        let view = fixtures::view();
        let key = file_ask();
        let target = Target {
            key: Some(&key),
            view: &view,
            now: fixtures::now(),
        };
        let request = file_request(&target).expect("the fixture asks for files");
        assert_eq!(request.id, "fr");
        let Body::Choice(dialog) = open(&target).body else {
            panic!("the grant dialog offers no choice");
        };
        assert_eq!(dialog.highlighted(), 0);
        let drawn = format!("{dialog:?}");
        for path in request.paths {
            assert!(drawn.contains(path.as_str()), "{path} in {drawn}");
        }
        assert!(drawn.contains("laptop") && drawn.contains("Bea"), "{drawn}");
    }
}
