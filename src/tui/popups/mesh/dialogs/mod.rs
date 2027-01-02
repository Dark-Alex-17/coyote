//! The dialogs the mesh area opens over its tabs, one module each.

pub(super) mod answer;
pub(super) mod compose;
pub(super) mod confirm;
pub(super) mod connect;
pub(super) mod grant;
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1953/1983/1982 open it"))]
pub(super) mod health;
pub(super) mod invite;
pub(super) mod network;
pub(super) mod settings;
pub(super) mod steer;

use super::DIALOG_HINTS;
use super::actions::{ActionSpec, Target};
use super::tree::RowKey;
use crate::config::AppState;
use crate::tui::keys::PopupPane;
use crate::tui::popups::kit::detail::Banner;
use crate::tui::popups::kit::dialog::{Dialog, DialogOption, TypedConfirm};
use crate::tui::popups::kit::form::FormDialog;
use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;

/// A dialog open over the tab, which takes the keys until it closes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Modal {
    Answer,
    Compose,
    /// The ways forward when the session a message is for is not trusted.
    Untrusted,
    Confirm,
    /// How to answer a session's request for files.
    Grant,
    /// Letting every session of a person steer the working model.
    SteerGrant,
    /// Keeping one session out of steering.
    KeepOut,
    /// Checking one person or session from this session.
    Health,
    /// Choosing public entries to add to the mesh service config.
    NetworkFind,
    /// Removing a public entry Coyote added.
    NetworkRemove,
    /// What `.mesh invite` takes, then the code it makes and the reply code
    /// that trusts who answered it.
    InviteCreate,
    /// The reply code that trusts who answered an invite.
    InviteAccept,
    /// Editing the `mesh:` settings of config.yaml.
    Settings,
    /// An invite code that trusts who sent it, then the reply code to send
    /// back.
    Connect,
}

impl Modal {
    pub(super) fn title(self) -> &'static str {
        match self {
            Modal::Answer => "Answer",
            Modal::Compose => "New message",
            Modal::Untrusted => "Not trusted",
            Modal::Confirm => "Run this?",
            Modal::Grant => "Grant files",
            Modal::SteerGrant => "Grant steering",
            Modal::KeepOut => "Keep out of steering",
            Modal::Health => health::LOCAL_TITLE,
            Modal::NetworkFind => "Find public nodes",
            Modal::NetworkRemove => "Remove a public entry",
            Modal::InviteCreate => "Invite someone",
            Modal::InviteAccept => "Accept a reply code",
            Modal::Settings => "Edit settings",
            Modal::Connect => "Connect with a code",
        }
    }

    pub(super) fn spec(self) -> &'static DialogSpec {
        match self {
            Modal::Answer => &answer::SPEC,
            Modal::Compose => &compose::SPEC,
            Modal::Untrusted => &compose::UNTRUSTED,
            Modal::Confirm => &confirm::SPEC,
            Modal::Grant => &grant::SPEC,
            Modal::SteerGrant => &steer::GRANT,
            Modal::KeepOut => &steer::KEEP_OUT,
            Modal::Health => &health::SPEC,
            Modal::NetworkFind | Modal::NetworkRemove => &network::SPEC,
            Modal::InviteCreate | Modal::InviteAccept => &invite::FLOW,
            Modal::Settings => &settings::SPEC,
            Modal::Connect => &connect::FLOW,
        }
    }

    /// What the dialog's form does beyond taking the keys typed into it;
    /// `None` for a dialog whose form only takes them.
    pub(super) fn form_edits(self) -> Option<&'static FormEdits> {
        match self {
            Modal::SteerGrant => Some(&steer::GRANT_EDITS),
            Modal::Answer
            | Modal::Compose
            | Modal::Untrusted
            | Modal::Confirm
            | Modal::Grant
            | Modal::KeepOut
            | Modal::Health
            | Modal::NetworkFind
            | Modal::NetworkRemove
            | Modal::InviteCreate
            | Modal::InviteAccept
            | Modal::Settings
            | Modal::Connect => None,
        }
    }
}

