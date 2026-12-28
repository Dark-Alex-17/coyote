//! The action menu: the keys it takes while open, and the way back to it
//! when the user backs out of an action chosen from it.

use super::State;
use crate::client::oauth::SignInUi;
use crate::prompt::{PromptAnswer, PromptRequest, Prompter, Reach};
use crate::repl::mesh::CoreCx;
use crate::tui::popups::kit::actions::{Action, command_line};
use crate::tui::popups::run::{CoreJob, PopupJob};
use crate::tui::popups::{PopupCx, PopupKey, PopupOutcome};
use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// The menu's title where the tab names none for the row, and over a
/// dialog's actions.
const MENU_TITLE: &str = "Actions";

/// An action chosen from the action menu: the menu opens again if the user
/// backs out of it.
pub(super) struct Chosen {
    cancelled: Arc<AtomicBool>,
}

impl Chosen {
    fn new() -> Self {
        Self {
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    fn cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

/// The core's prompter, noting a question the user cancelled.
#[derive(Debug)]
struct NotingCancel<'a> {
    inner: &'a dyn Prompter,
    cancelled: Arc<AtomicBool>,
}

impl Prompter for NotingCancel<'_> {
    fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
        let answer = self.inner.prompt(req)?;
        if matches!(answer, PromptAnswer::Cancelled) {
            self.cancelled.store(true, Ordering::SeqCst);
        }
        Ok(answer)
    }

    fn reach(&self) -> Reach {
        self.inner.reach()
    }

    fn sign_in_ui(&self) -> Option<&dyn SignInUi> {
        self.inner.sign_in_ui()
    }

    #[cfg(test)]
    fn as_any(&self) -> &dyn std::any::Any {
        self.inner.as_any()
    }
}

impl State {
    /// The menu's title for the highlighted row.
    pub(super) fn menu_title(&self) -> String {
        let key = self.selected_key();
        match (self.menu_spec(), &self.view) {
            (Some(menu), Some(data)) => (menu.title)(&data.target(key.as_ref())),
            _ => MENU_TITLE.to_string(),
        }
    }

    /// Whether the menu is up: one left open over a row or tab with no
    /// actions draws nothing, so it must not take keys either.
    pub(super) fn menu_open(&self) -> bool {
        self.menu && !self.actions.is_empty()
    }

    /// What `key` does to the action menu: Space opens or closes it, and
    /// while it is open Esc closes it and its highlight takes the arrows,
    /// Enter and `c`. `None` for a key the menu leaves to the area.
    pub(super) fn menu_key(&mut self, key: PopupKey, cx: &PopupCx) -> Option<PopupOutcome> {
        let open = self.menu_open();
        Some(match key {
            PopupKey::Space => {
                // The first load hands the area no context, so the actions
                // are read afresh before an empty list keeps the menu shut.
                if !open {
                    self.on_context(cx);
                }
                self.menu = !open && !self.actions.is_empty();
                if self.menu {
                    self.actions.reset_highlight();
                }
                PopupOutcome::None
            }
            PopupKey::Esc if open => {
                self.menu = false;
                PopupOutcome::None
            }
            PopupKey::Up | PopupKey::Down if open => {
                self.actions.move_highlight(key);
                PopupOutcome::None
            }
            PopupKey::Enter if open => match self.actions.highlighted() {
                Some(&Action { key, .. }) => {
                    self.choose_by_key(cx);
                    let outcome = self.run_key(key, cx);
                    self.keep_choice_if_taken(&outcome, cx);
                    outcome
                }
                None => PopupOutcome::None,
            },
            PopupKey::Act('c') if open => self
                .actions
                .highlighted()
                .and_then(|action| action.command.as_deref())
                .map_or(PopupOutcome::None, |line| {
                    PopupOutcome::ToComposer(command_line(line))
                }),
            _ => return None,
        })
    }

