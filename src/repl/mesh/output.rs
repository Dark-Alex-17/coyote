use super::*;

use crate::config::AppState;
use std::cell::Cell;

/// Runs `work` with the output sink the caller's task has, if any: a spawned task does
/// not inherit it.
pub(super) async fn with_output_of_caller<F: Future>(
    output: Option<Arc<parking_lot::Mutex<String>>>,
    work: F,
) -> F::Output {
    match output {
        Some(output) => OUTPUT.scope(output, work).await,
        None => work.await,
    }
}

/// Appends `text` as a line to the output sink and returns true, when one is set.
fn collected(text: &str) -> bool {
    OUTPUT
        .try_with(|output| {
            let mut output = output.lock();
            output.push_str(text);
            output.push('\n');
        })
        .is_ok()
}

/// Asks the human when nothing already said yes: `flag_given` skips the prompt, the
/// full-screen UI asks through `prompter` as a dialog, no terminal on stdin is an
/// error naming the flag rather than a hang, and any prompt failure or cancel (Esc,
/// Ctrl-C, EOF, a broken terminal) counts as no.
pub(crate) fn confirm_or_flag(
    prompter: &dyn Prompter,
    question: &str,
    flag: &str,
    flag_given: bool,
) -> Result<bool> {
    confirm_or_flag_showing(prompter, question, None, flag, flag_given)
}

/// `confirm_or_flag` after printing `preview`. The full-screen UI shows a command's
/// output only once it returns, so the dialog carries `preview` as its help.
pub(super) fn confirm_preview_or_flag(
    prompter: &dyn Prompter,
    preview: &str,
    question: &str,
    flag: &str,
    flag_given: bool,
) -> Result<bool> {
    confirm_or_flag_showing(prompter, question, Some(preview), flag, flag_given)
}

/// `confirm_preview_or_flag` for a verb that takes no confirming flag: with no terminal
/// on stdin the error names none.
pub(super) fn confirm_preview(
    prompter: &dyn Prompter,
    preview: &str,
    question: &str,
) -> Result<bool> {
    confirm_showing(prompter, question, Some(preview), None, false, false)
}

/// `confirm_or_flag` for a question whose prompt starts on yes; a cancelled or failed
/// prompt still counts as no.
pub(super) fn confirm_yes_or_flag(
    prompter: &dyn Prompter,
    question: &str,
    flag: &str,
    flag_given: bool,
) -> Result<bool> {
    confirm_showing(prompter, question, None, Some(flag), flag_given, true)
}

pub(super) fn confirm_or_flag_showing(
    prompter: &dyn Prompter,
    question: &str,
    preview: Option<&str>,
    flag: &str,
    flag_given: bool,
) -> Result<bool> {
    confirm_showing(prompter, question, preview, Some(flag), flag_given, false)
}

fn confirm_showing(
    prompter: &dyn Prompter,
    question: &str,
    preview: Option<&str>,
    flag: Option<&str>,
    flag_given: bool,
    default: bool,
) -> Result<bool> {
    #[cfg(test)]
    if prompt_script::forced_tty().is_some() {
        return confirm_on_terminal(question, flag, flag_given, default);
    }
    if !flag_given && crate::tui::active() {
        let answer = match preview {
            Some(preview) => crate::prompt::confirm_with_help(prompter, question, default, preview),
            None => crate::prompt::confirm(prompter, question, default),
        };
        return Ok(answer.unwrap_or_else(|err| {
            // The question can carry a peer's name, which mesh log lines never do.
            debug!(
                "mesh confirmation read as no: {}",
                redact_hashes(&format!("{err:#}"))
            );
            false
        }));
    }
    confirm_on_terminal(question, flag, flag_given, default)
}

fn confirm_on_terminal(
    question: &str,
    flag: Option<&str>,
    flag_given: bool,
    default: bool,
) -> Result<bool> {
    // A test never opens a prompt on the terminal it was started from.
    let (stdin_is_tty, prompter) = terminal_prompter(!cfg!(test) && std::io::stdin().is_terminal());
    let ask = |question: &str| {
        let req = PromptRequest {
            default: Some(serde_json::json!(default)),
            ..PromptRequest::new(PromptAction::Confirm, question, Origin::detached())
        };
        match ask_on_terminal(prompter.as_ref(), req) {
            Some(PromptAnswer::Confirmed(yes)) => Some(yes),
            _ => None,
        }
    };
    match flag {
        Some(flag) => confirm_or_flag_with(question, flag, flag_given, stdin_is_tty, ask),
        None => confirm_without_flag_with(question, stdin_is_tty, ask),
    }
}

