//! Shared keep/replace conflict resolution for installers that must not
//! silently clobber locally modified files. The bundle installer and the
//! builtin hook installers all funnel per-file conflicts through
//! [`ConflictRun::resolve`], so the prompt wording and the
//! keep-all/replace-all semantics are identical everywhere, including when
//! one run spans several install locations.

use super::bundles::{hash_bytes, hash_file};
use super::conflict_choices::{ConflictChoiceStore, ObsoleteChoice, Remembered};
use super::install_remote::config_relative_key;
use crate::prompt::{
    NeedsHuman, PromptCancelled, Prompter, can_ask, require_human, select_closed,
    select_closed_or_cancel,
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InstallMode {
    Skip,
    Force,
    Prompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ConflictAction {
    Keep,
    Replace,
}

impl ConflictAction {
    fn past_tense(self) -> &'static str {
        match self {
            Self::Keep => "kept",
            Self::Replace => "replaced",
        }
    }
}

/// What a conflict comes to when no question can be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NonInteractive {
    /// Refused in the shared shape; `remedy` follows "Re-run in a
    /// terminal" and names the flags of the surface that started the
    /// run (see [`require_human`]).
    Bail {
        remedy: &'static str,
    },
    Keep,
}

/// What the user started, named in the question that offers remembered
/// answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RunKind {
    Install,
    Update,
}

impl RunKind {
    fn label(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Update => "update",
        }
    }
}

/// An answer that outlives the file it was given for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Blanket<A> {
    Unset,
    /// A human's `*-all` answer: recorded for every file it covers.
    Chosen(A),
    /// A flag's answer: never recorded, and it beats remembered answers.
    Imposed(A),
}

/// The once-per-run decision about remembered answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reuse {
    Unasked,
    UsePrevious,
    ChooseAgain,
}

/// The conflict state of one install or update. Human answers are
/// remembered per file with the hash of the file as the answer left it,
/// and saved by [`ConflictRun::finish`]; a run that errors first saves
/// nothing.
pub(crate) struct ConflictRun<'p> {
    prompter: &'p dyn Prompter,
    kind: RunKind,
    unattended: NonInteractive,
    conflict_all: Blanket<ConflictAction>,
    obsolete_all: Blanket<ObsoleteChoice>,
    /// `None` never offers remembered answers and records nothing.
    memory: Option<ConflictChoiceStore>,
    reuse: Reuse,
    dirty: bool,
}

impl<'p> ConflictRun<'p> {
    pub(super) fn remembering(
        store: ConflictChoiceStore,
        kind: RunKind,
        unattended: NonInteractive,
        prompter: &'p dyn Prompter,
    ) -> Self {
        Self {
            memory: Some(store),
            kind,
            ..Self::without_memory(unattended, prompter)
        }
    }

    /// Reads no choices file, so a corrupt one cannot block the run.
    pub(crate) fn without_memory(unattended: NonInteractive, prompter: &'p dyn Prompter) -> Self {
        Self {
            prompter,
            kind: RunKind::Install,
            unattended,
            conflict_all: Blanket::Unset,
            obsolete_all: Blanket::Unset,
            memory: None,
            reuse: Reuse::Unasked,
            dirty: false,
        }
    }

    /// Every conflict resolves to `action` regardless of memory, and
    /// nothing is recorded.
    pub(crate) fn forced(action: ConflictAction, prompter: &'p dyn Prompter) -> Self {
        let obsolete_all = match action {
            ConflictAction::Keep => Blanket::Imposed(ObsoleteChoice::Keep),
            ConflictAction::Replace => Blanket::Unset,
        };
        Self {
            conflict_all: Blanket::Imposed(action),
            obsolete_all,
            ..Self::without_memory(NonInteractive::Keep, prompter)
        }
    }

    /// `incoming_sha256` is the hash of what a `replace` would write.
    pub(crate) fn resolve(
        &mut self,
        dst: &Path,
        category: &str,
        incoming_sha256: &str,
    ) -> Result<ConflictAction> {
        if let Blanket::Imposed(action) = self.conflict_all {
            return Ok(action);
        }

        let key = config_relative_key(dst);
        let remembered = self
            .memory
            .as_ref()
            .and_then(|memory| memory.conflict(&key))
            .cloned();
        if let Some(action) = self.reusable_answer(remembered, &key, dst)? {
            // The file a reused replace leaves behind is the incoming one,
            // so the next run only recognises it by the new hash.
            if action == ConflictAction::Replace {
                self.record(&key, dst, action, incoming_sha256)?;
            }
            // Through `io::stdout()` rather than `println!`, which the test
            // harness intercepts before it reaches fd 1, so tests can capture
            // the line with `crate::testing::capture_stdout`.
            writeln!(
                io::stdout(),
                "{} {key} (remembered choice)",
                action.past_tense()
            )?;
            return Ok(action);
        }

        if let Blanket::Chosen(action) = self.conflict_all {
            self.record(&key, dst, action, incoming_sha256)?;
            return Ok(action);
        }

        match self.unattended {
            NonInteractive::Keep if !can_ask(self.prompter) => return Ok(ConflictAction::Keep),
            NonInteractive::Keep => {}
            NonInteractive::Bail { remedy } => require_human(
                self.prompter,
                format_args!("overwrite local file {}", dst.display()),
                remedy,
            )?,
        }

        let prompt = format!("Conflict at {} (category: {category})", dst.display());
        let choice = select_choice(&prompt, self.prompter)?;

        let action = match choice.as_str() {
            "keep" => ConflictAction::Keep,
            "replace" => ConflictAction::Replace,
            "keep-all" => {
                self.conflict_all = Blanket::Chosen(ConflictAction::Keep);
                ConflictAction::Keep
            }
            "replace-all" => {
                self.conflict_all = Blanket::Chosen(ConflictAction::Replace);
                ConflictAction::Replace
            }
            "abort" => bail!("Install aborted by user at conflict resolution."),
            _ => unreachable!("select_closed only hands back an offered option"),
        };
        self.record(&key, dst, action, incoming_sha256)?;
        Ok(action)
    }