    /// Notes whether the action `fire` runs was chosen from the open menu.
    /// While a job runs, the choice stays the one that job started under.
    pub(super) fn choose_by_key(&mut self, cx: &PopupCx) {
        if !cx.run_in_flight {
            self.chosen = self.menu.then(Chosen::new);
        }
    }

    /// Forgets the chosen action when choosing it neither ran a job nor
    /// opened a dialog, so a later job is not taken for it. While a job runs
    /// the choice belongs to that job and is left alone.
    pub(super) fn keep_choice_if_taken(&mut self, outcome: &PopupOutcome, cx: &PopupCx) {
        if !cx.run_in_flight && self.modal.is_none() && !matches!(outcome, PopupOutcome::Run(_)) {
            self.chosen = None;
        }
    }

    /// `core`, noting a question the user cancels when it was chosen from
    /// the menu, so its result opens the menu again.
    pub(super) fn watched(&self, core: CoreJob) -> CoreJob {
        let Some(chosen) = &self.chosen else {
            return core;
        };
        let cancelled = Arc::clone(&chosen.cancelled);
        Box::new(move |cx| {
            Box::pin(async move {
                let noting = NotingCancel {
                    inner: cx.prompter,
                    cancelled,
                };
                core(CoreCx {
                    app: cx.app,
                    abort: cx.abort,
                    prompter: &noting,
                })
                .await
            })
        })
    }

    /// `outcome`, its core job `watched`: a dialog's job asks its questions
    /// for the action chosen from the menu as the action's own job does.
    pub(super) fn watched_run(&self, outcome: PopupOutcome) -> PopupOutcome {
        match outcome {
            PopupOutcome::Run(PopupJob::Core(core)) => {
                PopupOutcome::Run(PopupJob::Core(self.watched(core)))
            }
            outcome => outcome,
        }
    }

    /// Opens the menu again when the action chosen from it ended on a
    /// question the user cancelled. With a dialog still open the user is
    /// back in it instead, and Esc there returns to the menu.
    pub(super) fn back_to_menu_if_cancelled(&mut self) {
        let Some(chosen) = self.chosen.take() else {
            return;
        };
        if !chosen.cancelled() {
            return;
        }
        if self.modal.is_some() {
            chosen.cancelled.store(false, Ordering::SeqCst);
            self.chosen = Some(chosen);
        } else {
            self.menu = true;
        }
    }