/// The prompter a `.mesh` question is drawn by when the full-screen UI does not take it,
/// with whether stdin is a terminal: `stdin_is_tty`, unless a test script forces it.
/// Never the caller's prompter, which a headless run seats as one that refuses.
#[expect(
    clippy::disallowed_methods,
    reason = "the REPL's terminal; every caller checks for the full-screen UI first"
)]
fn terminal_prompter(stdin_is_tty: bool) -> (bool, Box<dyn Prompter>) {
    #[cfg(test)]
    if let Some(forced_tty) = prompt_script::forced_tty() {
        return (forced_tty, Box::new(prompt_script::Scripted));
    }
    (
        stdin_is_tty,
        Box::new(crate::prompt::InquirePrompter::new(Default::default())),
    )
}

/// Asks `prompter` directly rather than through `crate::prompt::ask`: a terminal
/// question publishes no prompt events. A failed prompt is `None`.
fn ask_on_terminal(prompter: &dyn Prompter, req: PromptRequest) -> Option<PromptAnswer> {
    prompter.prompt(req).ok()
}

pub(crate) fn confirm_or_flag_with(
    question: &str,
    flag: &str,
    flag_given: bool,
    stdin_is_tty: bool,
    prompt: impl FnOnce(&str) -> Option<bool>,
) -> Result<bool> {
    if flag_given {
        return Ok(true);
    }
    if !stdin_is_tty {
        return Err(NoTerminal(format!(
            "{question} Standard input is not a terminal, so there is no prompt to answer; pass {flag} to confirm."
        ))
        .into());
    }
    Ok(prompt(question).unwrap_or(false))
}

pub(super) fn confirm_without_flag_with(
    question: &str,
    stdin_is_tty: bool,
    prompt: impl FnOnce(&str) -> Option<bool>,
) -> Result<bool> {
    if !stdin_is_tty {
        bail!("{question} Standard input is not a terminal, so there is no prompt to answer.");
    }
    Ok(prompt(question).unwrap_or(false))
}

/// A confirmation refused because stdin is not a terminal, typed so a verb that no flag
/// can confirm tells it apart from a prompt that failed.
#[derive(Debug)]
pub(crate) struct NoTerminal(String);

impl std::fmt::Display for NoTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for NoTerminal {}

pub(crate) const ANSWER_PROMPT: &str = "Your answer:";

/// Asks for the answer to `id` when none came on the line: no terminal on stdin is an
/// error naming the one-line form rather than a hang, and an empty or cancelled prompt
/// (Esc, Ctrl-C, EOF) is `None`.
pub(super) fn prompt_answer_text(route: AnswerRoute, id: &str) -> Result<Option<String>> {
    #[cfg(test)]
    if prompt_script::forced_tty().is_some() {
        return answer_text_on_terminal(route, id);
    }
    if crate::tui::active() {
        let (group, verb) = route.command();
        bail!(
            "`.mesh {group} {verb} {id}` needs the text to send, and the full-screen UI cannot ask for it yet; pass it on the line: `.mesh {group} {verb} {id} \"<text>\"`."
        );
    }
    answer_text_on_terminal(route, id)
}

fn answer_text_on_terminal(route: AnswerRoute, id: &str) -> Result<Option<String>> {
    let (stdin_is_tty, prompter) = terminal_prompter(std::io::stdin().is_terminal());
    prompt_answer_text_with(route, id, stdin_is_tty, |question| {
        let req = PromptRequest::new(PromptAction::Input, question, Origin::detached());
        match ask_on_terminal(prompter.as_ref(), req) {
            Some(PromptAnswer::Text(text)) => Some(text),
            _ => None,
        }
    })
}

pub(super) fn prompt_answer_text_with(
    route: AnswerRoute,
    id: &str,
    stdin_is_tty: bool,
    prompt: impl FnOnce(&str) -> Option<String>,
) -> Result<Option<String>> {
    if !stdin_is_tty {
        let (group, verb) = route.command();
        bail!(
            "{NO_TERMINAL_ANSWER_LEAD}{group} {verb} {id}{NO_TERMINAL_ANSWER_MIDDLE}{group} {verb} {id}{NO_TERMINAL_ANSWER_TAIL}"
        );
    }
    Ok(prompt(ANSWER_PROMPT)
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty()))
}

pub(crate) const NO_TERMINAL_ANSWER_LEAD: &str = "`.mesh ";
pub(crate) const NO_TERMINAL_ANSWER_MIDDLE: &str = "` needs the text to send, and standard input is not a terminal, so there is no prompt to type it into; pass it on the line: `.mesh ";
pub(crate) const NO_TERMINAL_ANSWER_TAIL: &str = " \"<text>\"`.";