    /// The keep/delete answer for a locally modified file the bundle no
    /// longer ships. Unlike [`ConflictRun::resolve`] this never refuses:
    /// with no terminal, an Esc or nobody there to answer the file is kept,
    /// because the update has already been written and refusing here would
    /// leave it half done. A Ctrl-C still stops the update.
    pub(crate) fn resolve_obsolete(
        &mut self,
        dst: &Path,
        prompt: &str,
        note: &mut dyn FnMut(&str),
    ) -> Result<ObsoleteChoice> {
        if let Blanket::Imposed(choice) = self.obsolete_all {
            return Ok(choice);
        }

        let key = config_relative_key(dst);
        let remembered = self
            .memory
            .as_ref()
            .and_then(|memory| memory.obsolete(&key))
            .cloned();
        let reused = match self.reusable_answer(remembered, &key, dst) {
            Ok(reused) => reused,
            Err(err) => match no_answer(&err) {
                Some(why) => return Ok(self.keep_obsolete_files(why, note)),
                None => return Err(err),
            },
        };
        if let Some(choice) = reused {
            writeln!(
                io::stdout(),
                "{} {key} (remembered choice)",
                choice.past_tense()
            )?;
            return Ok(choice);
        }

        if let Blanket::Chosen(choice) = self.obsolete_all {
            self.record_obsolete(&key, dst, choice)?;
            return Ok(choice);
        }

        if !can_ask(self.prompter) {
            return Ok(ObsoleteChoice::Keep);
        }

        let answer = select_keep_or_delete(self.prompter, prompt)
            .with_context(|| "failed to read obsolete-file choice")?;
        let (choice, all) = match answer {
            Ok(answer) => keep_or_delete_answer(&answer),
            Err(why) => return Ok(self.keep_obsolete_files(why, note)),
        };
        if all {
            self.obsolete_all = Blanket::Chosen(choice);
        }
        self.record_obsolete(&key, dst, choice)?;
        Ok(choice)
    }

    /// Keeps this obsolete file and every later one, recording nothing.
    fn keep_obsolete_files(&mut self, why: NoAnswer, note: &mut dyn FnMut(&str)) -> ObsoleteChoice {
        note(&format!("Kept the obsolete files: {}.", why.reason()));
        self.obsolete_all = Blanket::Imposed(ObsoleteChoice::Keep);
        ObsoleteChoice::Keep
    }

    /// Saves the choices file when this run recorded an answer.
    pub(crate) fn finish(self) -> Result<()> {
        match self.memory {
            Some(memory) if self.dirty => memory.save(),
            _ => Ok(()),
        }
    }

    /// The `remembered` answer for `key`, unless the file changed since it
    /// was given or the user chose to answer again.
    fn reusable_answer<A>(
        &mut self,
        remembered: Option<Remembered<A>>,
        key: &str,
        dst: &Path,
    ) -> Result<Option<A>> {
        let Some(remembered) = remembered else {
            return Ok(None);
        };
        if hash_file(dst)? != remembered.sha256 {
            return Ok(None);
        }
        Ok(self.may_reuse(key)?.then_some(remembered.choice))
    }

    /// Asks at most once per run, at the first file with a valid remembered
    /// answer, because the write loops find conflicts one at a time and
    /// cannot count them up front. With nobody to ask, remembered answers
    /// apply.
    fn may_reuse(&mut self, first_key: &str) -> Result<bool> {
        if self.reuse == Reuse::Unasked {
            self.reuse = if can_ask(self.prompter) {
                self.ask_reuse(first_key)?
            } else {
                Reuse::UsePrevious
            };
        }
        Ok(self.reuse == Reuse::UsePrevious)
    }

    fn ask_reuse(&self, first_key: &str) -> Result<Reuse> {
        let question = format!(
            "You chose before for some of the files in this {} (first: {first_key}). \
             Use your previous choices?",
            self.kind.label()
        );
        let answer = select_closed(
            self.prompter,
            &question,
            vec![USE_PREVIOUS.to_string(), CHOOSE_AGAIN.to_string()],
        )
        .with_context(|| "failed to read the remembered-choices answer")?;
        Ok(if answer == USE_PREVIOUS {
            Reuse::UsePrevious
        } else {
            Reuse::ChooseAgain
        })
    }

    /// A keep is remembered with the local file's hash, a replace with the
    /// incoming content's hash: either way, the file as the answer left it.
    fn record(
        &mut self,
        key: &str,
        dst: &Path,
        action: ConflictAction,
        incoming_sha256: &str,
    ) -> Result<()> {
        let Some(memory) = self.memory.as_mut() else {
            return Ok(());
        };
        let sha256 = match action {
            ConflictAction::Keep => hash_file(dst)?,
            ConflictAction::Replace => incoming_sha256.to_string(),
        };
        memory.set_conflict(
            key,
            Remembered {
                choice: action,
                sha256,
            },
        );
        self.dirty = true;
        Ok(())
    }

    /// Keep and delete alike are remembered with the hash of the file as
    /// it stood when the answer was given.
    fn record_obsolete(&mut self, key: &str, dst: &Path, choice: ObsoleteChoice) -> Result<()> {
        let Some(memory) = self.memory.as_mut() else {
            return Ok(());
        };
        memory.set_obsolete(
            key,
            Remembered {
                choice,
                sha256: hash_file(dst)?,
            },
        );
        self.dirty = true;
        Ok(())
    }
}

const USE_PREVIOUS: &str = "use previous choices";
const CHOOSE_AGAIN: &str = "choose again";

pub(crate) fn should_replace_existing(
    dst: &Path,
    content: &str,
    category: &str,
    mode: InstallMode,
    run: &mut ConflictRun<'_>,
) -> Result<bool> {
    match mode {
        InstallMode::Skip => Ok(false),
        InstallMode::Force => Ok(true),
        InstallMode::Prompt => {
            if fs::read(dst).is_ok_and(|local| local == content.as_bytes()) {
                return Ok(false);
            }
            match run.resolve(dst, category, &hash_bytes(content.as_bytes()))? {
                ConflictAction::Keep => Ok(false),
                ConflictAction::Replace => Ok(true),
            }
        }
    }
}

fn select_choice(prompt: &str, prompter: &dyn Prompter) -> Result<String> {
    select_closed(
        prompter,
        prompt,
        ["keep", "replace", "keep-all", "replace-all", "abort"]
            .map(str::to_string)
            .to_vec(),
    )
    .with_context(|| "failed to read conflict choice")
}

/// Why a conflict menu produced no answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum NoAnswer {
    Cancelled,
    NobodyToAsk,
}

impl NoAnswer {
    pub(crate) fn reason(self) -> &'static str {
        match self {
            Self::Cancelled => "the question was cancelled",
            Self::NobodyToAsk => "nobody could be asked",
        }
    }
}