    /// Opens the menu again when the user dismissed the dialog an action
    /// chosen from it opened, and no other dialog took its place. A dialog
    /// opened while a job runs was not chosen from the menu: the choice
    /// then belongs to that job.
    pub(super) fn back_to_menu_if_dismissed(&mut self, cx: &PopupCx) {
        if !cx.run_in_flight && self.modal.is_none() && self.chosen.take().is_some() {
            self.menu = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::dialogs::{Body, Modal, compose};
    use super::super::fixtures::{self, session_id};
    use super::super::test_support::{CX, loaded, select};
    use super::super::tree::{MeRow, RowKey};
    use super::super::view::{MessageId, RequestKey};
    use super::super::{RunResult, Tab};
    use super::*;
    use crate::config::AppState;
    use crate::events::Origin;
    use crate::prompt::{PromptAction, ScriptedPrompter};
    use crate::repl::mesh::{CoreOutcome, asked_consent, asked_text, off_confirm};
    use crate::tui::popups::run::PopupJob;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::sync::mpsc;

    /// A session the fixtures list but do not trust.
    const UNTRUSTED_SESSION: &str = "2d6c88e1";

    fn asking() -> CoreJob {
        Box::new(|cx| {
            Box::pin(async move {
                asked_text(&cx, "Note:")?;
                Ok(CoreOutcome::empty())
            })
        })
    }

    fn confirming() -> CoreJob {
        Box::new(|cx| {
            Box::pin(async move {
                asked_consent(&cx, off_confirm())?;
                Ok(CoreOutcome::empty())
            })
        })
    }

    /// Runs `job` with the mesh off, which some cores refuse; only what the
    /// prompter was asked and answered matters here.
    async fn run(job: CoreJob, prompter: &ScriptedPrompter) {
        let app = AppState::test_default();
        let abort = crate::utils::create_abort_signal();
        let _ = job(CoreCx {
            app: &app,
            abort: &abort,
            prompter,
        })
        .await;
    }

    fn on(tab: Tab, row: &RowKey) -> State {
        let mut state = loaded(fixtures::view());
        state.tab = tab;
        state.rebuild();
        select(&mut state, row);
        state.on_context(&CX);
        state
    }

    fn ended(state: &mut State) {
        state.on_result(RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        });
    }

    /// Opens the menu, highlights the action under `key` and chooses it.
    fn choose(state: &mut State, key: &str) -> PopupOutcome {
        state.on_key(PopupKey::Space, &CX);
        assert!(state.menu);
        for _ in 0..32 {
            if state.actions.highlighted().map(|action| action.key) == Some(key) {
                return state.on_key(PopupKey::Enter, &CX);
            }
            state.on_key(PopupKey::Down, &CX);
        }
        panic!("the menu offers no {key}");
    }

    fn core_of(outcome: PopupOutcome) -> CoreJob {
        match outcome {
            PopupOutcome::Run(PopupJob::Core(job)) => job,
            _ => panic!("no core job was asked for"),
        }
    }

    fn runs_a_core(outcome: &PopupOutcome) -> bool {
        matches!(outcome, PopupOutcome::Run(PopupJob::Core(_)))
    }

    /// Opens the menu on a tab whose menu is the footer's keys, not a box,
    /// and presses `c` there.
    fn press_from_menu(state: &mut State, c: char) -> PopupOutcome {
        state.on_key(PopupKey::Space, &CX);
        assert!(state.menu);
        state.on_key(PopupKey::Act(c), &CX)
    }

    fn question() -> RowKey {
        RowKey::Request(RequestKey::Inbound(MessageId::new("q3")))
    }

    fn typed(state: &mut State, text: &str) {
        for c in text.chars() {
            let key = KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE);
            state.on_key(PopupKey::Text(key), &CX);
        }
    }

    fn open_kind(state: &State) -> Option<Modal> {
        state.modal.as_ref().map(|open| open.kind)
    }

    fn addressed(state: &State) -> Option<String> {
        compose::addressed_to(state.modal.as_deref().expect("the message form is open"))
    }

    /// The message form `n` opened on Contacts, from the menu or not, with
    /// an untrusted session picked for To and Ask for trust chosen on the
    /// offers: the ask's job, which asks for the intro first.
    fn asking_from(by_menu: bool) -> (State, CoreJob) {
        let mut state = on(Tab::Contacts, &RowKey::Session(session_id("ephemeris")));
        if by_menu {
            choose(&mut state, "n");
        } else {
            state.on_key(PopupKey::Act('n'), &CX);
        }
        state.on_key(PopupKey::BackTab, &CX);
        typed(&mut state, UNTRUSTED_SESSION);
        state.on_key(PopupKey::Enter, &CX);
        assert_eq!(open_kind(&state), Some(Modal::Untrusted));
        let job = core_of(state.on_key(PopupKey::Act('3'), &CX));
        assert_eq!(open_kind(&state), Some(Modal::Compose));
        (state, job)
    }

    /// The answer choice on q3, opened from the menu or not, with Answer
    /// and attach a file chosen: the write box with its File field.
    fn attach_box_from(by_menu: bool) -> State {
        let mut state = on(Tab::Inbox, &question());
        if by_menu {
            press_from_menu(&mut state, 'a');
        } else {
            state.on_key(PopupKey::Act('a'), &CX);
        }
        assert_eq!(open_kind(&state), Some(Modal::Answer));
        state.on_key(PopupKey::Act('2'), &CX);
        let file = match state.modal.as_deref().map(|open| &open.body) {
            Some(Body::Form(form)) => form.state.value("File"),
            _ => None,
        };
        assert!(file.is_some(), "the attach box is not open");
        state
    }