/// A closed menu for a `.mesh` verb whose argument was left off the line. `group` and
/// `verb` name the command whose usage is printed when there is no terminal to ask on.
pub(crate) struct Pick<'a> {
    pub(crate) group: &'a str,
    pub(crate) verb: &'a str,
    pub(crate) question: &'a str,
    pub(crate) options: Vec<String>,
    pub(crate) help: Option<String>,
}

/// Asks the human to choose one of `pick.options`: Esc is `None`, while Ctrl-C and a
/// failing prompter are errors, so the command stops. With no terminal on stdin the
/// verb's usage is printed and nothing is asked, which keeps a script that leaves the
/// argument off seeing what it always saw.
pub(crate) fn pick_one(prompter: &dyn Prompter, pick: Pick<'_>) -> Result<Option<String>> {
    #[cfg(test)]
    if prompt_script::forced_tty().is_some() {
        return pick_on_terminal(pick);
    }
    if crate::tui::active() {
        let answer = crate::prompt::ask(prompter, pick_request(&pick)?)?;
        return picked(answer, &pick.options);
    }
    pick_on_terminal(pick)
}

/// Whether a `.mesh` verb can ask at all: the full-screen UI, or a terminal on stdin.
pub(super) fn can_ask() -> bool {
    #[cfg(test)]
    if let Some(forced_tty) = prompt_script::forced_tty() {
        return forced_tty;
    }
    crate::tui::active() || (!cfg!(test) && std::io::stdin().is_terminal())
}

fn pick_on_terminal(pick: Pick<'_>) -> Result<Option<String>> {
    // A test never opens a prompt on the terminal it was started from.
    let (stdin_is_tty, prompter) = terminal_prompter(!cfg!(test) && std::io::stdin().is_terminal());
    pick_one_with(pick, stdin_is_tty, |req| prompter.prompt(req))
}

pub(super) fn pick_one_with(
    pick: Pick<'_>,
    stdin_is_tty: bool,
    prompt: impl FnOnce(PromptRequest) -> Result<PromptAnswer>,
) -> Result<Option<String>> {
    if !stdin_is_tty {
        MeshOutput.usage(pick.group, pick.verb);
        return Ok(None);
    }
    let answer = prompt(pick_request(&pick)?)?;
    picked(answer, &pick.options)
}

fn pick_request(pick: &Pick<'_>) -> Result<PromptRequest> {
    if pick.options.is_empty() {
        bail!("'{}' has no options to choose from", pick.question);
    }
    Ok(PromptRequest {
        options: pick.options.clone(),
        closed: true,
        help: pick.help.clone(),
        ..PromptRequest::new(PromptAction::Select, pick.question, Origin::detached())
    })
}

fn picked(answer: PromptAnswer, options: &[String]) -> Result<Option<String>> {
    let choice = match answer {
        PromptAnswer::Cancelled => return Ok(None),
        answer => answer.into_selected()?,
    };
    if !options.contains(&choice) {
        bail!("'{choice}' is not one of the offered options");
    }
    Ok(Some(choice))
}

/// A free-text question for a `.mesh` verb, the open sibling of [`Pick`].
pub(crate) struct Typed<'a> {
    pub(crate) group: &'a str,
    pub(crate) verb: &'a str,
    pub(crate) question: &'a str,
    pub(crate) help: Option<String>,
}

/// Asks the human to type an answer, handed back as typed: Esc is `None` and an empty
/// answer is `Some("")`. Ctrl-C, a failing prompter and no terminal behave as in
/// [`pick_one`].
pub(crate) fn type_one(prompter: &dyn Prompter, typed: Typed<'_>) -> Result<Option<String>> {
    #[cfg(test)]
    if prompt_script::forced_tty().is_some() {
        return type_on_terminal(typed);
    }
    if crate::tui::active() {
        return typed_text(crate::prompt::ask(prompter, type_request(&typed))?);
    }
    type_on_terminal(typed)
}

fn type_on_terminal(typed: Typed<'_>) -> Result<Option<String>> {
    // A test never opens a prompt on the terminal it was started from.
    let (stdin_is_tty, prompter) = terminal_prompter(!cfg!(test) && std::io::stdin().is_terminal());
    type_one_with(typed, stdin_is_tty, |req| prompter.prompt(req))
}

pub(super) fn type_one_with(
    typed: Typed<'_>,
    stdin_is_tty: bool,
    prompt: impl FnOnce(PromptRequest) -> Result<PromptAnswer>,
) -> Result<Option<String>> {
    if !stdin_is_tty {
        MeshOutput.usage(typed.group, typed.verb);
        return Ok(None);
    }
    typed_text(prompt(type_request(&typed))?)
}

