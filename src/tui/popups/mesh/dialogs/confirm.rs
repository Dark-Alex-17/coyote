//! The dialog that asks before an action that cannot be undone runs.

use super::super::actions::ActionSpec;
use super::super::{CANCEL, DIALOG_HINTS};
use super::{Answer, Body, DialogSpec, Modal, OpenModal, no_answer};
use crate::prompt::{PromptAction, PromptAnswer, PromptRequest};
use crate::tui::popups::PopupOutcome;
use crate::tui::popups::kit::dialog::{Dialog, DialogOption, TypedConfirm};
use crate::tui::popups::kit::frame::HintLadder;
use std::sync::mpsc;

pub(super) static SPEC: DialogSpec = DialogSpec {
    actions,
    on_answer: no_answer,
};

const TYPED_HINTS: HintLadder = &[&["Enter confirm (when it matches)", "Esc cancel"]];
const PREVIEW_HEADING: &str = "Preview";
/// Where `yes_or_cancel` puts Cancel.
const CANCEL_INDEX: usize = 1;

pub(crate) fn actions() -> &'static [ActionSpec] {
    &[]
}

/// Asks yes or no before `on_yes`, showing the command line the action
/// stands for, if it has one. It opens on Cancel.
pub(crate) fn open(command: Option<String>, on_yes: PopupOutcome) -> OpenModal {
    let kind = Modal::Confirm;
    OpenModal {
        kind,
        body: Body::Choice(
            Dialog::new(
                kind.title(),
                command.into_iter().collect(),
                yes_or_cancel(kind),
                DIALOG_HINTS,
            )
            .selected(CANCEL_INDEX),
        ),
        on_yes: Some(on_yes),
        row: None,
    }
}

/// The dangerous yes, at the index `Ask::answer` reads as a yes, then Cancel.
fn yes_or_cancel(kind: Modal) -> Vec<DialogOption> {
    vec![
        DialogOption {
            label: kind.title().to_string(),
            danger: true,
        },
        DialogOption {
            label: CANCEL.to_string(),
            danger: false,
        },
    ]
}

/// The dialog a core's confirmation asks with, and how its closing answers
/// the core. A yes or no is a choice opening on Cancel, and a preview when
/// its one closed option is a token; an input whose one accepted answer is
/// a token is the token to type. `command` is the line of the action the
/// core runs, which the typed dialog names as doing the same. Any other
/// question is left to the generic asker.
pub(crate) fn ask(req: &PromptRequest, command: Option<&str>) -> Option<(OpenModal, Ask)> {
    let kind = Modal::Confirm;
    let lines = lines(req);
    let choice = |dialog: Dialog| OpenModal {
        kind,
        body: Body::Choice(dialog.selected(CANCEL_INDEX)),
        on_yes: None,
        row: None,
    };
    let token = match req.options.as_slice() {
        [token] if req.closed && !token.trim().is_empty() => Some(token),
        _ => None,
    };
    match (req.action, req.options.is_empty(), token) {
        (PromptAction::Confirm, true, _) => Some((
            choice(Dialog::new(
                kind.title(),
                lines,
                yes_or_cancel(kind),
                DIALOG_HINTS,
            )),
            Ask::YesNo,
        )),
        (PromptAction::Confirm, false, Some(_)) => {
            let dialog = Dialog::new(kind.title(), Vec::new(), yes_or_cancel(kind), DIALOG_HINTS)
                .preview(PREVIEW_HEADING, lines);
            Some((choice(dialog), Ask::YesNo))
        }
        (PromptAction::Input, false, Some(token)) => {
            let mut confirm = TypedConfirm::new(kind.title(), Vec::new(), token, TYPED_HINTS)
                .preview(PREVIEW_HEADING, lines);
            if let Some(command) = command {
                confirm = confirm.note(format!("Same as {command}"));
            }
            let open = OpenModal {
                kind,
                body: Body::Typed(Box::new(confirm)),
                on_yes: None,
                row: None,
            };
            Some((open, Ask::Typed))
        }
        _ => None,
    }
}