    #[test]
    fn a_cancelled_question_is_noted_and_an_answered_one_is_not() {
        for (answer, cancelled) in [
            (PromptAnswer::Cancelled, true),
            (PromptAnswer::Text("back at 3".to_string()), false),
        ] {
            let chosen = Chosen::new();
            let noting = NotingCancel {
                inner: &ScriptedPrompter::new(vec![answer]),
                cancelled: Arc::clone(&chosen.cancelled),
            };
            let req = PromptRequest::new(PromptAction::Input, "Note:", Origin::detached());
            noting.prompt(req).unwrap();
            assert_eq!(chosen.cancelled(), cancelled);
        }
    }

    #[tokio::test]
    async fn a_watched_job_notes_the_cancel_through_the_prompter_it_is_given() {
        let mut state = loaded(fixtures::view());
        state.chosen = Some(Chosen::new());
        run(
            state.watched(asking()),
            &ScriptedPrompter::new(vec![PromptAnswer::Cancelled]),
        )
        .await;
        state.back_to_menu_if_cancelled();
        assert!(state.menu);
        assert!(state.chosen.is_none());
    }

    #[tokio::test]
    async fn a_job_fired_with_the_menu_closed_is_not_watched() {
        let mut state = loaded(fixtures::view());
        state.choose_by_key(&CX);
        run(
            state.watched(asking()),
            &ScriptedPrompter::new(vec![PromptAnswer::Cancelled]),
        )
        .await;
        state.back_to_menu_if_cancelled();
        assert!(!state.menu);
    }

    /// A dialog opened and closed while a menu-chosen job runs, by Esc, a no
    /// or a yes, neither reopens the menu nor takes the job's choice away.
    #[tokio::test]
    async fn a_key_pressed_while_a_job_runs_keeps_the_choice_it_started_under() {
        let running = PopupCx {
            run_in_flight: true,
            ..CX
        };
        for (keys, name) in [
            (&[PopupKey::Esc][..], "esc"),
            (&[PopupKey::Enter][..], "no"),
            (&[PopupKey::Up, PopupKey::Enter][..], "yes"),
        ] {
            let mut state = on(Tab::Me, &RowKey::Me(MeRow::Envoy));
            let job = core_of(choose(&mut state, "N"));
            let on_mesh = RowKey::Me(MeRow::OnMesh);
            for _ in 0..32 {
                if state.hub.get_mut().selected() == Some(&on_mesh) {
                    break;
                }
                state.on_key(PopupKey::Up, &running);
            }
            state.on_context(&running);
            assert!(matches!(
                state.on_key(PopupKey::Act('l'), &running),
                PopupOutcome::None
            ));
            assert_eq!(
                state.modal.as_ref().map(|open| open.kind),
                Some(Modal::Confirm),
                "{name}"
            );
            for &key in keys {
                state.on_key(key, &running);
            }
            assert!(state.modal.is_none(), "{name}");
            assert!(!state.menu, "{name}");
            run(job, &ScriptedPrompter::new(vec![PromptAnswer::Cancelled])).await;
            ended(&mut state);
            assert!(state.menu, "{name}");
        }
    }