fn type_request(typed: &Typed<'_>) -> PromptRequest {
    PromptRequest {
        help: typed.help.clone(),
        ..PromptRequest::new(PromptAction::Input, typed.question, Origin::detached())
    }
}

fn typed_text(answer: PromptAnswer) -> Result<Option<String>> {
    match answer {
        PromptAnswer::Cancelled => Ok(None),
        answer => answer.into_text().map(Some),
    }
}

pub(crate) fn colour_allowed(stream_is_tty: bool, no_color: bool) -> bool {
    stream_is_tty && !no_color
}

/// `NO_COLOR` goes through the shared `utils` parse, so `.mesh` output honours it exactly
/// as the rest of the binary does.
fn err_text_coloured() -> bool {
    colour_allowed(
        std::io::stderr().is_terminal(),
        crate::utils::no_color_env_set(),
    )
}

/// Every `.mesh` table: the preset `.list agents` and the other asset listings use, so
/// the mesh verbs look like the rest of the REPL. comfy-table sizes a dynamic table to
/// the terminal, which it finds by asking whether stdout is a tty; the test harness
/// leaves fd 1 a tty while capturing output, so an interactive `cargo test` would get the
/// developer's window width. Tests therefore force the no-tty path, where the table falls
/// back to content-width columns, and the snapshots are stable.
pub(super) fn mesh_table(header: &[&str]) -> comfy_table::Table {
    let mut table = crate::config::asset_table(header);
    if cfg!(test) {
        table.force_no_tty();
    }
    table
}

/// Prints `text` with its command hints in the live prefix, as the human types them.
pub(crate) fn out_text(text: &str) {
    MeshOutput.say(text);
}

/// `out_text` that returns the text as printed, for a dialog that repeats it.
pub(super) fn out_text_shown(text: &str) -> String {
    let shown = live_prefix().render_hints(text).into_owned();
    out_path_text(&shown);
    shown
}

pub(crate) fn err_text(text: &str) {
    MeshOutput.warn(text);
}

/// Prints `text` byte for byte, for lines that carry a path or a share pattern: a hint
/// rewrite would turn the file `.vault/key` into `/vault/key`, since `.vault` is also a
/// command.
pub(crate) fn out_path_text(text: &str) {
    if collected(text) {
        return;
    }
    #[cfg(test)]
    capture::push(capture::Stream::Out, text);
    println!("{text}");
}

/// The stderr twin of `out_path_text`.
pub(crate) fn err_path_text(text: &str) {
    if collected(text) {
        return;
    }
    #[cfg(test)]
    capture::push(capture::Stream::Err, text);
    if err_text_coloured() {
        eprintln!("{}", nu_ansi_term::Color::Yellow.paint(text));
    } else {
        eprintln!("{text}");
    }
}

/// Prints `.mesh` output with its frame runs spelled in the live prefix; peer runs stay as
/// the peer wrote them.
#[derive(Clone, Copy)]
pub(crate) struct MeshOutput;

impl MeshOutput {
    pub(crate) fn say(self, text: impl Into<NoticeText>) {
        out_path_text(&text.into().render(live_prefix()));
    }

    pub(crate) fn warn(self, text: impl Into<NoticeText>) {
        err_path_text(&text.into().render(live_prefix()));
    }

    pub(crate) fn usage(self, group: &str, verb: &str) {
        self.say(render_verb_help(group, verb));
        let _ = USAGE_PRINTED.try_with(|printed| printed.set(true));
    }
}

/// What a `.mesh` command came to, which decides whether the full-screen UI shows a
/// tip under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum VerbOutcome {
    Ran,
    /// It printed its usage instead of acting.
    Usage,
    Failed,
}

tokio::task_local! {
    static USAGE_PRINTED: Cell<bool>;
    /// What the last `.mesh` line came to, for a caller that sees only what the REPL
    /// line returned.
    static LAST_VERB_OUTCOME: Cell<Option<VerbOutcome>>;
    /// Set while `capture_core` collects, whose caller shows the result alone.
    static DROPS_PROGRESS: ();
}

/// Runs a command's handler and tells `Usage` from `Ran` by whether it printed its
/// usage through `MeshOutput::usage`. An error passes through. The handler's future
/// goes on the heap: inline it would grow every future that awaits a `.mesh` line
/// past the stack the tests give it.
pub(super) fn noting_usage(
    verb: impl Future<Output = Result<()>>,
) -> impl Future<Output = Result<VerbOutcome>> {
    let verb = Box::pin(verb);
    USAGE_PRINTED.scope(Cell::new(false), async move {
        verb.await?;
        Ok(if USAGE_PRINTED.try_with(Cell::get).unwrap_or(false) {
            VerbOutcome::Usage
        } else {
            VerbOutcome::Ran
        })
    })
}