/// What a dialog offers and what its answers do, one static per dialog.
pub(super) struct DialogSpec {
    pub(super) actions: fn() -> &'static [ActionSpec],
    /// What an answer does that no action of the dialog's table and no
    /// outcome held for a yes stands for, given the dialog set aside under
    /// this one, if any.
    pub(super) on_answer: fn(Answer, &Target<'_>, Option<Box<OpenModal>>) -> Next,
}

/// The keys a dialog's form leaves to the dialog and what the dialog
/// redraws as the form changes.
pub(super) struct FormEdits {
    /// The outcome of a key the dialog takes before its form sees it, as a
    /// letter that names one of its keys; `None` leaves the key to the form.
    pub(super) key: fn(&FormDialog, PopupKey) -> Option<PopupOutcome>,
    /// Rebuilds what the form shows from what it holds, after each key it
    /// takes, given the app the view was read from.
    pub(super) changed: fn(&mut FormDialog, &AppState),
}

/// The dialog open over the tab and the outcome confirming it releases.
pub(super) struct OpenModal {
    pub(super) kind: Modal,
    pub(super) body: Body,
    pub(super) on_yes: Option<PopupOutcome>,
    /// The row the dialog's answers act on, whatever is highlighted by
    /// then; `None` for one that acts on the highlighted row. Boxed to keep
    /// `tabs::Enter` within clippy's variant size limit.
    pub(super) row: Option<Box<RowKey>>,
}

/// What the dialog asks with: options to choose from, a token to type or
/// a form to fill, or a flow that runs jobs of its own.
pub(super) enum Body {
    Choice(Dialog),
    Typed(Box<TypedConfirm>),
    Form(Box<FormDialog>),
    Flow(Box<dyn FlowBody>),
}

/// A dialog that keeps its own state across the jobs it runs: it takes
/// every key while open, draws itself and is handed the result of each
/// job, while open, before the area decides what the status line shows.
/// A flow of several screens holds them as stages and moves between them
/// on a key or a result, drawing a kit dialog or form for a stage where
/// one fits.
///
/// A job hands typed results back through a slot the body shares with
/// its closure, an `Arc<Mutex<Option<T>>>` the job writes and the body
/// reads in `on_result`.
pub(super) trait FlowBody: Send {
    fn on_key(&mut self, key: PopupKey) -> FlowStep;

    /// A result can only keep the dialog open, close it or show a banner:
    /// the outcome `Run` or `Close` carries is dropped, so a flow that
    /// needs another job waits for a key to start it.
    fn on_result(&mut self, result: &RunResult) -> FlowStep;

    /// Draws the dialog over `area`, the whole area of the pop-up.
    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme);

    /// How the screen maps keys for the dialog: in a `Dialog` pane `j` and
    /// `k` move like the arrows, a `Page` hands them on as letters and a
    /// `Form` hands every key on as text.
    fn pane(&self) -> PopupPane {
        PopupPane::Dialog
    }
}

/// What a flow dialog does after a key or a result.
pub(super) enum FlowStep {
    /// Stays open. For a result, the body took it and the area shows no
    /// status for it.
    Stay,
    /// Stays open and hands on this outcome, normally a job to run.
    Run(PopupOutcome),
    /// Closes and hands on this outcome. From a key, `PopupOutcome::None`
    /// dismisses the dialog, so one chosen from the menu returns to it.
    /// For a result, the area shows the result's status as for any other
    /// job.
    Close(PopupOutcome),
    /// Closes and shows this on the status line.
    Banner(Banner),
}

/// How the human closed a dialog, or what they asked of it.
pub(super) enum Answer {
    /// The option at this index.
    Chose(usize),
    /// The token, typed exactly.
    Typed(String),
    /// The form, once every required field is filled.
    Submitted(Box<FormDialog>),
    /// The form, once a row of one of its pick fields was picked.
    Picked(Box<FormDialog>),
    /// `c` on the option at this index: the command line it stands for, to
    /// the composer. The dialog stays open unless the answer leads elsewhere.
    Command(usize),
    Dismissed,
}

/// What an answer leads to: the outcome the area hands on, the dialog it
/// opens next and the one it sets aside under that, to open again later.
pub(super) struct Next {
    pub(super) outcome: PopupOutcome,
    pub(super) open: Option<OpenModal>,
    pub(super) aside: Option<Box<OpenModal>>,
}

impl Next {
    pub(super) fn outcome(outcome: PopupOutcome) -> Self {
        Self {
            outcome,
            open: None,
            aside: None,
        }
    }

    pub(super) fn open(open: OpenModal) -> Self {
        Self {
            open: Some(open),
            ..Self::outcome(PopupOutcome::None)
        }
    }
}

/// A dialog of `kind` that offers each action of its table as an option.
fn choosing(kind: Modal) -> OpenModal {
    let options = (kind.spec().actions)()
        .iter()
        .map(|spec| DialogOption {
            label: spec.label.to_string(),
            danger: spec.danger,
        })
        .collect();
    OpenModal {
        kind,
        body: Body::Choice(Dialog::new(kind.title(), Vec::new(), options, DIALOG_HINTS)),
        on_yes: None,
        row: None,
    }
}