    #[test]
    fn a_yes_on_the_confirm_a_menu_action_opened_leaves_the_menu_closed() {
        let mut state = on(Tab::Me, &RowKey::Me(MeRow::OnMesh));
        assert!(matches!(choose(&mut state, "l"), PopupOutcome::None));
        state.on_key(PopupKey::Up, &CX);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::Leave(_)
        ));
        assert!(state.modal.is_none());
        assert!(!state.menu);
        assert!(state.chosen.is_none());
        ended(&mut state);
        assert!(!state.menu);
    }

    /// A no closes the dialog with nothing run, so a later job is not taken
    /// for the action that opened it.
    #[tokio::test]
    async fn a_no_on_the_confirm_a_menu_action_opened_forgets_the_choice() {
        let mut state = on(Tab::Me, &RowKey::Me(MeRow::OnMesh));
        assert!(matches!(choose(&mut state, "l"), PopupOutcome::None));
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::None
        ));
        assert!(state.modal.is_none());
        assert!(!state.menu);
        assert!(state.chosen.is_none());
        run(
            state.watched(asking()),
            &ScriptedPrompter::new(vec![PromptAnswer::Cancelled]),
        )
        .await;
        ended(&mut state);
        assert!(!state.menu);
    }

    /// The core's confirmation answered yes, both by the prompter and over
    /// the screen, ends the chosen action with the menu closed.
    #[tokio::test]
    async fn a_core_confirmation_answered_yes_leaves_the_menu_closed() {
        let mut state = on(Tab::Me, &RowKey::Me(MeRow::Envoy));
        assert!(runs_a_core(&choose(&mut state, "F")));
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);
        run(state.watched(confirming()), &prompter).await;
        assert_eq!(prompter.requests().len(), 1);
        ended(&mut state);
        assert!(!state.menu);

        let mut state = on(Tab::Me, &RowKey::Me(MeRow::Envoy));
        assert!(runs_a_core(&choose(&mut state, "F")));
        let (reply, answers) = mpsc::channel();
        let req = Box::new(off_confirm().prompt_request());
        assert!(state.take_question(req, reply).is_ok());
        state.on_key(PopupKey::Up, &CX);
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::None
        ));
        assert_eq!(answers.try_recv(), Ok(PromptAnswer::Confirmed(true)));
        assert!(!state.menu);
        ended(&mut state);
        assert!(!state.menu);
    }

    #[test]
    fn an_action_that_asks_nothing_closes_the_menu_once_chosen() {
        let mut state = on(Tab::Contacts, &RowKey::Session(session_id("ephemeris")));
        assert!(runs_a_core(&choose(&mut state, "i")));
        assert!(!state.menu);
        ended(&mut state);
        assert!(!state.menu);
    }

    #[tokio::test]
    async fn a_written_answer_leaves_the_menu_closed_and_esc_on_the_question_reopens_it() {
        let cases = [
            (Tab::Contacts, RowKey::Session(session_id("ephemeris")), "r"),
            (Tab::Me, RowKey::Me(MeRow::Envoy), "N"),
        ];
        for (tab, row, key) in cases {
            for (answer, reopens) in [
                (PromptAnswer::Text("back at 3".to_string()), false),
                (PromptAnswer::Cancelled, true),
            ] {
                let mut state = on(tab, &row);
                let job = core_of(choose(&mut state, key));
                assert!(!state.menu, "{key}");
                run(job, &ScriptedPrompter::new(vec![answer])).await;
                ended(&mut state);
                assert_eq!(state.menu, reopens, "{key}");
            }
        }
    }

    #[test]
    fn a_key_pressed_with_the_menu_open_counts_as_chosen_from_it() {
        let mut state = on(Tab::Me, &RowKey::Me(MeRow::Envoy));
        state.on_key(PopupKey::Space, &CX);
        assert!(runs_a_core(&state.on_key(PopupKey::Act('N'), &CX)));
        assert!(!state.menu);
        assert!(state.chosen.is_some());

        let mut state = on(Tab::Me, &RowKey::Me(MeRow::Envoy));
        assert!(runs_a_core(&state.on_key(PopupKey::Act('N'), &CX)));
        assert!(state.chosen.is_none());
    }

    #[test]
    fn esc_in_a_dialog_opened_from_the_menu_returns_to_it() {
        let cases = [
            (
                Tab::Contacts,
                RowKey::Session(session_id("ephemeris")),
                "n",
                Modal::Compose,
            ),
            (Tab::Me, RowKey::Me(MeRow::OnMesh), "l", Modal::Confirm),
        ];
        for (tab, row, key, modal) in cases {
            let mut state = on(tab, &row);
            assert!(matches!(choose(&mut state, key), PopupOutcome::None));
            assert_eq!(state.modal.as_ref().map(|open| open.kind), Some(modal));
            assert!(!state.menu, "{key}");
            state.on_key(PopupKey::Esc, &CX);
            assert!(state.modal.is_none(), "{key}");
            assert!(state.menu, "{key}");
        }
    }

    #[test]
    fn esc_in_a_dialog_not_opened_from_the_menu_leaves_it_closed() {
        let mut state = on(Tab::Contacts, &RowKey::Session(session_id("ephemeris")));
        state.on_key(PopupKey::Act('n'), &CX);
        assert!(state.modal.is_some());
        state.on_key(PopupKey::Esc, &CX);
        assert!(state.modal.is_none());
        assert!(!state.menu);
    }

    /// An action chosen from the menu that runs nothing, here because the
    /// view went away under it, leaves no choice for a later job to inherit.
    #[tokio::test]
    async fn a_choice_that_ran_nothing_is_forgotten() {
        for by_enter in [true, false] {
            let mut state = on(Tab::Contacts, &RowKey::Session(session_id("ephemeris")));
            state.on_key(PopupKey::Space, &CX);
            let key = state.actions.highlighted().map(|action| action.key);
            let key = key.and_then(|key| key.chars().next()).unwrap();
            state.view = None;
            let outcome = if by_enter {
                state.menu_key(PopupKey::Enter, &CX)
            } else {
                Some(state.fire(key, &CX))
            };
            assert!(matches!(outcome, Some(PopupOutcome::None)), "{by_enter}");
            assert!(state.chosen.is_none(), "{by_enter}");
            state.menu = false;
            run(
                state.watched(asking()),
                &ScriptedPrompter::new(vec![PromptAnswer::Cancelled]),
            )
            .await;
            ended(&mut state);
            assert!(!state.menu, "{by_enter}");
        }
    }

    #[test]
    fn n_chosen_from_the_menu_addresses_the_row_as_the_key_does() {
        let mut state = on(Tab::Contacts, &RowKey::Session(session_id("ephemeris")));
        choose(&mut state, "n");
        assert_eq!(open_kind(&state), Some(Modal::Compose));
        let ephemeris = Some(session_id("ephemeris").as_str().to_string());
        assert_eq!(addressed(&state), ephemeris);

        let view = fixtures::view();
        let asker = view.request(&RequestKey::Inbound(MessageId::new("q3")));
        let asker = asker.unwrap().from.as_str().to_string();
        let rows = [
            (RowKey::Received(MessageId::new("m-ci")), ephemeris),
            (question(), Some(asker)),
        ];
        for (row, to) in rows {
            let mut state = on(Tab::Inbox, &row);
            press_from_menu(&mut state, 'n');
            assert_eq!(open_kind(&state), Some(Modal::Compose), "{row:?}");
            state.on_key(PopupKey::Enter, &CX);
            assert_eq!(addressed(&state), to, "{row:?}");
        }
    }

    /// Esc on the intro brings back the message form the ask was chosen
    /// over; Esc there returns to the menu when `n` was chosen from it.
    #[tokio::test]
    async fn esc_on_the_intro_returns_to_the_form_then_to_the_menu_it_was_chosen_from() {
        for by_menu in [true, false] {
            let (mut state, job) = asking_from(by_menu);
            let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
            run(job, &prompter).await;
            assert_eq!(prompter.requests().len(), 1, "{by_menu}");
            ended(&mut state);
            assert!(!state.menu, "{by_menu}");
            assert_eq!(open_kind(&state), Some(Modal::Compose), "{by_menu}");
            state.on_key(PopupKey::Esc, &CX);
            assert!(state.modal.is_none(), "{by_menu}");
            assert_eq!(state.menu, by_menu, "{by_menu}");
        }
    }

    #[test]
    fn esc_on_the_attach_box_returns_to_the_menu_it_was_chosen_from() {
        for by_menu in [true, false] {
            let mut state = attach_box_from(by_menu);
            assert!(!state.menu, "{by_menu}");
            state.on_key(PopupKey::Esc, &CX);
            assert!(state.modal.is_none(), "{by_menu}");
            assert_eq!(state.menu, by_menu, "{by_menu}");
        }
    }
}