/// Runs `work` and returns, beside its output, what the last `.mesh` line it ran came
/// to; `None` when it ran none.
pub(crate) async fn with_verb_outcome<F: Future>(work: F) -> (F::Output, Option<VerbOutcome>) {
    LAST_VERB_OUTCOME
        .scope(Cell::new(None), async {
            let output = work.await;
            (output, LAST_VERB_OUTCOME.try_with(Cell::get).ok().flatten())
        })
        .await
}

/// Reports `outcome` to the `with_verb_outcome` around this task; the plain REPL has
/// none, and nothing happens.
pub(crate) fn record_verb_outcome(outcome: VerbOutcome) {
    let _ = LAST_VERB_OUTCOME.try_with(|last| last.set(Some(outcome)));
}

/// Marks the end of a verb's progress lines. Under `capture_core` everything collected
/// so far is progress and is dropped; anywhere else a blank line sets the result apart
/// on the terminal.
pub(super) fn progress_done() {
    if DROPS_PROGRESS.try_with(|()| ()).is_ok()
        && OUTPUT.try_with(|output| output.lock().clear()).is_ok()
    {
        return;
    }
    out_text("");
}

/// Where a task spawned by a verb sends its progress lines: nowhere under
/// `capture_core`, else the terminal. A spawned task does not inherit the
/// caller's progress sink.
pub(super) fn progress_sink_of_caller() -> Arc<dyn Fn(&str) + Send + Sync> {
    if DROPS_PROGRESS.try_with(|()| ()).is_ok() {
        Arc::new(|_: &str| {})
    } else {
        Arc::new(out_path_text)
    }
}

/// Runs `work` with what it prints through `.mesh` output collected and returned
/// instead of written to fds 1 and 2. Progress lines are left out: those a verb ends
/// with `progress_done` and every `say_progress` line.
pub(crate) async fn capture_core<F: Future>(work: F) -> (String, F::Output) {
    let output = Arc::new(parking_lot::Mutex::new(String::new()));
    let result = DROPS_PROGRESS
        .scope(
            (),
            OUTPUT.scope(
                Arc::clone(&output),
                crate::mesh::with_progress(Arc::new(|_: &str| {}), work),
            ),
        )
        .await;
    (std::mem::take(&mut *output.lock()), result)
}

/// What a mesh core works with: the app's state, the abort that ends its waits, and
/// the prompter its caller asks the human through.
pub(crate) struct CoreCx<'a> {
    pub(crate) app: &'a AppState,
    pub(crate) abort: &'a AbortSignal,
    pub(crate) prompter: &'a dyn Prompter,
}

/// How the human agreed to a core's change: a plain yes, or the token a typed
/// confirmation asked for, which the core checks itself.
pub(crate) enum Consent {
    Yes,
    Token(String),
}

/// What a core reports: its text, and warnings shown apart from it.
pub(crate) struct CoreOutcome {
    pub(crate) text: NoticeText,
    pub(crate) warnings: Vec<NoticeText>,
}

impl CoreOutcome {
    pub(crate) fn empty() -> Self {
        Self {
            text: Default::default(),
            warnings: Vec::new(),
        }
    }
}

/// Prints a core's text on stdout, even an empty one, then each warning on stderr.
pub(super) fn say_outcome_always(outcome: CoreOutcome) {
    MeshOutput.say(outcome.text);
    for warning in outcome.warnings {
        MeshOutput.warn(warning);
    }
}

/// Prints a core's text, then each warning on stderr. A core whose lines all went out
/// while it ran leaves its text's plain form empty, and nothing more is printed.
pub(super) fn say_outcome_skipping_empty_plain(outcome: CoreOutcome) {
    if !outcome.text.plain().is_empty() {
        MeshOutput.say(outcome.text);
    }
    for warning in outcome.warnings {
        MeshOutput.warn(warning);
    }
}

/// Prints a core's text, then each warning on stderr. A default text is a core that has
/// nothing to add to what it printed on the way, so no blank line shows.
pub(super) fn say_outcome_skipping_default(outcome: CoreOutcome) {
    if outcome.text != NoticeText::default() {
        MeshOutput.say(outcome.text);
    }
    for warning in outcome.warnings {
        MeshOutput.warn(warning);
    }
}

/// Prints a core's warnings on stderr, then its text as one print unless it is the
/// default text.
pub(super) fn warn_then_say_outcome(outcome: CoreOutcome) {
    for warning in outcome.warnings {
        MeshOutput.warn(warning);
    }
    if outcome.text != NoticeText::default() {
        MeshOutput.say(outcome.text);
    }
}