/// Why the question behind `err` got no answer, when it was closed with
/// Esc or nobody could be asked. A Ctrl-C is not one of them.
fn no_answer(err: &anyhow::Error) -> Option<NoAnswer> {
    if NeedsHuman::caused(err) {
        Some(NoAnswer::NobodyToAsk)
    } else if PromptCancelled::caused(err) && !PromptCancelled::interrupted(err) {
        Some(NoAnswer::Cancelled)
    } else {
        None
    }
}

/// Every keep/delete answer in the order offered, with the choice it makes
/// and whether it also settles every later file in the run.
fn keep_or_delete_menu() -> [(&'static str, ObsoleteChoice, bool); 4] {
    [
        ("keep", ObsoleteChoice::Keep, false),
        ("delete", ObsoleteChoice::Delete, false),
        ("keep-all", ObsoleteChoice::Keep, true),
        ("delete-all", ObsoleteChoice::Delete, true),
    ]
}

pub(super) fn keep_or_delete_options() -> Vec<String> {
    keep_or_delete_menu()
        .map(|(answer, ..)| answer.to_string())
        .to_vec()
}

/// The choice behind a [`select_keep_or_delete`] answer, and whether it
/// covers every later file too.
pub(crate) fn keep_or_delete_answer(answer: &str) -> (ObsoleteChoice, bool) {
    let Some((_, choice, all)) = keep_or_delete_menu()
        .into_iter()
        .find(|(offered, ..)| *offered == answer)
    else {
        unreachable!("select_closed_or_cancel only hands back an offered option");
    };
    (choice, all)
}

/// The keep-or-delete menu's answer, or why there is none.
pub(crate) fn select_keep_or_delete(
    prompter: &dyn Prompter,
    prompt: &str,
) -> Result<Result<String, NoAnswer>> {
    match select_closed_or_cancel(prompter, prompt, keep_or_delete_options()) {
        Ok(Some(answer)) => Ok(Ok(answer)),
        Ok(None) => Ok(Err(NoAnswer::Cancelled)),
        Err(err) => no_answer(&err).map(Err).ok_or(err),
    }
}

#[cfg(test)]
pub(crate) mod prompt_script {
    //! Scripted stand-in for the conflict menu. While a guard is installed
    //! the terminal check takes its answer from the guard, and the
    //! [`Scripted`] prompter serves each select from a queue of scripted
    //! answers, counting every prompt asked. A forced-terminal guard with
    //! an empty queue pins the "never prompts" invariant: any prompt panics
    //! and the counter stays 0.

    use crate::config::conflict_choices::ObsoleteChoice;
    use crate::prompt::{PromptAnswer, PromptRequest, Prompter};
    use anyhow::Result;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const INACTIVE: usize = 0;
    const TTY: usize = 1;
    const NON_TTY: usize = 2;

    static STATE: AtomicUsize = AtomicUsize::new(INACTIVE);
    static ASKED: AtomicUsize = AtomicUsize::new(0);
    // A test that panics while holding the queue poisons its mutex; every
    // lock site recovers via `into_inner` so later tests keep working.
    static ANSWERS: Mutex<Vec<String>> = Mutex::new(Vec::new());

    /// Installs the script with a forced terminal until the guard drops.
    /// The script is process-global, so tests using it must serialize
    /// (`#[serial]`). Answers are consumed front to back; a prompt beyond
    /// the scripted answers panics.
    #[must_use]
    pub fn install(answers: &[&str]) -> ScriptGuard {
        install_with_state(TTY, answers)
    }

    /// Installs the script with the terminal forced absent, for pinning the
    /// non-interactive behavior regardless of where the tests actually run.
    #[must_use]
    pub fn install_non_interactive() -> ScriptGuard {
        install_with_state(NON_TTY, &[])
    }

    fn install_with_state(state: usize, answers: &[&str]) -> ScriptGuard {
        *ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            answers.iter().map(|answer| answer.to_string()).collect();
        ASKED.store(0, Ordering::SeqCst);
        STATE.store(state, Ordering::SeqCst);
        ScriptGuard
    }

    pub struct ScriptGuard;

    impl Drop for ScriptGuard {
        fn drop(&mut self) {
            STATE.store(INACTIVE, Ordering::SeqCst);
            ANSWERS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
        }
    }

    /// Number of prompts asked since the script was installed.
    pub fn prompts_asked() -> usize {
        ASKED.load(Ordering::SeqCst)
    }

    /// The keep/delete menu answer that makes `choice`, for every later
    /// file too when `all`.
    pub(crate) fn keep_or_delete_option(choice: ObsoleteChoice, all: bool) -> String {
        super::keep_or_delete_options()
            .into_iter()
            .find(|answer| super::keep_or_delete_answer(answer) == (choice, all))
            .expect("every choice is offered with and without -all")
    }

    /// The stdout terminal the script stands in for. Stdin is left real, so
    /// a test pipes fd 0 itself when it needs a non-terminal stdin.
    pub(crate) fn forced_stdout_tty() -> Option<bool> {
        match STATE.load(Ordering::SeqCst) {
            TTY => Some(true),
            NON_TTY => Some(false),
            _ => None,
        }
    }

    fn next_answer(prompt: &str) -> String {
        ASKED.fetch_add(1, Ordering::SeqCst);
        let mut answers = ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            !answers.is_empty(),
            "conflict prompt asked with no scripted answer left: {prompt}"
        );
        answers.remove(0)
    }

    /// The prompter that answers every select from the installed script.
    #[derive(Debug)]
    pub struct Scripted;

    impl Prompter for Scripted {
        fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
            Ok(PromptAnswer::Selected(next_answer(&req.question)))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::prompt::{HeadlessPrompter, NeedsHuman};
    use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
    use prompt_script::Scripted;
    use serial_test::serial;
    use std::path::PathBuf;

    fn dst() -> PathBuf {
        PathBuf::from("/tmp/coyote-conflict-tests/example.yaml")
    }

    /// The bail answer with a remedy no caller uses, so a test seeing it
    /// in the message proves the caller's text is what gets there.
    const BAIL: NonInteractive = NonInteractive::Bail {
        remedy: " or pass --some-flag.",
    };

    fn resolve(category: &str, run: &mut ConflictRun<'_>) -> Result<ConflictAction> {
        run.resolve(&dst(), category, "incoming")
    }

    #[test]
    fn forced_runs_short_circuit_without_prompting() {
        let mut run = ConflictRun::forced(ConflictAction::Keep, &Scripted);
        assert!(matches!(
            resolve("macros", &mut run).unwrap(),
            ConflictAction::Keep
        ));

        let mut run = ConflictRun::forced(ConflictAction::Replace, &Scripted);
        assert!(matches!(
            resolve("macros", &mut run).unwrap(),
            ConflictAction::Replace
        ));
    }

    /// Under the full-screen UI the conflict menu is asked through the
    /// prompter as a closed select, question and options intact.
    #[test]
    #[serial]
    fn select_choice_under_the_tui_asks_through_the_prompter() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected("replace".into())]);

        let choice = select_choice("Conflict on example.yaml", &prompter).unwrap();

        assert_eq!(choice, "replace");
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].action, PromptAction::Select);
        assert_eq!(requests[0].question, "Conflict on example.yaml");
        assert!(requests[0].closed);
        assert_eq!(
            requests[0].options,
            ["keep", "replace", "keep-all", "replace-all", "abort"]
        );
    }

    /// A run with no human refuses the conflict menu with the typed
    /// select refusal and draws nothing on the terminal.
    #[cfg(unix)]
    #[test]
    #[serial]
    fn headless_select_choice_is_a_typed_select_refusal_with_nothing_on_stdout() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let (saved, mut reader) = crate::testing::capture_stdout();

        let err = select_choice("Conflict on example.yaml", &HeadlessPrompter).unwrap_err();

        drop(saved);
        let out = crate::testing::read_all(&mut reader);
        assert!(out.is_empty(), "{out:?}");
        assert!(
            matches!(
                err.root_cause().downcast_ref::<NeedsHuman>(),
                Some(NeedsHuman::Prompt(PromptAction::Select))
            ),
            "{err:#}"
        );
    }

    #[test]
    #[serial]
    fn an_answer_outside_the_offered_options_is_an_error() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected("maybe".into())]);
        let mut run = ConflictRun::without_memory(NonInteractive::Keep, &prompter);

        let err = resolve("hooks", &mut run).unwrap_err();

        assert!(
            format!("{err:#}").contains("'maybe' is not one of the offered options"),
            "got: {err:#}"
        );
        assert_eq!(run.conflict_all, Blanket::Unset);
    }

    #[test]
    #[serial]
    fn non_interactive_bail_keeps_the_bundle_error_shape() {
        let _script = prompt_script::install_non_interactive();
        let mut run = ConflictRun::without_memory(BAIL, &Scripted);

        let err = resolve("macros", &mut run).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Refusing to overwrite local file {} non-interactively. \
                 Re-run in a terminal or pass --some-flag.",
                dst().display()
            )
        );
        assert_eq!(prompt_script::prompts_asked(), 0);
    }

    #[test]
    #[serial]
    fn non_interactive_keep_resolves_without_error_or_prompt() {
        let _script = prompt_script::install_non_interactive();
        let mut run = ConflictRun::without_memory(NonInteractive::Keep, &Scripted);

        let action = resolve("hooks", &mut run).unwrap();

        assert!(matches!(action, ConflictAction::Keep));
        assert_eq!(run.conflict_all, Blanket::Unset);
        assert_eq!(prompt_script::prompts_asked(), 0);
    }

    /// The full-screen UI has a modal to show the menu in, so a forced
    /// non-tty does not make either caller take its non-interactive
    /// answer: both ask and take what the prompter says.
    #[test]
    #[serial]
    fn under_the_tui_a_forced_non_tty_still_asks_through_the_prompter() {
        let _script = prompt_script::install_non_interactive();
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();

        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected("replace".into())]);
        let mut run = ConflictRun::without_memory(NonInteractive::Keep, &prompter);
        let action = resolve("hooks", &mut run).unwrap();
        assert!(matches!(action, ConflictAction::Replace));
        assert_eq!(prompter.requests().len(), 1);
        assert_eq!(run.conflict_all, Blanket::Unset);

        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Selected("keep".into())]);
        let mut run = ConflictRun::without_memory(BAIL, &prompter);
        let action = resolve("macros", &mut run).unwrap();
        assert!(matches!(action, ConflictAction::Keep));
        assert_eq!(prompter.requests().len(), 1);
        assert_eq!(run.conflict_all, Blanket::Unset);
    }

    #[test]
    #[serial]
    fn scripted_answers_drive_actions_and_blanket_transitions() {
        let _script = prompt_script::install(&["keep", "replace", "replace-all"]);
        let mut run = ConflictRun::without_memory(NonInteractive::Keep, &Scripted);

        assert!(matches!(
            resolve("hooks", &mut run).unwrap(),
            ConflictAction::Keep
        ));
        assert_eq!(run.conflict_all, Blanket::Unset);
        assert!(matches!(
            resolve("hooks", &mut run).unwrap(),
            ConflictAction::Replace
        ));
        assert_eq!(run.conflict_all, Blanket::Unset);
        assert!(matches!(
            resolve("hooks", &mut run).unwrap(),
            ConflictAction::Replace
        ));
        assert_eq!(run.conflict_all, Blanket::Chosen(ConflictAction::Replace));
        // The blanket answer now short-circuits: no further prompt is asked.
        assert!(matches!(
            resolve("hooks", &mut run).unwrap(),
            ConflictAction::Replace
        ));
        assert_eq!(prompt_script::prompts_asked(), 3);
    }

    #[test]
    #[serial]
    fn abort_answer_bails_with_the_bundle_abort_message() {
        let _script = prompt_script::install(&["abort"]);
        let mut run = ConflictRun::without_memory(NonInteractive::Keep, &Scripted);

        let err = resolve("hooks", &mut run).unwrap_err();

        assert!(
            err.to_string()
                .contains("Install aborted by user at conflict resolution."),
            "got: {err}"
        );
    }

    #[test]
    #[serial]
    fn should_replace_existing_skips_identical_content_without_prompting() {
        let _script = prompt_script::install(&[]);
        let dir = crate::utils::temp_file("conflict-identical-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hook.sh");
        fs::write(&path, "same content").unwrap();

        let mut run = ConflictRun::without_memory(NonInteractive::Keep, &Scripted);
        let replace = should_replace_existing(
            &path,
            "same content",
            "hooks",
            InstallMode::Prompt,
            &mut run,
        )
        .unwrap();

        let _ = fs::remove_dir_all(&dir);
        assert!(!replace);
        assert_eq!(prompt_script::prompts_asked(), 0);
    }

    #[test]
    #[serial]
    fn should_replace_existing_never_prompts_in_skip_or_force_mode() {
        let _script = prompt_script::install(&[]);
        let dir = crate::utils::temp_file("conflict-modes-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("hook.sh");
        fs::write(&path, "local edit").unwrap();

        let mut run = ConflictRun::without_memory(NonInteractive::Keep, &Scripted);
        let skip = should_replace_existing(&path, "shipped", "hooks", InstallMode::Skip, &mut run);
        let force =
            should_replace_existing(&path, "shipped", "hooks", InstallMode::Force, &mut run);

        let _ = fs::remove_dir_all(&dir);
        assert!(!skip.unwrap());
        assert!(force.unwrap());
        assert_eq!(prompt_script::prompts_asked(), 0);
    }

    struct MemoryDir(PathBuf);

    impl MemoryDir {
        fn new(label: &str) -> Self {
            let dir = crate::utils::temp_file(label, "");
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn file(&self, name: &str, content: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, content).unwrap();
            path
        }

        fn store_path(&self) -> PathBuf {
            self.0.join("conflict-choices.yaml")
        }

        fn store(&self) -> ConflictChoiceStore {
            ConflictChoiceStore::load_from(self.store_path()).unwrap()
        }

        fn remember(&self, path: &Path, choice: ConflictAction, sha256: &str) {
            let mut store = self.store();
            store.set_conflict(
                &config_relative_key(path),
                Remembered {
                    choice,
                    sha256: sha256.to_string(),
                },
            );
            store.save().unwrap();
        }

        fn remembered(&self, path: &Path) -> Option<Remembered<ConflictAction>> {
            self.store().conflict(&config_relative_key(path)).cloned()
        }

        fn remember_obsolete(&self, path: &Path, choice: ObsoleteChoice, sha256: &str) {
            let mut store = self.store();
            store.set_obsolete(
                &config_relative_key(path),
                Remembered {
                    choice,
                    sha256: sha256.to_string(),
                },
            );
            store.save().unwrap();
        }

        fn remembered_obsolete(&self, path: &Path) -> Option<Remembered<ObsoleteChoice>> {
            self.store().obsolete(&config_relative_key(path)).cloned()
        }

        fn run<'p>(
            &self,
            unattended: NonInteractive,
            prompter: &'p dyn Prompter,
        ) -> ConflictRun<'p> {
            ConflictRun::remembering(self.store(), RunKind::Update, unattended, prompter)
        }
    }

    impl Drop for MemoryDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha(content: &str) -> String {
        hash_bytes(content.as_bytes())
    }

    fn remembered(choice: ConflictAction, content: &str) -> Option<Remembered<ConflictAction>> {
        Some(Remembered {
            choice,
            sha256: sha(content),
        })
    }

    #[test]
    #[serial]
    fn menu_answers_are_recorded_with_the_hash_of_the_file_as_left() {
        let _script = prompt_script::install(&["keep", "replace"]);
        let dir = MemoryDir::new("conflict-record-");
        let kept = dir.file("kept.sh", "kept local");
        let replaced = dir.file("replaced.sh", "replaced local");

        let mut run = dir.run(BAIL, &Scripted);
        let first = run.resolve(&kept, "hooks", &sha("kept incoming")).unwrap();
        let second = run
            .resolve(&replaced, "hooks", &sha("replaced incoming"))
            .unwrap();
        run.finish().unwrap();

        assert_eq!(first, ConflictAction::Keep);
        assert_eq!(second, ConflictAction::Replace);
        assert_eq!(
            dir.remembered(&kept),
            remembered(ConflictAction::Keep, "kept local")
        );
        assert_eq!(
            dir.remembered(&replaced),
            remembered(ConflictAction::Replace, "replaced incoming")
        );
    }

    #[test]
    #[serial]
    fn a_blanket_answer_records_every_file_it_covers() {
        let _script = prompt_script::install(&["keep-all"]);
        let dir = MemoryDir::new("conflict-blanket-");
        let a = dir.file("a.sh", "a local");
        let b = dir.file("b.sh", "b local");

        let mut run = dir.run(NonInteractive::Keep, &Scripted);
        run.resolve(&a, "hooks", &sha("a incoming")).unwrap();
        run.resolve(&b, "hooks", &sha("b incoming")).unwrap();
        run.finish().unwrap();

        assert_eq!(prompt_script::prompts_asked(), 1);
        assert_eq!(
            dir.remembered(&a),
            remembered(ConflictAction::Keep, "a local")
        );
        assert_eq!(
            dir.remembered(&b),
            remembered(ConflictAction::Keep, "b local")
        );
    }

    #[test]
    #[serial]
    fn remembered_answers_are_offered_once_and_then_applied() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let dir = MemoryDir::new("conflict-reuse-");
        let kept = dir.file("kept.sh", "kept local");
        let replaced = dir.file("replaced.sh", "shipped v1");
        let fresh = dir.file("fresh.sh", "fresh local");
        dir.remember(&kept, ConflictAction::Keep, &sha("kept local"));
        dir.remember(&replaced, ConflictAction::Replace, &sha("shipped v1"));
        let prompter = ScriptedPrompter::new(vec![
            PromptAnswer::Selected("use previous choices".into()),
            PromptAnswer::Selected("keep".into()),
        ]);

        let mut run = dir.run(NonInteractive::Keep, &prompter);
        let actions = [
            run.resolve(&kept, "hooks", &sha("kept v2")).unwrap(),
            run.resolve(&replaced, "hooks", &sha("shipped v2")).unwrap(),
            run.resolve(&fresh, "hooks", &sha("fresh v2")).unwrap(),
        ];
        run.finish().unwrap();

        assert_eq!(
            actions,
            [
                ConflictAction::Keep,
                ConflictAction::Replace,
                ConflictAction::Keep
            ]
        );
        let requests = prompter.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(
            requests[0].question,
            format!(
                "You chose before for some of the files in this update (first: {}). \
                 Use your previous choices?",
                config_relative_key(&kept)
            )
        );
        assert_eq!(
            requests[0].options,
            ["use previous choices", "choose again"]
        );
        assert!(requests[1].question.starts_with("Conflict at "));
        assert_eq!(
            dir.remembered(&replaced),
            remembered(ConflictAction::Replace, "shipped v2")
        );
        assert_eq!(
            dir.remembered(&fresh),
            remembered(ConflictAction::Keep, "fresh local")
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn each_reused_answer_prints_one_remembered_choice_line() {
        let _script = prompt_script::install_non_interactive();
        let dir = MemoryDir::new("conflict-reuse-lines-");
        let kept = dir.file("kept.sh", "kept local");
        let replaced = dir.file("replaced.sh", "shipped v1");
        let fresh = dir.file("fresh.sh", "fresh local");
        dir.remember(&kept, ConflictAction::Keep, &sha("kept local"));
        dir.remember(&replaced, ConflictAction::Replace, &sha("shipped v1"));

        let (saved, mut reader) = crate::testing::capture_stdout();
        let mut run = dir.run(NonInteractive::Keep, &Scripted);
        run.resolve(&kept, "hooks", &sha("kept v2")).unwrap();
        run.resolve(&replaced, "hooks", &sha("shipped v2")).unwrap();
        run.resolve(&fresh, "hooks", &sha("fresh v2")).unwrap();
        drop(saved);
        run.finish().unwrap();
        let out = crate::testing::read_all(&mut reader);

        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            [
                format!("kept {} (remembered choice)", config_relative_key(&kept)),
                format!(
                    "replaced {} (remembered choice)",
                    config_relative_key(&replaced)
                ),
            ]
        );
        assert_eq!(prompt_script::prompts_asked(), 0);
    }

    #[test]
    #[serial]
    fn choose_again_asks_every_conflict_and_overwrites_the_memory() {
        let _script = prompt_script::install(&["choose again", "replace-all"]);
        let dir = MemoryDir::new("conflict-again-");
        let a = dir.file("a.sh", "a local");
        let b = dir.file("b.sh", "b local");
        dir.remember(&a, ConflictAction::Keep, &sha("a local"));
        dir.remember(&b, ConflictAction::Keep, &sha("b local"));

        let mut run = dir.run(NonInteractive::Keep, &Scripted);
        let first = run.resolve(&a, "hooks", &sha("a incoming")).unwrap();
        let second = run.resolve(&b, "hooks", &sha("b incoming")).unwrap();
        run.finish().unwrap();

        assert_eq!(first, ConflictAction::Replace);
        assert_eq!(second, ConflictAction::Replace);
        assert_eq!(prompt_script::prompts_asked(), 2);
        assert_eq!(
            dir.remembered(&a),
            remembered(ConflictAction::Replace, "a incoming")
        );
        assert_eq!(
            dir.remembered(&b),
            remembered(ConflictAction::Replace, "b incoming")
        );
    }

    #[test]
    #[serial]
    fn an_edited_file_ignores_its_remembered_answer() {
        let _script = prompt_script::install_non_interactive();
        let dir = MemoryDir::new("conflict-stale-");
        let path = dir.file("hook.sh", "edited since");
        dir.remember(&path, ConflictAction::Replace, &sha("shipped v1"));

        let mut run = dir.run(NonInteractive::Keep, &Scripted);
        let kept = run.resolve(&path, "hooks", &sha("shipped v2")).unwrap();
        run.finish().unwrap();
        let mut run = dir.run(BAIL, &Scripted);
        let err = run
            .resolve(&path, "macros", &sha("shipped v2"))
            .unwrap_err();

        assert_eq!(kept, ConflictAction::Keep);
        assert!(
            err.to_string()
                .starts_with("Refusing to overwrite local file"),
            "got: {err}"
        );
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(
            dir.remembered(&path),
            remembered(ConflictAction::Replace, "shipped v1")
        );
    }

    #[test]
    #[serial]
    fn one_replace_answer_carries_through_later_upgrades_without_prompting() {
        let dir = MemoryDir::new("conflict-upgrades-");
        let path = dir.file("hook.sh", "local edit");
        {
            let _script = prompt_script::install(&["replace"]);
            let mut run = dir.run(BAIL, &Scripted);
            run.resolve(&path, "hooks", &sha("v1")).unwrap();
            fs::write(&path, "v1").unwrap();
            run.finish().unwrap();
        }

        let _script = prompt_script::install_non_interactive();
        for (installed, incoming) in [("v1", "v2"), ("v2", "v3")] {
            assert_eq!(fs::read_to_string(&path).unwrap(), installed);
            let mut run = dir.run(BAIL, &Scripted);
            let action = run.resolve(&path, "hooks", &sha(incoming)).unwrap();
            fs::write(&path, incoming).unwrap();
            run.finish().unwrap();
            assert_eq!(action, ConflictAction::Replace);
        }

        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(
            dir.remembered(&path),
            remembered(ConflictAction::Replace, "v3")
        );
    }

    #[test]
    #[serial]
    fn a_forced_run_beats_a_valid_remembered_answer() {
        let _script = prompt_script::install(&[]);
        let dir = MemoryDir::new("conflict-forced-");
        let path = dir.file("hook.sh", "local");
        dir.remember(&path, ConflictAction::Replace, &sha("local"));

        let mut run = ConflictRun::forced(ConflictAction::Keep, &Scripted);
        let action = run.resolve(&path, "hooks", &sha("incoming")).unwrap();
        run.finish().unwrap();

        assert_eq!(action, ConflictAction::Keep);
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(
            dir.remembered(&path),
            remembered(ConflictAction::Replace, "local")
        );
    }

    #[test]
    #[serial]
    fn an_abort_saves_none_of_the_answers_before_it() {
        let _script = prompt_script::install(&["keep", "abort"]);
        let dir = MemoryDir::new("conflict-abort-");
        let a = dir.file("a.sh", "a local");
        let b = dir.file("b.sh", "b local");

        let mut run = dir.run(NonInteractive::Keep, &Scripted);
        run.resolve(&a, "hooks", &sha("a incoming")).unwrap();
        run.resolve(&b, "hooks", &sha("b incoming")).unwrap_err();

        assert!(!dir.store_path().exists());
    }

    #[test]
    fn a_run_without_answers_writes_no_choices_file() {
        let dir = MemoryDir::new("conflict-clean-");

        dir.run(NonInteractive::Keep, &Scripted).finish().unwrap();

        assert!(!dir.store_path().exists());
    }

    fn obsolete(path: &Path, run: &mut ConflictRun<'_>) -> Result<ObsoleteChoice> {
        run.resolve_obsolete(path, "Obsolete file", &mut |note| {
            panic!("unexpected note: {note}")
        })
    }

    fn remembered_obsolete(
        choice: ObsoleteChoice,
        content: &str,
    ) -> Option<Remembered<ObsoleteChoice>> {
        Some(Remembered {
            choice,
            sha256: sha(content),
        })
    }

    #[test]
    fn every_keep_or_delete_option_parses_to_its_choice() {
        let parsed: Vec<_> = keep_or_delete_options()
            .iter()
            .map(|answer| keep_or_delete_answer(answer))
            .collect();

        assert_eq!(
            parsed,
            [
                (ObsoleteChoice::Keep, false),
                (ObsoleteChoice::Delete, false),
                (ObsoleteChoice::Keep, true),
                (ObsoleteChoice::Delete, true),
            ]
        );
    }

    #[test]
    #[serial]
    fn obsolete_answers_are_recorded_in_the_obsolete_section_only() {
        let _script = prompt_script::install(&["keep", "delete"]);
        let dir = MemoryDir::new("conflict-obsolete-record-");
        let kept = dir.file("kept.md", "kept local");
        let deleted = dir.file("deleted.md", "deleted local");

        let mut run = dir.run(BAIL, &Scripted);
        let first = obsolete(&kept, &mut run).unwrap();
        let second = obsolete(&deleted, &mut run).unwrap();
        fs::remove_file(&deleted).unwrap();
        run.finish().unwrap();

        assert_eq!(first, ObsoleteChoice::Keep);
        assert_eq!(second, ObsoleteChoice::Delete);
        assert_eq!(
            dir.remembered_obsolete(&kept),
            remembered_obsolete(ObsoleteChoice::Keep, "kept local")
        );
        assert_eq!(
            dir.remembered_obsolete(&deleted),
            remembered_obsolete(ObsoleteChoice::Delete, "deleted local")
        );
        assert_eq!(dir.remembered(&kept), None);
        assert_eq!(dir.remembered(&deleted), None);
    }

    #[test]
    #[serial]
    fn a_blanket_obsolete_answer_records_every_file_it_covers() {
        let _script = prompt_script::install(&[&prompt_script::keep_or_delete_option(
            ObsoleteChoice::Delete,
            true,
        )]);
        let dir = MemoryDir::new("conflict-obsolete-blanket-");
        let a = dir.file("a.md", "a local");
        let b = dir.file("b.md", "b local");

        let mut run = dir.run(BAIL, &Scripted);
        let choices = [&a, &b].map(|path| obsolete(path, &mut run).unwrap());
        run.finish().unwrap();

        assert_eq!(choices, [ObsoleteChoice::Delete, ObsoleteChoice::Delete]);
        assert_eq!(prompt_script::prompts_asked(), 1);
        assert_eq!(
            dir.remembered_obsolete(&a),
            remembered_obsolete(ObsoleteChoice::Delete, "a local")
        );
        assert_eq!(
            dir.remembered_obsolete(&b),
            remembered_obsolete(ObsoleteChoice::Delete, "b local")
        );
    }

    /// Conflicts and obsolete files share the one question about
    /// remembered answers, whichever of them comes first.
    #[test]
    #[serial]
    fn conflicts_and_obsolete_files_share_the_remembered_choices_question() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();
        let dir = MemoryDir::new("conflict-obsolete-shared-");
        let gone = dir.file("gone.md", "gone local");
        let hook = dir.file("hook.sh", "hook local");
        dir.remember_obsolete(&gone, ObsoleteChoice::Delete, &sha("gone local"));
        dir.remember(&hook, ConflictAction::Keep, &sha("hook local"));
        let prompter =
            ScriptedPrompter::new(vec![PromptAnswer::Selected("use previous choices".into())]);

        let mut run = dir.run(BAIL, &prompter);
        let choice = obsolete(&gone, &mut run).unwrap();
        let action = run.resolve(&hook, "hooks", &sha("hook v2")).unwrap();
        run.finish().unwrap();

        assert_eq!(choice, ObsoleteChoice::Delete);
        assert_eq!(action, ConflictAction::Keep);
        let requests = prompter.requests();
        assert_eq!(requests.len(), 1);
        assert!(
            requests[0]
                .question
                .contains(&format!("(first: {})", config_relative_key(&gone))),
            "{}",
            requests[0].question
        );
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn a_reused_obsolete_answer_prints_its_line_and_records_nothing_new() {
        let _script = prompt_script::install_non_interactive();
        let dir = MemoryDir::new("conflict-obsolete-reuse-");
        let kept = dir.file("kept.md", "kept local");
        let deleted = dir.file("deleted.md", "deleted local");
        dir.remember_obsolete(&kept, ObsoleteChoice::Keep, &sha("kept local"));
        dir.remember_obsolete(&deleted, ObsoleteChoice::Delete, &sha("deleted local"));
        let saved_store = fs::read_to_string(dir.store_path()).unwrap();

        let (saved, mut reader) = crate::testing::capture_stdout();
        let mut run = dir.run(BAIL, &Scripted);
        let choices = [&kept, &deleted].map(|path| obsolete(path, &mut run).unwrap());
        drop(saved);
        fs::remove_file(&deleted).unwrap();
        run.finish().unwrap();
        let out = crate::testing::read_all(&mut reader);

        assert_eq!(choices, [ObsoleteChoice::Keep, ObsoleteChoice::Delete]);
        assert_eq!(
            out.lines().collect::<Vec<_>>(),
            [
                format!("kept {} (remembered choice)", config_relative_key(&kept)),
                format!(
                    "deleted {} (remembered choice)",
                    config_relative_key(&deleted)
                ),
            ]
        );
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(fs::read_to_string(dir.store_path()).unwrap(), saved_store);
    }

    #[test]
    #[serial]
    fn keep_replace_and_keep_delete_memories_never_answer_each_other() {
        let _script = prompt_script::install_non_interactive();
        let dir = MemoryDir::new("conflict-obsolete-cross-");
        let replaced = dir.file("replaced.md", "replaced local");
        let deleted = dir.file("deleted.sh", "deleted local");
        dir.remember(&replaced, ConflictAction::Replace, &sha("replaced local"));
        dir.remember_obsolete(&deleted, ObsoleteChoice::Delete, &sha("deleted local"));

        let mut run = dir.run(NonInteractive::Keep, &Scripted);
        let choice = obsolete(&replaced, &mut run).unwrap();
        let action = run.resolve(&deleted, "hooks", &sha("incoming")).unwrap();
        run.finish().unwrap();

        assert_eq!(choice, ObsoleteChoice::Keep);
        assert_eq!(action, ConflictAction::Keep);
        assert_eq!(dir.remembered_obsolete(&replaced), None);
        assert_eq!(dir.remembered(&deleted), None);
    }

    /// An edited file is asked about again; with nobody to ask it is kept
    /// and the stale answer stays as it was.
    #[test]
    #[serial]
    fn an_edited_obsolete_file_ignores_its_remembered_answer() {
        let dir = MemoryDir::new("conflict-obsolete-stale-");
        let path = dir.file("gone.md", "edited since");
        dir.remember_obsolete(&path, ObsoleteChoice::Delete, &sha("as answered"));

        {
            let _script = prompt_script::install_non_interactive();
            let mut run = dir.run(BAIL, &Scripted);
            assert_eq!(obsolete(&path, &mut run).unwrap(), ObsoleteChoice::Keep);
            run.finish().unwrap();
        }
        assert_eq!(
            dir.remembered_obsolete(&path),
            remembered_obsolete(ObsoleteChoice::Delete, "as answered")
        );

        let _script = prompt_script::install(&["keep"]);
        let mut run = dir.run(BAIL, &Scripted);
        assert_eq!(obsolete(&path, &mut run).unwrap(), ObsoleteChoice::Keep);
        run.finish().unwrap();
        assert_eq!(prompt_script::prompts_asked(), 1);
        assert_eq!(
            dir.remembered_obsolete(&path),
            remembered_obsolete(ObsoleteChoice::Keep, "edited since")
        );
    }

    #[test]
    #[serial]
    fn a_forced_keep_beats_a_remembered_delete_and_records_nothing() {
        let _script = prompt_script::install(&[]);
        let dir = MemoryDir::new("conflict-obsolete-forced-");
        let path = dir.file("gone.md", "local");
        dir.remember_obsolete(&path, ObsoleteChoice::Delete, &sha("local"));

        let mut run = ConflictRun::forced(ConflictAction::Keep, &Scripted);
        let choice = obsolete(&path, &mut run).unwrap();
        run.finish().unwrap();

        assert_eq!(choice, ObsoleteChoice::Keep);
        assert_eq!(prompt_script::prompts_asked(), 0);
        assert_eq!(
            dir.remembered_obsolete(&path),
            remembered_obsolete(ObsoleteChoice::Delete, "local")
        );
    }

    /// Closing the question keeps this file and every later one, and
    /// nothing is recorded.
    #[test]
    #[serial]
    fn an_unanswered_obsolete_question_keeps_everything_and_records_nothing() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install(&[]);
        let dir = MemoryDir::new("conflict-obsolete-cancel-");
        let first = dir.file("first.md", "first local");
        let later = dir.file("later.md", "later local");
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);
        let mut notes = Vec::new();
        let mut note = |note: &str| notes.push(note.to_string());

        let mut run = dir.run(BAIL, &prompter);
        let choices = [&first, &later].map(|path| {
            run.resolve_obsolete(path, "Obsolete file", &mut note)
                .unwrap()
        });
        run.finish().unwrap();

        assert_eq!(choices, [ObsoleteChoice::Keep, ObsoleteChoice::Keep]);
        assert_eq!(
            notes,
            ["Kept the obsolete files: the question was cancelled."]
        );
        assert_eq!(prompter.requests().len(), 1);
        assert!(!dir.store_path().exists());
    }

    /// Two obsolete files with valid remembered deletes, resolved through a
    /// run whose remembered-choices question gets `prompter`'s reply.
    fn obsolete_after_the_reuse_question(
        label: &str,
        prompter: &dyn Prompter,
    ) -> (Result<Vec<ObsoleteChoice>>, Vec<String>, bool) {
        let dir = MemoryDir::new(label);
        let first = dir.file("first.md", "first local");
        let later = dir.file("later.md", "later local");
        dir.remember_obsolete(&first, ObsoleteChoice::Delete, &sha("first local"));
        dir.remember_obsolete(&later, ObsoleteChoice::Delete, &sha("later local"));
        let saved_store = fs::read_to_string(dir.store_path()).unwrap();
        let mut notes = Vec::new();
        let mut note = |note: &str| notes.push(note.to_string());

        let mut run = dir.run(BAIL, prompter);
        let choices = [&first, &later]
            .into_iter()
            .map(|path| run.resolve_obsolete(path, "Obsolete file", &mut note))
            .collect::<Result<Vec<_>>>()
            .and_then(|choices| run.finish().map(|()| choices));

        let untouched = fs::read_to_string(dir.store_path()).unwrap() == saved_store;
        (choices, notes, untouched)
    }

    /// The update is already written when obsolete files are reached, so
    /// closing the remembered-choices question there keeps the files
    /// rather than failing the update.
    #[test]
    #[serial]
    fn a_cancelled_remembered_choices_question_keeps_the_obsolete_files() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install(&[]);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Cancelled]);

        let (choices, notes, untouched) =
            obsolete_after_the_reuse_question("conflict-obsolete-reuse-cancel-", &prompter);

        assert_eq!(
            choices.unwrap(),
            [ObsoleteChoice::Keep, ObsoleteChoice::Keep]
        );
        assert_eq!(
            notes,
            ["Kept the obsolete files: the question was cancelled."]
        );
        assert_eq!(prompter.requests().len(), 1);
        assert!(untouched);
    }

    #[cfg(unix)]
    #[test]
    #[serial]
    fn a_headless_remembered_choices_question_keeps_the_obsolete_files() {
        let _tui_on = crate::tui::OwnerGuard::tui_for_test();

        let (choices, notes, untouched) = obsolete_after_the_reuse_question(
            "conflict-obsolete-reuse-headless-",
            &HeadlessPrompter,
        );

        assert_eq!(
            choices.unwrap(),
            [ObsoleteChoice::Keep, ObsoleteChoice::Keep]
        );
        assert_eq!(notes, ["Kept the obsolete files: nobody could be asked."]);
        assert!(untouched);
    }

    #[test]
    #[serial]
    fn an_interrupted_remembered_choices_question_stops_the_obsolete_files() {
        let _tui_off = crate::tui::OwnerGuard::shell_for_test();
        let _script = prompt_script::install(&[]);
        let prompter = ScriptedPrompter::new(vec![PromptAnswer::Interrupted]);

        let (choices, notes, untouched) =
            obsolete_after_the_reuse_question("conflict-obsolete-reuse-interrupt-", &prompter);

        let err = choices.unwrap_err();
        assert!(PromptCancelled::interrupted(&err), "{err:#}");
        assert!(notes.is_empty(), "{notes:?}");
        assert!(untouched);
    }
}