/// The question's lines and then its help's, each kept as asked: the cores
/// indent list items and part sections with blank lines.
fn lines(req: &PromptRequest) -> Vec<String> {
    req.question
        .split('\n')
        .chain(req.help.iter().flat_map(|help| help.split('\n')))
        .map(str::to_string)
        .collect()
}

/// What a core's confirmation answers for each way its dialog closes.
pub(crate) enum Ask {
    /// A yes or no, a preview's included.
    YesNo,
    Typed,
}

impl Ask {
    fn answer(&self, answer: &Answer) -> PromptAnswer {
        match (self, answer) {
            (Ask::YesNo, Answer::Chose(0)) => PromptAnswer::Confirmed(true),
            (Ask::YesNo, Answer::Chose(_)) => PromptAnswer::Confirmed(false),
            (Ask::Typed, Answer::Typed(token)) => PromptAnswer::Text(token.clone()),
            _ => PromptAnswer::Cancelled,
        }
    }
}

/// A core's confirmation open over the area and where its answer goes.
pub(crate) struct Asked {
    ask: Ask,
    reply: mpsc::Sender<PromptAnswer>,
}

impl Asked {
    pub(crate) fn new(ask: Ask, reply: mpsc::Sender<PromptAnswer>) -> Self {
        Self { ask, reply }
    }