/// `warn_then_say_outcome` for a verb that printed each line of its result on its own,
/// byte for byte.
pub(super) fn warn_then_say_outcome_lines(outcome: CoreOutcome) {
    for warning in outcome.warnings {
        MeshOutput.warn(warning);
    }
    let text = outcome.text.render(live_prefix());
    if !text.is_empty() {
        for line in text.split('\n') {
            out_path_text(line);
        }
    }
}

/// What the human is asked before a core's change: a yes or no, a dry-run preview to
/// accept, or a token to type.
pub(crate) enum Confirm {
    YesNo(NoticeText),
    Preview { token: String, text: NoticeText },
    Typed { token: String, text: NoticeText },
}

impl Confirm {
    pub(crate) fn text(&self) -> &NoticeText {
        match self {
            Confirm::YesNo(text) | Confirm::Preview { text, .. } | Confirm::Typed { text, .. } => {
                text
            }
        }
    }

    /// The consent a yes to this confirmation gives: `typed` is the token the human
    /// typed, else the confirmation's own token, which a caller that asked yes or no
    /// about the printed preview passes back.
    pub(crate) fn consent_for(self, typed: Option<String>) -> Consent {
        match self {
            Confirm::YesNo(_) => Consent::Yes,
            Confirm::Preview { token, .. } | Confirm::Typed { token, .. } => {
                Consent::Token(typed.unwrap_or(token))
            }
        }
    }

    /// The question this confirmation asks: a yes or no defaulting to no, or the
    /// token typed as the one answer accepted. A preview is a yes or no defaulting
    /// to no whose closed options carry its token, which tells a dialog it is a
    /// preview; a terminal prompter ignores the options.
    pub(crate) fn prompt_request(&self) -> PromptRequest {
        let question = self.text().render(live_prefix());
        match self {
            Confirm::YesNo(_) => PromptRequest {
                default: Some(serde_json::json!(false)),
                ..PromptRequest::new(PromptAction::Confirm, question, Origin::detached())
            },
            Confirm::Preview { token, .. } => PromptRequest {
                options: vec![token.clone()],
                closed: true,
                default: Some(serde_json::json!(false)),
                ..PromptRequest::new(PromptAction::Confirm, question, Origin::detached())
            },
            Confirm::Typed { token, .. } => PromptRequest {
                options: vec![token.clone()],
                closed: true,
                ..PromptRequest::new(PromptAction::Input, question, Origin::detached())
            },
        }
    }
}

/// Asks `confirm` through `cx.prompter`, a yes or no or the token typed, and runs
/// `core` with the consent the answer gives. A no, a cancel or an empty token runs
/// nothing and reports that nothing changed.
pub(crate) async fn confirmed<F, Fut>(
    cx: &CoreCx<'_>,
    confirm: Confirm,
    core: F,
) -> Result<CoreOutcome>
where
    F: FnOnce(Consent) -> Fut,
    Fut: Future<Output = Result<CoreOutcome>>,
{
    match asked_consent(cx, confirm)? {
        Some(consent) => core(consent).await,
        None => Ok(nothing_changed()),
    }
}

/// Asks `confirm` through `cx.prompter` and returns the consent the answer gives;
/// `None` for a no, a cancel or an empty token.
pub(crate) fn asked_consent(cx: &CoreCx<'_>, confirm: Confirm) -> Result<Option<Consent>> {
    let req = confirm.prompt_request();
    let typed = match (&confirm, crate::prompt::ask(cx.prompter, req)?) {
        (Confirm::YesNo(_) | Confirm::Preview { .. }, PromptAnswer::Confirmed(true)) => None,
        // A prompter may still answer a preview with its token typed, which the core checks.
        (Confirm::Preview { .. } | Confirm::Typed { .. }, PromptAnswer::Text(token))
            if !token.trim().is_empty() =>
        {
            Some(token.trim().to_string())
        }
        _ => return Ok(None),
    };
    Ok(Some(confirm.consent_for(typed)))
}

pub(crate) fn nothing_changed() -> CoreOutcome {
    CoreOutcome {
        text: NOTHING_CHANGED.into(),
        ..CoreOutcome::empty()
    }
}

/// Asks `question` through `cx.prompter` for a line of text, trimmed; a blank
/// answer or a cancel is `None`.
pub(crate) fn asked_text(cx: &CoreCx<'_>, question: &str) -> Result<Option<String>> {
    let req = PromptRequest::new(PromptAction::Input, question, Origin::detached());
    Ok(match crate::prompt::ask(cx.prompter, req)? {
        PromptAnswer::Text(text) if !text.trim().is_empty() => Some(text.trim().to_string()),
        _ => None,
    })
}