fn no_answer(_answer: Answer, _target: &Target<'_>, _aside: Option<Box<OpenModal>>) -> Next {
    Next::outcome(PopupOutcome::None)
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{CX, loaded, open_on, press, state_of};
    use super::super::{State, fixtures};
    use super::*;
    use crate::config::AppState;
    use crate::prompt::{PromptAnswer, ScriptedPrompter};
    use crate::repl::mesh::{CoreCx, CoreOutcome, asked_text};
    use crate::tui::popups::kit::detail::BannerKind;
    use crate::tui::popups::kit::dialog::DialogView;
    use crate::tui::popups::run::{PopupJob, core_job};
    use crossterm::event::KeyCode;
    use ratatui::widgets::Widget;
    use std::sync::{Arc, Mutex};

    type Seen = Arc<Mutex<Vec<String>>>;

    /// A flow that notes each key and result it is handed, runs a job on
    /// Enter and waits for it, and answers each result as `answer` says.
    struct Probe {
        seen: Seen,
        waiting: bool,
        answer: fn(&RunResult) -> FlowStep,
    }

    impl FlowBody for Probe {
        fn on_key(&mut self, key: PopupKey) -> FlowStep {
            self.seen.lock().unwrap().push(format!("{key:?}"));
            match key {
                PopupKey::Enter => {
                    self.waiting = true;
                    FlowStep::Run(PopupOutcome::Run(core_job(|_| {
                        Box::pin(async { Ok(CoreOutcome::empty()) })
                    })))
                }
                PopupKey::Esc if self.waiting => {
                    self.waiting = false;
                    FlowStep::Stay
                }
                PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
                PopupKey::Act('x') => FlowStep::Close(PopupOutcome::ToComposer("probe".into())),
                PopupKey::Act('r') => FlowStep::Close(PopupOutcome::Run(core_job(|cx| {
                    Box::pin(async move {
                        asked_text(&cx, "Note:")?;
                        Ok(CoreOutcome::empty())
                    })
                }))),
                PopupKey::Act('b') => FlowStep::Banner(banner(BannerKind::Ok, "saved")),
                _ => FlowStep::Stay,
            }
        }

        fn on_result(&mut self, result: &RunResult) -> FlowStep {
            self.seen
                .lock()
                .unwrap()
                .push(format!("result {}", result.output));
            self.waiting = false;
            (self.answer)(result)
        }

        fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
            let stage = if self.waiting { "Waiting" } else { "Ready" };
            let option = DialogOption {
                label: "Continue".into(),
                danger: false,
            };
            let dialog = Dialog::new("Probe", vec![stage.into()], vec![option], DIALOG_HINTS);
            DialogView {
                dialog: &dialog,
                theme,
            }
            .render(area, buf);
        }

        fn pane(&self) -> PopupPane {
            PopupPane::Page
        }
    }

    fn banner(kind: BannerKind, text: &str) -> Banner {
        Banner {
            kind,
            paragraphs: vec![text.into()],
        }
    }

    fn done(output: &str) -> RunResult {
        RunResult {
            output: output.into(),
            error: None,
            cancelled: false,
        }
    }

    fn probe(answer: fn(&RunResult) -> FlowStep) -> (OpenModal, Seen) {
        let seen = Seen::default();
        let body = Probe {
            seen: Arc::clone(&seen),
            waiting: false,
            answer,
        };
        let open = OpenModal {
            kind: Modal::Confirm,
            body: Body::Flow(Box::new(body)),
            on_yes: None,
            row: None,
        };
        (open, seen)
    }

    /// The area loaded on the fixtures with the probe open over it.
    fn probing(answer: fn(&RunResult) -> FlowStep) -> (State, Seen) {
        let mut state = loaded(fixtures::view());
        let (open, seen) = probe(answer);
        state.show_modal(open, &CX);
        (state, seen)
    }

    fn stays(_result: &RunResult) -> FlowStep {
        FlowStep::Stay
    }

    /// The probe open over the area as if chosen from the menu.
    fn chosen_from_the_menu() -> State {
        let (mut state, _) = probing(stays);
        state.menu = true;
        state.choose_by_key(&CX);
        state.menu = false;
        state
    }

    #[test]
    fn every_key_reaches_the_flow_body() {
        let mut harness = open_on(120, 36, fixtures::view());
        let (open, seen) = probe(stays);
        state_of(&mut harness).show_modal(open, &CX);
        assert_eq!(state_of(&mut harness).pane(), PopupPane::Page);
        for c in [' ', 'y', 'n', 'k', 'c'] {
            press(&mut harness, KeyCode::Char(c));
        }
        assert_eq!(
            *seen.lock().unwrap(),
            ["Space", "Act('y')", "Act('n')", "Act('k')", "Act('c')"]
        );
        assert!(state_of(&mut harness).modal.is_some());
    }

    #[test]
    fn a_run_starts_the_job_and_the_dialog_stays_open() {
        let (mut state, _) = probing(stays);
        let outcome = state.on_key(PopupKey::Enter, &CX);
        assert!(matches!(outcome, PopupOutcome::Run(PopupJob::Core(_))));
        assert!(state.modal.is_some());
    }

    #[test]
    fn a_result_the_body_takes_shows_no_status() {
        let (mut state, seen) = probing(stays);
        state.on_key(PopupKey::Enter, &CX);
        state.on_result(done("code 4F2K"));
        assert_eq!(seen.lock().unwrap().last().unwrap(), "result code 4F2K");
        assert_eq!(state.banner, None);
        assert!(state.modal.is_some());
    }

    #[test]
    fn a_body_turns_a_result_into_its_own_banner() {
        let (mut state, _) = probing(|_| FlowStep::Banner(banner(BannerKind::Warn, "not saved")));
        state.on_result(done("raw output"));
        assert_eq!(state.banner, Some(banner(BannerKind::Warn, "not saved")));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_body_that_closes_on_a_result_leaves_the_result_status() {
        let (mut state, _) = probing(|_| FlowStep::Close(PopupOutcome::None));
        state.on_result(done("joined"));
        assert_eq!(state.banner, Some(banner(BannerKind::Ok, "joined")));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_close_hands_on_its_outcome() {
        let (mut state, _) = probing(stays);
        let outcome = state.on_key(PopupKey::Act('x'), &CX);
        assert!(matches!(outcome, PopupOutcome::ToComposer(line) if line == "probe"));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_banner_closes_and_shows_on_the_status_line() {
        let (mut state, _) = probing(stays);
        let outcome = state.on_key(PopupKey::Act('b'), &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert_eq!(state.banner, Some(banner(BannerKind::Ok, "saved")));
        assert!(state.modal.is_none());
    }

    #[test]
    fn closing_a_flow_chosen_from_the_menu_with_nothing_returns_to_it() {
        let mut state = chosen_from_the_menu();
        state.on_key(PopupKey::Esc, &CX);
        assert!(state.modal.is_none());
        assert!(state.menu);
    }

    #[tokio::test]
    async fn a_close_that_runs_a_job_clears_the_status_and_keeps_the_menu_watch() {
        let mut state = chosen_from_the_menu();
        state.show_status(Some(banner(BannerKind::Ok, "earlier")));
        let PopupOutcome::Run(PopupJob::Core(job)) = state.on_key(PopupKey::Act('r'), &CX) else {
            panic!("no core job was asked for");
        };
        assert!(state.modal.is_none());
        assert_eq!(state.banner, None);
        let app = AppState::test_default();
        let abort = crate::utils::create_abort_signal();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
        let _ = job(CoreCx {
            app: &app,
            abort: &abort,
            prompter: &prompter,
        })
        .await;
        state.back_to_menu_if_cancelled();
        assert!(state.menu);
    }

    #[test]
    fn esc_does_what_the_body_decides() {
        let (mut state, seen) = probing(stays);
        state.on_key(PopupKey::Enter, &CX);
        let outcome = state.on_key(PopupKey::Esc, &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert!(state.modal.is_some());
        let outcome = state.on_key(PopupKey::Esc, &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert!(state.modal.is_none());
        assert_eq!(*seen.lock().unwrap(), ["Enter", "Esc", "Esc"]);
    }

    #[test]
    fn a_flow_dialog_draws_at_both_sizes() {
        for (width, height) in [(80, 24), (120, 36)] {
            let mut harness = open_on(width, height, fixtures::view());
            let (open, _) = probe(stays);
            state_of(&mut harness).show_modal(open, &CX);
            let screen = harness.draw();
            assert!(screen.contains("Probe"), "{width}x{height}: {screen}");
            assert!(screen.contains("Ready"), "{width}x{height}: {screen}");
        }
    }
}