    pub(crate) fn answer(self, answer: &Answer) {
        // An asker that gave up has nothing left to tell.
        let _ = self.reply.send(self.ask.answer(answer));
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::actions::ActionSpec;
    use super::super::super::test_support::{
        CX, draw_state, loaded, open_on, press, select, state_of,
    };
    use super::super::super::tests::hint_keys;
    use super::super::super::tree::RowKey;
    use super::super::super::view::Standing;
    use super::super::super::{DIALOG_HINTS, State, fixtures};
    use super::super::Body;
    use super::TYPED_HINTS;
    use crate::config::MeshConfig;
    use crate::events::Origin;
    use crate::prompt::{PromptAction, PromptAnswer, PromptRequest};
    use crate::repl::mesh::{Confirm, CoreOutcome, off_confirm, on_confirm};
    use crate::tui::keys::OverlayKind;
    use crate::tui::popups::kit::actions::command_line;
    use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::KeyCode;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::mpsc;

    const TOKEN: &str = "forget-3f9a1c2e";
    const FORGET_LINE: &str = ".mesh access forget user maki";
    /// What forgetting a contact asks: a header, the indented things it
    /// erases, a blank and the line that confirms it.
    const FORGET_TEXT: &str = "Forgetting Maki (3f9a1c2e) erases:\n  \
        trust: every session of Maki (seen: ephemeris, review)\n  \
        knocks: 2 requests to be trusted\n\
        \n\
        Nothing changed. To erase it all, run: \
        .mesh access forget user maki --confirm forget-3f9a1c2e";

    static FORGETS: ActionSpec = ActionSpec {
        verb: None,
        key: "f",
        label: "forget",
        applies: |_, _| Ok(()),
        command: |_| Some(FORGET_LINE.to_string()),
        opens: None,
        job: |_| {
            Some(Box::new(|_| {
                Box::pin(async {
                    Ok(CoreOutcome {
                        text: "Done.".into(),
                        warnings: Vec::new(),
                    })
                })
            }))
        },
        danger: true,
        core_confirms: true,
        call: |_| None,
    };

    fn typed(token: &str) -> Confirm {
        Confirm::Typed {
            token: token.to_string(),
            text: FORGET_TEXT.into(),
        }
    }

    fn preview(token: &str) -> Confirm {
        Confirm::Preview {
            token: token.to_string(),
            text: "2 rules match\n  .env\n  secrets/*".into(),
        }
    }

    /// A yes or no whose text reads nothing from the machine it runs on.
    fn yes_no() -> Confirm {
        off_confirm()
    }

    fn ask(
        state: &mut State,
        req: PromptRequest,
    ) -> Result<mpsc::Receiver<PromptAnswer>, Box<PromptRequest>> {
        let (reply, answers) = mpsc::channel();
        match state.take_question(Box::new(req), reply) {
            Ok(()) => Ok(answers),
            Err((req, _)) => Err(req),
        }
    }

    fn asked(state: &mut State, confirm: &Confirm) -> mpsc::Receiver<PromptAnswer> {
        ask(state, confirm.prompt_request()).unwrap_or_else(|req| panic!("not taken: {req:?}"))
    }

    fn keys(state: &mut State, keys: &[PopupKey]) -> PopupOutcome {
        let mut outcome = PopupOutcome::None;
        for key in keys {
            outcome = state.on_key(*key, &CX);
        }
        outcome
    }

    fn type_text(state: &mut State, text: &str) {
        for c in text.chars() {
            state.on_key(PopupKey::Act(c), &CX);
        }
    }

    /// The area with `confirm` asked over it, drawn, taking keys as the
    /// screen hands them on.
    fn asked_on_screen(confirm: &Confirm) -> (Harness, mpsc::Receiver<PromptAnswer>) {
        let mut harness = open_on(120, 36, fixtures::view());
        let answers = asked(state_of(&mut harness), confirm);
        harness.draw();
        (harness, answers)
    }

    fn press_text(harness: &mut Harness, text: &str) {
        for c in text.chars() {
            press(harness, KeyCode::Char(c));
        }
    }

    #[test]
    fn every_key_the_choice_dialogs_name_does_what_it_says() {
        for confirm in [yes_no(), preview(TOKEN)] {
            for key in hint_keys(DIALOG_HINTS) {
                match key {
                    "Enter" => {
                        let (mut harness, answers) = asked_on_screen(&confirm);
                        press(&mut harness, KeyCode::Enter);
                        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Confirmed(false)));
                        assert!(state_of(&mut harness).modal.is_none());
                        let (mut harness, answers) = asked_on_screen(&confirm);
                        press(&mut harness, KeyCode::Up);
                        press(&mut harness, KeyCode::Enter);
                        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Confirmed(true)));
                    }
                    "Esc" => {
                        let (mut harness, answers) = asked_on_screen(&confirm);
                        press(&mut harness, KeyCode::Esc);
                        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Cancelled));
                        assert!(state_of(&mut harness).modal.is_none());
                    }
                    key => panic!("no test presses {key}"),
                }
            }
        }
    }

    #[test]
    fn up_and_down_move_the_choice_between_yes_and_cancel() {
        for confirm in [yes_no(), preview(TOKEN)] {
            let (mut harness, answers) = asked_on_screen(&confirm);
            press(&mut harness, KeyCode::Up);
            press(&mut harness, KeyCode::Down);
            press(&mut harness, KeyCode::Enter);
            assert_eq!(answers.try_recv(), Ok(PromptAnswer::Confirmed(false)));
        }
    }

    #[test]
    fn every_key_the_typed_dialog_names_does_what_it_says() {
        for key in hint_keys(TYPED_HINTS) {
            let (mut harness, answers) = asked_on_screen(&typed(TOKEN));
            match key {
                "Enter" => {
                    press_text(&mut harness, &TOKEN[..10]);
                    press(&mut harness, KeyCode::Enter);
                    assert!(answers.try_recv().is_err());
                    assert!(state_of(&mut harness).modal.is_some());
                    press_text(&mut harness, &TOKEN[10..]);
                    press(&mut harness, KeyCode::Enter);
                    assert_eq!(
                        answers.try_recv(),
                        Ok(PromptAnswer::Text(TOKEN.to_string()))
                    );
                    assert!(state_of(&mut harness).modal.is_none());
                }
                "Esc" => {
                    press(&mut harness, KeyCode::Esc);
                    assert_eq!(answers.try_recv(), Ok(PromptAnswer::Cancelled));
                    assert!(state_of(&mut harness).modal.is_none());
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// Every letter, the ones the area would take as keys included, is
    /// typed into the field, and Backspace takes the last one back.
    #[test]
    fn the_typed_field_takes_every_letter_and_backspace() {
        let token = "revoke-9ajq0k1e";
        let (mut harness, answers) = asked_on_screen(&typed(token));
        press_text(&mut harness, "jkq?");
        for _ in 0..4 {
            press(&mut harness, KeyCode::Backspace);
        }
        press_text(&mut harness, token);
        press(&mut harness, KeyCode::Char('x'));
        press(&mut harness, KeyCode::Backspace);
        assert!(harness.app.top_popup().is_some());
        assert!(!matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Help)
        ));
        press(&mut harness, KeyCode::Enter);
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text(token.to_string()))
        );
    }

    /// A choice dialog does not name `?`; pressing it opens the key help
    /// over the dialog, which stays open with nothing answered.
    #[test]
    fn question_mark_over_a_choice_dialog_opens_the_help_and_answers_nothing() {
        assert!(!hint_keys(DIALOG_HINTS).contains(&"?"));
        assert!(!hint_keys(TYPED_HINTS).contains(&"?"));
        for confirm in [yes_no(), preview(TOKEN)] {
            let (mut harness, answers) = asked_on_screen(&confirm);
            press(&mut harness, KeyCode::Char('?'));
            assert!(matches!(
                harness.app.overlay_kind(),
                Some(OverlayKind::Help)
            ));
            assert!(answers.try_recv().is_err());
            press(&mut harness, KeyCode::Char('?'));
            assert!(answers.try_recv().is_err());
            assert!(state_of(&mut harness).modal.is_some());
        }
    }

    #[test]
    fn a_typed_confirmation_answers_the_token_once_it_matches_and_esc_cancels() {
        let mut state = loaded(fixtures::view());
        let answers = asked(&mut state, &typed(TOKEN));
        assert!(matches!(
            state.modal.as_ref().map(|open| &open.body),
            Some(Body::Typed(_))
        ));
        type_text(&mut state, &TOKEN[..10]);
        draw_state(&state);
        assert!(matches!(
            keys(&mut state, &[PopupKey::Enter]),
            PopupOutcome::None
        ));
        assert!(answers.try_recv().is_err());
        assert!(state.modal.is_some());
        type_text(&mut state, &TOKEN[10..]);
        assert!(matches!(
            keys(&mut state, &[PopupKey::Enter]),
            PopupOutcome::None
        ));
        assert_eq!(
            answers.try_recv(),
            Ok(PromptAnswer::Text(TOKEN.to_string()))
        );
        assert!(state.modal.is_none());

        let answers = asked(&mut state, &typed(TOKEN));
        keys(&mut state, &[PopupKey::Esc]);
        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Cancelled));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_preview_opens_on_cancel_and_answers_yes_no_or_cancelled() {
        for (presses, expected) in [
            (vec![PopupKey::Enter], PromptAnswer::Confirmed(false)),
            (
                vec![PopupKey::Up, PopupKey::Enter],
                PromptAnswer::Confirmed(true),
            ),
            (vec![PopupKey::Esc], PromptAnswer::Cancelled),
        ] {
            let mut state = loaded(fixtures::view());
            let answers = asked(&mut state, &preview(TOKEN));
            assert!(matches!(
                state.modal.as_ref().map(|open| &open.body),
                Some(Body::Choice(_))
            ));
            assert!(matches!(keys(&mut state, &presses), PopupOutcome::None));
            assert_eq!(answers.try_recv(), Ok(expected));
            assert!(state.modal.is_none());
        }
    }

    #[test]
    fn a_yes_or_no_opens_on_cancel_and_answers_yes_no_or_cancelled() {
        for (presses, expected) in [
            (vec![PopupKey::Enter], PromptAnswer::Confirmed(false)),
            (
                vec![PopupKey::Up, PopupKey::Enter],
                PromptAnswer::Confirmed(true),
            ),
            (vec![PopupKey::Esc], PromptAnswer::Cancelled),
        ] {
            let mut state = loaded(fixtures::view());
            let answers = asked(&mut state, &yes_no());
            assert!(matches!(keys(&mut state, &presses), PopupOutcome::None));
            assert_eq!(answers.try_recv(), Ok(expected));
            assert!(state.modal.is_none());
        }
    }

    #[test]
    fn a_blank_token_is_never_asked_over_the_area() {
        for confirm in [typed(""), typed("  "), preview(""), preview(" ")] {
            let mut state = loaded(fixtures::view());
            assert!(ask(&mut state, confirm.prompt_request()).is_err());
            assert!(state.modal.is_none());
            assert!(state.asked.is_none());
        }
    }

    #[test]
    fn other_questions_and_a_second_one_are_handed_back() {
        let plain = |action| PromptRequest::new(action, "Name?".to_string(), Origin::detached());
        let two_tokens = PromptRequest {
            options: vec![TOKEN.to_string(), "other".to_string()],
            closed: true,
            ..plain(PromptAction::Input)
        };
        let open_token = PromptRequest {
            options: vec![TOKEN.to_string()],
            ..plain(PromptAction::Input)
        };
        let select = PromptRequest {
            options: vec![TOKEN.to_string()],
            closed: true,
            ..plain(PromptAction::Select)
        };
        for req in [
            plain(PromptAction::Input),
            plain(PromptAction::Password),
            plain(PromptAction::Checkbox),
            select,
            two_tokens,
            open_token,
        ] {
            let mut state = loaded(fixtures::view());
            assert!(ask(&mut state, req).is_err());
            assert!(state.modal.is_none());
        }

        let mut state = loaded(fixtures::view());
        let _answers = asked(&mut state, &yes_no());
        assert!(ask(&mut state, typed(TOKEN).prompt_request()).is_err());
        assert!(matches!(
            state.modal.as_ref().map(|open| &open.body),
            Some(Body::Choice(_))
        ));

        let mut state = loaded(fixtures::off());
        assert!(ask(&mut state, yes_no().prompt_request()).is_err());
    }

    #[test]
    fn a_closed_dialog_tells_an_asker_that_left_nothing() {
        let mut state = loaded(fixtures::view());
        drop(asked(&mut state, &typed(TOKEN)));
        keys(&mut state, &[PopupKey::Esc]);
        assert!(state.modal.is_none());
        assert!(state.asked.is_none());
    }

    #[test]
    fn each_line_of_the_question_keeps_its_own_row_and_indent() {
        let mut harness = open_on(120, 36, fixtures::view());
        let _answers = asked(state_of(&mut harness), &typed(TOKEN));
        let screen = harness.draw();
        let rows: Vec<&str> = screen.lines().collect();
        let source: Vec<&str> = FORGET_TEXT.split('\n').collect();
        let left_border = format!("│ {} ", source[0]);
        let (first, column) = rows
            .iter()
            .enumerate()
            .find_map(|(at, row)| {
                row.find(&left_border)
                    .map(|byte| (at, row[..byte].chars().count()))
            })
            .unwrap_or_else(|| panic!("no row starts the question:\n{screen}"));
        for (offset, line) in source.iter().enumerate().take(source.len() - 1) {
            let inside: String = rows[first + offset]
                .chars()
                .skip(column + 1)
                .take_while(|c| *c != '│')
                .collect();
            assert_eq!(inside.trim_end(), format!(" {line}").trim_end(), "{screen}");
        }
        let last = rows[first + source.len() - 1];
        assert!(last.contains("│ Nothing changed."), "{screen}");
    }

    #[test]
    fn the_yes_or_no_shows_the_question_a_core_asks() {
        let confirm = on_confirm(&MeshConfig::default());
        let question = confirm.prompt_request().question;
        let mut harness = open_on(120, 36, fixtures::view());
        let _answers = asked(state_of(&mut harness), &confirm);
        let screen = harness.draw();
        let words: Vec<&str> = question.split_whitespace().take(4).collect();
        assert!(screen.contains(&words.join(" ")), "{screen}");
    }

    #[test]
    fn the_typed_dialog_names_the_line_of_the_action_the_frame_started() {
        let note = format!("Same as {}", command_line(FORGET_LINE));
        let mut harness = open_on(120, 36, fixtures::view());
        let _answers = asked(state_of(&mut harness), &typed(TOKEN));
        assert!(!harness.draw().contains("Same as"));
        press(&mut harness, KeyCode::Esc);

        let state = state_of(&mut harness);
        assert!(matches!(state.run(&FORGETS, &CX), PopupOutcome::Run(_)));
        assert!(state.modal.is_none());
        let _answers = asked(state, &typed(TOKEN));
        let screen = harness.draw();
        assert!(screen.contains(&note), "{screen}");
    }

    #[test]
    fn the_line_of_the_action_is_named_by_one_question_and_not_after_its_result() {
        let mut harness = open_on(120, 36, fixtures::view());
        let state = state_of(&mut harness);
        assert!(matches!(state.run(&FORGETS, &CX), PopupOutcome::Run(_)));
        let _answers = asked(state, &typed(TOKEN));
        assert!(harness.draw().contains("Same as"));
        press(&mut harness, KeyCode::Esc);
        let _answers = asked(state_of(&mut harness), &typed(TOKEN));
        let screen = harness.draw();
        assert!(!screen.contains("Same as"), "{screen}");
        press(&mut harness, KeyCode::Esc);

        let state = state_of(&mut harness);
        assert!(matches!(state.run(&FORGETS, &CX), PopupOutcome::Run(_)));
        state.on_result(RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        });
        let _answers = asked(state, &typed(TOKEN));
        let screen = harness.draw();
        assert!(!screen.contains("Same as"), "{screen}");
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

    /// The area on the Contacts tab, Maki highlighted, with `confirm` asked
    /// over it by the core of an action the frame started, and `typed` in
    /// its field, if it has one.
    fn asked_over_contacts(
        width: u16,
        height: u16,
        confirm: &Confirm,
        typed: &str,
    ) -> (Harness, mpsc::Receiver<PromptAnswer>) {
        let view = fixtures::view_with(|view| {
            view.pinned = vec![fixtures::session_id("ephemeris")];
        });
        let mut harness = open_on(width, height, view);
        press(&mut harness, KeyCode::Tab);
        press(&mut harness, KeyCode::Tab);
        let state = state_of(&mut harness);
        let maki = RowKey::User {
            standing: Standing::Trusted,
            id: fixtures::user_id("Maki"),
        };
        select(state, &maki);
        assert!(matches!(state.run(&FORGETS, &CX), PopupOutcome::Run(_)));
        let answers = asked(state, confirm);
        for c in typed.chars() {
            press(&mut harness, KeyCode::Char(c));
        }
        (harness, answers)
    }

    #[test]
    fn the_confirmations_over_the_contacts_tab_snapshot() {
        for (name, confirm, typed_text) in [
            ("typed_confirm_over_contacts", typed(TOKEN), &TOKEN[..11]),
            ("preview_confirm_over_contacts", preview(TOKEN), ""),
            ("yes_no_confirm_over_contacts", yes_no(), ""),
        ] {
            let (mut harness, _answers) = asked_over_contacts(120, 36, &confirm, typed_text);
            insta::assert_snapshot!(format!("{name}_120x36"), harness.draw());
            insta::assert_snapshot!(
                format!("{name}_tokens_120x36"),
                token_screen(&mut harness, 120, 36)
            );
            let (mut harness, _answers) = asked_over_contacts(80, 24, &confirm, typed_text);
            insta::assert_snapshot!(format!("{name}_80x24"), harness.draw());
        }
    }
}