#[cfg(test)]
pub(crate) mod prompt_script {
    //! Scripted stand-in for the `.mesh` prompts. The inquire prompter cannot run under
    //! the test harness, so while a guard is installed `confirm_or_flag`,
    //! `prompt_answer_text`, `pick_one` and `type_one` take their terminal state from the
    //! guard and ask `Scripted`, which answers each prompt from a queue (one of yes/no
    //! answers, one of typed texts, one of select answers), or from a closure that runs
    //! while the question stands, counting and recording each prompt asked. The script
    //! is process-global: tests using it must be `#[serial]`.

    use crate::prompt::{PromptAction, PromptAnswer, PromptRequest, Prompter};
    use anyhow::Result;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const INACTIVE: usize = 0;
    const TTY: usize = 1;
    const NON_TTY: usize = 2;

    type Answerer = Arc<dyn Fn(&str) -> bool + Send + Sync>;

    static STATE: AtomicUsize = AtomicUsize::new(INACTIVE);
    static ASKED: AtomicUsize = AtomicUsize::new(0);
    static ANSWERS: Mutex<Vec<bool>> = Mutex::new(Vec::new());
    static TEXT_ANSWERS: Mutex<Vec<Option<String>>> = Mutex::new(Vec::new());
    static PICK_ANSWERS: Mutex<Vec<PromptAnswer>> = Mutex::new(Vec::new());
    static ANSWERER: Mutex<Option<Answerer>> = Mutex::new(None);
    static REQUESTS: Mutex<Vec<PromptRequest>> = Mutex::new(Vec::new());

    /// Forces a terminal on stdin and answers the prompts from `answers`, front to back;
    /// a prompt beyond the scripted answers panics.
    #[must_use]
    pub fn install(answers: &[bool]) -> ScriptGuard {
        install_with_state(TTY, answers)
    }

    /// Forces a terminal on stdin and types `answers` at the text prompts, front to
    /// back, `None` standing for a cancelled prompt; a prompt beyond them panics. Its
    /// callers start a node, which the tests only do on unix.
    #[cfg(unix)]
    #[must_use]
    pub fn install_text(answers: &[Option<&str>]) -> ScriptGuard {
        let guard = install_with_state(TTY, &[]);
        *TEXT_ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = answers
            .iter()
            .map(|answer| answer.map(str::to_string))
            .collect();
        guard
    }

    /// Forces a terminal on stdin and answers the select prompts with `answers`, front
    /// to back; a select beyond them panics.
    #[must_use]
    pub fn install_picks(answers: &[PromptAnswer]) -> ScriptGuard {
        install_picks_and_answers(answers, &[])
    }

    /// `install_picks`, with the yes/no prompts answered from `answers`, front to back.
    #[must_use]
    pub fn install_picks_and_answers(picks: &[PromptAnswer], answers: &[bool]) -> ScriptGuard {
        let guard = install_with_state(TTY, answers);
        *PICK_ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = picks.to_vec();
        guard
    }

    /// Forces a terminal on stdin and fills all three queues at once, for a verb that
    /// asks confirms, text prompts and selects in one run; each queue is read front to
    /// back and a prompt beyond its queue panics.
    #[must_use]
    pub fn install_answers(
        confirms: &[bool],
        texts: &[Option<&str>],
        picks: &[PromptAnswer],
    ) -> ScriptGuard {
        let guard = install_with_state(TTY, confirms);
        *TEXT_ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = texts
            .iter()
            .map(|answer| answer.map(str::to_string))
            .collect();
        *PICK_ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = picks.to_vec();
        guard
    }

    /// Forces a terminal on stdin and puts every question to `answer`, which runs
    /// between the verb's prompt and its write, so a test can change the state it is
    /// about to write while the question stands.
    #[must_use]
    pub fn install_answering(answer: impl Fn(&str) -> bool + Send + Sync + 'static) -> ScriptGuard {
        let guard = install_with_state(TTY, &[]);
        *ANSWERER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(answer));
        guard
    }

    /// Forces stdin to be no terminal, so the flag-naming refusal is pinned wherever the
    /// tests run.
    #[must_use]
    pub fn install_non_interactive() -> ScriptGuard {
        install_with_state(NON_TTY, &[])
    }

    fn install_with_state(state: usize, answers: &[bool]) -> ScriptGuard {
        *ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = answers.to_vec();
        TEXT_ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        PICK_ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        ANSWERER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        REQUESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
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
            TEXT_ANSWERS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            PICK_ANSWERS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
            ANSWERER
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            REQUESTS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
        }
    }

    /// Number of prompts asked since the script was installed.
    pub fn prompts_asked() -> usize {
        ASKED.load(Ordering::SeqCst)
    }

    /// The requests the scripted prompts were asked since the script was installed.
    pub fn requests() -> Vec<PromptRequest> {
        REQUESTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(super) fn forced_tty() -> Option<bool> {
        match STATE.load(Ordering::SeqCst) {
            TTY => Some(true),
            NON_TTY => Some(false),
            _ => None,
        }
    }

    /// The prompter that answers every terminal prompt from the installed script.
    #[derive(Debug)]
    pub struct Scripted;

    impl Prompter for Scripted {
        fn prompt(&self, req: PromptRequest) -> Result<PromptAnswer> {
            ASKED.fetch_add(1, Ordering::SeqCst);
            REQUESTS
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(req.clone());
            Ok(match req.action {
                PromptAction::Confirm => PromptAnswer::Confirmed(next_answer(&req.question)),
                PromptAction::Input => {
                    next_text(&req.question).map_or(PromptAnswer::Cancelled, PromptAnswer::Text)
                }
                PromptAction::Select => next_pick(&req.question),
                other => panic!(
                    "mesh prompt asked a {other:?} the script cannot answer: {}",
                    req.question
                ),
            })
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    fn next_answer(question: &str) -> bool {
        // Cloned out so arbitrary test code never runs under the lock.
        let answerer = ANSWERER
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(answer) = answerer {
            return answer(question);
        }
        let mut answers = ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            !answers.is_empty(),
            "mesh prompt asked with no scripted answer left: {question}"
        );
        answers.remove(0)
    }

    fn next_text(question: &str) -> Option<String> {
        let mut answers = TEXT_ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            !answers.is_empty(),
            "mesh text prompt asked with no scripted answer left: {question}"
        );
        answers.remove(0)
    }

    fn next_pick(question: &str) -> PromptAnswer {
        let mut answers = PICK_ANSWERS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        assert!(
            !answers.is_empty(),
            "mesh select prompt asked with no scripted answer left: {question}"
        );
        answers.remove(0)
    }
}

#[cfg(test)]
pub(crate) mod capture {
    //! Records what `out_text` and `err_text` print while a guard is installed, in order,
    //! so a test can assert what the human saw and in which sequence. Process-global like
    //! `prompt_script`: tests using it must be `#[serial]`.

    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Stream {
        Out,
        Err,
    }

    static ACTIVE: AtomicBool = AtomicBool::new(false);
    static LINES: Mutex<Vec<(Stream, String)>> = Mutex::new(Vec::new());

    #[must_use]
    pub fn install() -> CaptureGuard {
        LINES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        ACTIVE.store(true, Ordering::SeqCst);
        CaptureGuard
    }

    pub struct CaptureGuard;

    impl Drop for CaptureGuard {
        fn drop(&mut self) {
            ACTIVE.store(false, Ordering::SeqCst);
            LINES
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clear();
        }
    }

    /// Everything printed since the guard was installed, oldest first.
    pub fn lines() -> Vec<(Stream, String)> {
        LINES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// What went to stdout since the guard was installed, oldest first.
    pub fn stdout_lines() -> Vec<String> {
        lines_of(Stream::Out)
    }

    /// What went to stderr since the guard was installed, oldest first.
    pub fn stderr_lines() -> Vec<String> {
        lines_of(Stream::Err)
    }

    fn lines_of(wanted: Stream) -> Vec<String> {
        lines()
            .into_iter()
            .filter(|(stream, _)| *stream == wanted)
            .map(|(_, text)| text)
            .collect()
    }

    pub(super) fn push(stream: Stream, text: &str) {
        if !ACTIVE.load(Ordering::SeqCst) {
            return;
        }
        LINES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((stream, text.to_string()));
    }

    /// Runs `.mesh <line>` in a REPL context on `app` and returns what it printed, one
    /// line per print, for callers outside the REPL that have no context of their own.
    #[cfg(unix)]
    pub async fn run_line(app: &std::sync::Arc<crate::config::AppState>, line: &str) -> String {
        assert!(
            ACTIVE.load(Ordering::SeqCst),
            "run_line reads what capture recorded; install it first"
        );
        let mut ctx = crate::config::RequestContext::new(
            std::sync::Arc::clone(app),
            crate::config::WorkingMode::Repl,
        );
        let before = LINES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len();
        Box::pin(super::run(
            &mut ctx,
            crate::utils::create_abort_signal(),
            Some(line),
        ))
        .await
        .unwrap_or_else(|err| panic!(".mesh {line} failed: {err}"));
        LINES
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())[before..]
            .iter()
            .map(|(_, text)| text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

#[cfg(test)]
mod tests;
