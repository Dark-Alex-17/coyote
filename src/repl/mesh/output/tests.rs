use super::*;

#[test]
fn flag_given_confirms_without_prompting() {
    for tty in [true, false] {
        let ok = confirm_or_flag_with("Go?", "--yes", true, tty, |_| {
            panic!("the prompt must not run")
        })
        .unwrap();
        assert!(ok);
    }
}

#[test]
fn no_terminal_and_no_flag_is_an_error_naming_the_flag() {
    let err = confirm_or_flag_with("Go?", "--yes", false, false, |_| Some(true))
        .unwrap_err()
        .to_string();
    assert!(err.contains("--yes"), "{err}");
    assert!(err.contains("not a terminal"), "{err}");
    assert!(err.starts_with("Go?"), "{err}");
}

#[test]
fn no_terminal_without_a_flag_is_an_error_naming_no_flag() {
    let err = confirm_without_flag_with("Go?", false, |_| Some(true))
        .unwrap_err()
        .to_string();
    assert!(!err.contains("--"), "{err}");
    assert!(err.contains("not a terminal"), "{err}");
    assert!(err.starts_with("Go?"), "{err}");
    assert!(confirm_without_flag_with("Go?", true, |_| Some(true)).unwrap());
    assert!(!confirm_without_flag_with("Go?", true, |_| None).unwrap());
}

#[test]
fn a_terminal_answer_is_taken_as_given() {
    assert!(confirm_or_flag_with("Go?", "--yes", false, true, |_| Some(true)).unwrap());
    assert!(!confirm_or_flag_with("Go?", "--yes", false, true, |_| Some(false)).unwrap());
}

#[test]
fn an_interrupted_prompt_counts_as_no() {
    assert!(!confirm_or_flag_with("Go?", "--yes", false, true, |_| None).unwrap());
}

#[test]
#[serial_test::serial]
fn under_the_tui_a_given_flag_confirms_without_asking() {
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    assert!(confirm_or_flag(&scripted, "Go?", "--yes", true).unwrap());
    assert!(scripted.requests().is_empty());
}

/// With the TUI off the prompter is never asked: the question is the terminal's, and
/// with no terminal on stdin it is refused naming the flag.
#[test]
#[serial_test::serial]
fn without_the_tui_the_prompter_is_never_asked() {
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    let err = confirm_or_flag(&scripted, "Go?", "--yes", false)
        .unwrap_err()
        .to_string();
    assert!(scripted.requests().is_empty());
    assert!(
        err.starts_with("Go? Standard input is not a terminal"),
        "{err}"
    );
    assert!(err.ends_with("pass --yes to confirm."), "{err}");
}

/// Under the TUI the question is a confirm through the prompter, and only a yes
/// confirms: a no, Esc, Ctrl-C or a failing prompter is a no, never an error.
#[test]
#[serial_test::serial]
fn under_the_tui_the_prompter_asks_and_only_a_yes_confirms() {
    use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    for (answer, confirmed) in [
        (PromptAnswer::Confirmed(true), true),
        (PromptAnswer::Confirmed(false), false),
        (PromptAnswer::Cancelled, false),
        (PromptAnswer::Interrupted, false),
    ] {
        let scripted = ScriptedPrompter::new(vec![answer.clone()]);
        assert_eq!(
            confirm_or_flag(&scripted, "Send the bulletin?", "--yes", false).unwrap(),
            confirmed,
            "{answer:?}"
        );
        let [req] = scripted.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Confirm);
        assert_eq!(req.question, "Send the bulletin?");
    }
    let failing = ScriptedPrompter::failing("the terminal went away");
    assert!(!confirm_or_flag(&failing, "Go?", "--yes", false).unwrap());
}

#[test]
#[serial_test::serial]
fn a_scripted_non_terminal_refuses_the_confirm_without_asking() {
    let _script = prompt_script::install_non_interactive();
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    let err = confirm_or_flag(&scripted, "Go?", "--yes", false)
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "Go? Standard input is not a terminal, so there is no prompt to answer; pass --yes to confirm."
    );
    assert_eq!(prompt_script::prompts_asked(), 0);
    assert!(confirm_or_flag(&scripted, "Go?", "--yes", true).unwrap());
    assert_eq!(prompt_script::prompts_asked(), 0);
    assert!(scripted.requests().is_empty());
}

#[test]
#[serial_test::serial]
fn a_scripted_terminal_takes_each_confirm_answer() {
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    for answer in [true, false] {
        let _script = prompt_script::install(&[answer]);
        assert_eq!(
            confirm_or_flag(&scripted, "Go?", "--yes", false).unwrap(),
            answer
        );
        assert_eq!(prompt_script::prompts_asked(), 1);
    }
    let _script = prompt_script::install(&[]);
    assert!(confirm_or_flag(&scripted, "Go?", "--yes", true).unwrap());
    assert_eq!(prompt_script::prompts_asked(), 0);
    assert!(scripted.requests().is_empty());
}

/// An installed script answers before the full-screen UI would ask its prompter.
#[test]
#[serial_test::serial]
fn a_scripted_terminal_answers_ahead_of_the_tui() {
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    let _script = prompt_script::install(&[true]);
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    assert!(confirm_or_flag(&scripted, "Go?", "--yes", false).unwrap());
    assert_eq!(prompt_script::prompts_asked(), 1);
    assert!(scripted.requests().is_empty());
}

#[test]
#[serial_test::serial]
fn the_terminal_confirm_asks_a_tool_less_confirm_defaulting_to_no() {
    use crate::prompt::PromptAction;
    let _script = prompt_script::install(&[true]);
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    assert!(confirm_or_flag(&scripted, "Send the bulletin?", "--yes", false).unwrap());
    let [req] = prompt_script::requests().try_into().unwrap();
    assert_eq!(req.action, PromptAction::Confirm);
    assert_eq!(req.question, "Send the bulletin?");
    assert_eq!(req.default, Some(serde_json::json!(false)));
    assert_eq!(req.tool, None);
    assert_eq!(req.help, None);
}

/// The terminal path asks its prompter directly, so no prompt event reaches the bus.
#[test]
#[serial_test::serial]
fn a_terminal_prompt_publishes_no_prompt_event() {
    use crate::events::{Event, RecordingSink};
    let sink = RecordingSink::install();
    let _script = prompt_script::install(&[false]);
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    let question = "terminal-confirm-q7x?";
    assert!(!confirm_or_flag(&scripted, question, "--yes", false).unwrap());
    assert_eq!(prompt_script::prompts_asked(), 1);
    let published: Vec<Event> = sink
        .drain()
        .into_iter()
        .filter(|event| {
            matches!(event, Event::PromptRequested { question: asked, .. } if asked == question)
        })
        .collect();
    assert!(published.is_empty(), "{published:?}");
}

fn access_trust_pick() -> Pick<'static> {
    Pick {
        group: "access",
        verb: "trust",
        question: "Which peer?",
        options: vec!["alpha".to_string(), "bravo".to_string()],
        help: Some("Esc leaves it".to_string()),
    }
}

/// What `MeshOutput.usage` prints for `.mesh access trust`, recorded under its own capture.
fn access_trust_usage() -> Vec<String> {
    let _cap = capture::install();
    MeshOutput.usage("access", "trust");
    capture::stdout_lines()
}

#[test]
fn the_pick_core_maps_each_answer() {
    use crate::prompt::{PromptAnswer, PromptCancelled};
    let pick = |answer: PromptAnswer| pick_one_with(access_trust_pick(), true, move |_| Ok(answer));
    assert_eq!(
        pick(PromptAnswer::Selected("bravo".to_string())).unwrap(),
        Some("bravo".to_string())
    );
    assert_eq!(pick(PromptAnswer::Cancelled).unwrap(), None);
    let err = pick(PromptAnswer::Interrupted).unwrap_err();
    assert!(PromptCancelled::interrupted(&err), "{err}");
    let err = pick(PromptAnswer::Selected("zulu".to_string())).unwrap_err();
    assert_eq!(err.to_string(), "'zulu' is not one of the offered options");
    let err = pick(PromptAnswer::NeedsHuman).unwrap_err();
    assert!(crate::prompt::NeedsHuman::caused(&err), "{err}");
}

#[test]
fn the_pick_core_passes_a_prompter_failure_on() {
    let err = pick_one_with(access_trust_pick(), true, |_| {
        Err(anyhow::anyhow!("the terminal went away"))
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "the terminal went away");
}

#[test]
fn the_pick_core_refuses_an_empty_menu_without_asking() {
    let pick = Pick {
        options: Vec::new(),
        ..access_trust_pick()
    };
    let err = pick_one_with(pick, true, |_| panic!("the prompt must not run")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "'Which peer?' has no options to choose from"
    );
}

#[test]
#[serial_test::serial]
fn the_pick_core_prints_the_usage_without_a_terminal() {
    let expected = access_trust_usage();
    assert!(!expected.is_empty());
    let _cap = capture::install();
    let picked = pick_one_with(access_trust_pick(), false, |_| {
        panic!("the prompt must not run")
    })
    .unwrap();
    assert_eq!(picked, None);
    assert_eq!(capture::stdout_lines(), expected);
}

#[test]
#[serial_test::serial]
fn a_scripted_terminal_pick_asks_a_closed_select() {
    use crate::prompt::{PromptAction, PromptAnswer};
    let _script = prompt_script::install_picks(&[PromptAnswer::Selected("alpha".to_string())]);
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    assert_eq!(
        pick_one(&scripted, access_trust_pick()).unwrap(),
        Some("alpha".to_string())
    );
    assert!(scripted.requests().is_empty());
    let [req] = prompt_script::requests().try_into().unwrap();
    assert_eq!(req.action, PromptAction::Select);
    assert_eq!(req.question, "Which peer?");
    assert_eq!(req.options, ["alpha", "bravo"]);
    assert!(req.closed);
    assert_eq!(req.help.as_deref(), Some("Esc leaves it"));
}

#[test]
#[serial_test::serial]
fn a_scripted_terminal_pick_reads_esc_as_none_and_ctrl_c_as_an_interrupt() {
    use crate::prompt::{PromptAnswer, PromptCancelled};
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    let _script = prompt_script::install_picks(&[PromptAnswer::Cancelled]);
    assert_eq!(pick_one(&scripted, access_trust_pick()).unwrap(), None);
    assert_eq!(prompt_script::prompts_asked(), 1);
    let _script = prompt_script::install_picks(&[PromptAnswer::Interrupted]);
    let err = pick_one(&scripted, access_trust_pick()).unwrap_err();
    assert!(PromptCancelled::interrupted(&err), "{err}");
    assert_eq!(prompt_script::prompts_asked(), 1);
}

#[test]
#[serial_test::serial]
fn a_scripted_non_terminal_pick_prints_the_usage_without_asking() {
    let expected = access_trust_usage();
    let _script = prompt_script::install_non_interactive();
    let _cap = capture::install();
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    assert_eq!(pick_one(&scripted, access_trust_pick()).unwrap(), None);
    assert_eq!(prompt_script::prompts_asked(), 0);
    assert!(scripted.requests().is_empty());
    assert_eq!(capture::stdout_lines(), expected);
}

#[test]
#[serial_test::serial]
fn under_the_tui_the_prompter_asks_the_pick() {
    use crate::prompt::{PromptAction, PromptAnswer, PromptCancelled, ScriptedPrompter};
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    for (answer, picked) in [
        (
            PromptAnswer::Selected("bravo".to_string()),
            Some("bravo".to_string()),
        ),
        (PromptAnswer::Cancelled, None),
    ] {
        let scripted = ScriptedPrompter::new(vec![answer.clone()]);
        assert_eq!(
            pick_one(&scripted, access_trust_pick()).unwrap(),
            picked,
            "{answer:?}"
        );
        let [req] = scripted.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Select);
        assert_eq!(req.question, "Which peer?");
        assert_eq!(req.options, ["alpha", "bravo"]);
        assert!(req.closed);
        assert_eq!(req.help.as_deref(), Some("Esc leaves it"));
    }
    let scripted = ScriptedPrompter::new(vec![PromptAnswer::Interrupted]);
    let err = pick_one(&scripted, access_trust_pick()).unwrap_err();
    assert!(PromptCancelled::interrupted(&err), "{err}");
    let failing = ScriptedPrompter::failing("the terminal went away");
    let err = pick_one(&failing, access_trust_pick()).unwrap_err();
    assert_eq!(err.to_string(), "the terminal went away");
}

fn access_trust_typed() -> Typed<'static> {
    Typed {
        group: "access",
        verb: "trust",
        question: "Which peer?",
        help: Some("Esc leaves it".to_string()),
    }
}

#[test]
fn the_typed_core_hands_back_the_text_as_typed() {
    use crate::prompt::{PromptAnswer, PromptCancelled};
    let typed =
        |answer: PromptAnswer| type_one_with(access_trust_typed(), true, move |_| Ok(answer));
    assert_eq!(
        typed(PromptAnswer::Text(" bravo ".to_string())).unwrap(),
        Some(" bravo ".to_string())
    );
    assert_eq!(
        typed(PromptAnswer::Text(String::new())).unwrap(),
        Some(String::new())
    );
    assert_eq!(typed(PromptAnswer::Cancelled).unwrap(), None);
    let err = typed(PromptAnswer::Interrupted).unwrap_err();
    assert!(PromptCancelled::interrupted(&err), "{err}");
    let err = type_one_with(access_trust_typed(), true, |_| {
        Err(anyhow::anyhow!("the terminal went away"))
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "the terminal went away");
}

#[test]
#[serial_test::serial]
fn the_typed_core_prints_the_usage_without_a_terminal() {
    let expected = access_trust_usage();
    let _cap = capture::install();
    let typed = type_one_with(access_trust_typed(), false, |_| {
        panic!("the prompt must not run")
    })
    .unwrap();
    assert_eq!(typed, None);
    assert_eq!(capture::stdout_lines(), expected);
}

#[test]
#[serial_test::serial]
fn a_scripted_terminal_asks_the_typed_question_as_an_input() {
    use crate::prompt::PromptAction;
    let _script = prompt_script::install_answers(&[], &[Some("alpha"), None], &[]);
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    assert_eq!(
        type_one(&scripted, access_trust_typed()).unwrap(),
        Some("alpha".to_string())
    );
    assert_eq!(type_one(&scripted, access_trust_typed()).unwrap(), None);
    assert!(scripted.requests().is_empty());
    let [req, _] = prompt_script::requests().try_into().unwrap();
    assert_eq!(req.action, PromptAction::Input);
    assert_eq!(req.question, "Which peer?");
    assert_eq!(req.help.as_deref(), Some("Esc leaves it"));
}

#[test]
#[serial_test::serial]
fn a_scripted_non_terminal_typed_question_prints_the_usage_without_asking() {
    let expected = access_trust_usage();
    let _script = prompt_script::install_non_interactive();
    let _cap = capture::install();
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    assert_eq!(type_one(&scripted, access_trust_typed()).unwrap(), None);
    assert_eq!(prompt_script::prompts_asked(), 0);
    assert!(scripted.requests().is_empty());
    assert_eq!(capture::stdout_lines(), expected);
}

#[test]
#[serial_test::serial]
fn under_the_tui_the_prompter_asks_the_typed_question() {
    use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    for (answer, typed) in [
        (
            PromptAnswer::Text("bravo".to_string()),
            Some("bravo".to_string()),
        ),
        (PromptAnswer::Cancelled, None),
    ] {
        let scripted = ScriptedPrompter::new(vec![answer.clone()]);
        assert_eq!(
            type_one(&scripted, access_trust_typed()).unwrap(),
            typed,
            "{answer:?}"
        );
        let [req] = scripted.requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Input);
        assert_eq!(req.question, "Which peer?");
        assert_eq!(req.help.as_deref(), Some("Esc leaves it"));
    }
}

/// One script answers a verb that asks a select, a text prompt and a confirm in turn.
#[test]
#[serial_test::serial]
fn one_script_answers_every_kind_of_question() {
    use crate::prompt::PromptAnswer;
    let _script = prompt_script::install_answers(
        &[true],
        &[Some("typed")],
        &[PromptAnswer::Selected("bravo".to_string())],
    );
    let scripted = crate::prompt::ScriptedPrompter::refusing();
    assert_eq!(
        pick_one(&scripted, access_trust_pick()).unwrap().as_deref(),
        Some("bravo")
    );
    assert_eq!(
        type_one(&scripted, access_trust_typed())
            .unwrap()
            .as_deref(),
        Some("typed")
    );
    assert!(confirm_or_flag(&scripted, "Go?", "--yes", false).unwrap());
    assert_eq!(prompt_script::prompts_asked(), 3);
}

#[test]
#[serial_test::serial]
fn a_verb_can_ask_only_on_a_terminal_or_under_the_tui() {
    assert!(
        !can_ask(),
        "a test never asks on the terminal it was started from"
    );
    {
        let _script = prompt_script::install_picks(&[]);
        assert!(can_ask());
    }
    {
        let _script = prompt_script::install_non_interactive();
        assert!(!can_ask());
    }
    let _tui_on = crate::tui::OwnerGuard::tui_for_test();
    assert!(can_ask());
}

#[test]
fn colour_needs_a_terminal_and_no_opt_out() {
    assert!(colour_allowed(true, false));
    assert!(!colour_allowed(true, true));
    assert!(!colour_allowed(false, false));
    assert!(!colour_allowed(false, true));
}

#[test]
fn no_color_opt_out_is_the_shared_utils_parse() {
    // Mesh has no NO_COLOR parser of its own: the stderr decision is the shared
    // `utils::no_color_env_set` combined with the tty check, nothing else.
    assert_eq!(
        err_text_coloured(),
        std::io::stderr().is_terminal() && !crate::utils::no_color_env_set()
    );
    // The shared parse is `parse_bool`: NO_COLOR=0 keeps colour, unlike "any non-empty".
    assert_eq!(crate::utils::parse_bool("0"), Some(false));
    assert_eq!(crate::utils::parse_bool("1"), Some(true));
    assert_eq!(crate::utils::parse_bool(""), None);
}

/// `mesh_table` is `asset_table` with the terminal lookup turned off: the same preset
/// (its top-left corner is the UTF8_FULL one) and, without a terminal, the same bytes.
#[test]
fn mesh_table_shares_the_asset_table_preset() {
    let mesh = mesh_table(&["a"]).to_string();
    assert!(mesh.starts_with('┌'), "{mesh}");
    let mut asset = crate::config::asset_table(&["a"]);
    asset.force_no_tty();
    assert_eq!(mesh, asset.to_string());
}

fn token_of(consent: Option<Consent>) -> Option<Option<String>> {
    consent.map(|consent| match consent {
        Consent::Yes => None,
        Consent::Token(token) => Some(token),
    })
}

fn typed(token: &str) -> Confirm {
    Confirm::Typed {
        token: token.to_string(),
        text: "Type it.".into(),
    }
}

fn preview(token: &str) -> Confirm {
    Confirm::Preview {
        token: token.to_string(),
        text: "This would go.".into(),
    }
}

#[test]
fn a_yes_or_no_consents_with_a_yes_and_a_token_confirmation_with_its_token() {
    let yes_no = || Confirm::YesNo("Go?".into());
    assert_eq!(token_of(Some(yes_no().consent_for(None))), Some(None));
    assert_eq!(
        token_of(Some(yes_no().consent_for(Some("abc".to_string())))),
        Some(None)
    );
    for confirm in [typed, preview] {
        assert_eq!(
            token_of(Some(confirm("abc").consent_for(None))),
            Some(Some("abc".to_string()))
        );
        assert_eq!(
            token_of(Some(confirm("abc").consent_for(Some("typed".to_string())))),
            Some(Some("typed".to_string()))
        );
    }
}

#[test]
fn every_confirmation_shows_its_own_text() {
    assert_eq!(Confirm::YesNo("Go?".into()).text().plain(), "Go?");
    assert_eq!(typed("abc").text().plain(), "Type it.");
    assert_eq!(preview("abc").text().plain(), "This would go.");
}

/// Runs `confirm` through `confirmed` with `answers` scripted, and returns the
/// consent the core ran with, `None` when it did not run, and the outcome.
fn confirmed_with(confirm: Confirm, answers: Vec<PromptAnswer>) -> (Option<Consent>, CoreOutcome) {
    use futures_util::FutureExt;
    let app = AppState::test_default();
    let abort = crate::utils::create_abort_signal();
    let prompter = crate::prompt::ScriptedPrompter::new(answers);
    let cx = CoreCx {
        app: &app,
        abort: &abort,
        prompter: &prompter,
    };
    let mut ran = None;
    let outcome = confirmed(&cx, confirm, |consent| {
        ran = Some(consent);
        async {
            Ok(CoreOutcome {
                text: "ran".into(),
                warnings: Vec::new(),
            })
        }
    })
    .now_or_never()
    .expect("nothing here waits")
    .unwrap();
    (ran, outcome)
}

#[test]
fn a_yes_runs_the_core_with_a_yes() {
    let (ran, outcome) = confirmed_with(
        Confirm::YesNo("Go?".into()),
        vec![PromptAnswer::Confirmed(true)],
    );
    assert_eq!(token_of(ran), Some(None));
    assert_eq!(outcome.text.plain(), "ran");
}

#[test]
fn a_typed_token_runs_the_core_with_that_token() {
    for confirm in [typed, preview] {
        let (ran, _) = confirmed_with(confirm("abc"), vec![PromptAnswer::Text("abd".to_string())]);
        assert_eq!(token_of(ran), Some(Some("abd".to_string())));
    }
}

#[test]
fn a_no_a_cancel_or_an_empty_token_runs_nothing() {
    let cases = [
        (Confirm::YesNo("Go?".into()), PromptAnswer::Confirmed(false)),
        (Confirm::YesNo("Go?".into()), PromptAnswer::Cancelled),
        (typed("abc"), PromptAnswer::Text(String::new())),
        (typed("abc"), PromptAnswer::Text("  ".to_string())),
        (typed("abc"), PromptAnswer::Cancelled),
        (preview("abc"), PromptAnswer::Interrupted),
    ];
    for (confirm, answer) in cases {
        let (ran, outcome) = confirmed_with(confirm, vec![answer.clone()]);
        assert!(ran.is_none(), "{answer:?}");
        assert_eq!(outcome.text, nothing_changed().text, "{answer:?}");
        assert!(outcome.warnings.is_empty(), "{answer:?}");
    }
}

#[test]
fn only_a_typed_confirmation_asks_for_text_and_none_defaults_to_a_change() {
    let yes_no = Confirm::YesNo("Go?".into()).prompt_request();
    assert_eq!(yes_no.action, PromptAction::Confirm);
    assert_eq!(yes_no.default, Some(serde_json::json!(false)));
    assert!(yes_no.options.is_empty());
    assert!(!yes_no.closed);

    let preview = preview("abc").prompt_request();
    assert_eq!(preview.action, PromptAction::Confirm);
    assert_eq!(preview.default, Some(serde_json::json!(false)));
    assert_eq!(preview.options, vec!["abc".to_string()]);
    assert!(preview.closed);

    let typed = typed("abc").prompt_request();
    assert_eq!(typed.action, PromptAction::Input);
    assert_eq!(typed.default, None);
    assert_eq!(typed.options, vec!["abc".to_string()]);
    assert!(typed.closed);
}

#[test]
fn a_yes_to_a_preview_runs_the_core_with_its_own_token_and_a_no_runs_nothing() {
    let (ran, outcome) = confirmed_with(preview("abc"), vec![PromptAnswer::Confirmed(true)]);
    assert_eq!(token_of(ran), Some(Some("abc".to_string())));
    assert_eq!(outcome.text.plain(), "ran");

    let (ran, outcome) = confirmed_with(preview("abc"), vec![PromptAnswer::Confirmed(false)]);
    assert!(ran.is_none());
    assert_eq!(outcome.text, nothing_changed().text);
}

/// What `say` prints for an outcome of `text` and one warning, `w`.
fn printed(say: fn(CoreOutcome), text: NoticeText) -> Vec<(capture::Stream, String)> {
    let _capture = capture::install();
    say(CoreOutcome {
        text,
        warnings: vec!["w".into()],
    });
    capture::lines()
}

fn out(text: &str) -> (capture::Stream, String) {
    (capture::Stream::Out, text.to_string())
}

fn err(text: &str) -> (capture::Stream, String) {
    (capture::Stream::Err, text.to_string())
}

#[test]
#[serial_test::serial]
fn say_outcome_always_prints_even_a_default_text_before_the_warnings() {
    let say = say_outcome_always;
    assert_eq!(printed(say, "hi".into()), [out("hi"), err("w")]);
    assert_eq!(printed(say, NoticeText::default()), [out(""), err("w")]);
}

#[test]
#[serial_test::serial]
fn say_outcome_skipping_empty_plain_drops_any_text_with_no_plain_form() {
    let say = say_outcome_skipping_empty_plain;
    assert_eq!(printed(say, "hi".into()), [out("hi"), err("w")]);
    assert_eq!(printed(say, "".into()), [err("w")]);
    assert_eq!(printed(say, NoticeText::default()), [err("w")]);
}

#[test]
#[serial_test::serial]
fn say_outcome_skipping_default_still_prints_an_empty_run() {
    let say = say_outcome_skipping_default;
    assert_eq!(printed(say, "hi".into()), [out("hi"), err("w")]);
    assert_eq!(printed(say, "".into()), [out(""), err("w")]);
    assert_eq!(printed(say, NoticeText::default()), [err("w")]);
}

#[test]
#[serial_test::serial]
fn warn_then_say_outcome_prints_the_warnings_first() {
    let say = warn_then_say_outcome;
    assert_eq!(printed(say, "a\nb".into()), [err("w"), out("a\nb")]);
    assert_eq!(printed(say, "".into()), [err("w"), out("")]);
    assert_eq!(printed(say, NoticeText::default()), [err("w")]);
}

#[test]
#[serial_test::serial]
fn warn_then_say_outcome_lines_prints_each_line_on_its_own() {
    let say = warn_then_say_outcome_lines;
    assert_eq!(printed(say, "a\nb".into()), [err("w"), out("a"), out("b")]);
    assert_eq!(printed(say, "".into()), [err("w")]);
    assert_eq!(printed(say, NoticeText::default()), [err("w")]);
}

const PROGRESS: &str = "Asking Ben which files it shares with you; Ctrl-C cancels...";
const ROUTE_PROGRESS: &str = "Asking the network for a route to ben...";

/// What a listing verb prints: a route request and its own progress line, each ended
/// by `result_follows`, then the listing.
fn list_like_verb() {
    out_path_text(ROUTE_PROGRESS);
    result_follows();
    out_path_text(PROGRESS);
    result_follows();
    out_path_text("docs/plan.md");
    out_path_text("notes/rollout.md");
}

#[tokio::test]
async fn capture_core_leaves_out_the_progress_lines_before_the_result() {
    let (captured, ()) = capture_core(async { list_like_verb() }).await;
    assert_eq!(captured, "docs/plan.md\nnotes/rollout.md\n");
}

#[tokio::test]
async fn capture_core_leaves_out_a_say_progress_line() {
    let (captured, ()) = capture_core(async {
        crate::mesh::say_progress(
            "The route to ben looked stale; asking the network for a new one...",
        );
        out_path_text("docs/plan.md");
    })
    .await;
    assert_eq!(captured, "docs/plan.md\n");
}

#[tokio::test]
async fn capture_core_keeps_what_a_verb_prints_with_no_progress() {
    let (captured, ()) = capture_core(async {
        out_path_text("first");
        err_path_text("second");
    })
    .await;
    assert_eq!(captured, "first\nsecond\n");
}

/// A task a verb spawns is handed the caller's sinks, so under `capture_core` its
/// progress lines are dropped while what it prints is kept.
#[tokio::test]
async fn capture_core_leaves_out_the_progress_of_a_task_a_verb_spawns() {
    let (captured, ()) = capture_core(async {
        let output = OUTPUT.try_with(Arc::clone).ok();
        let progress = progress_sink_of_caller();
        tokio::spawn(with_output_of_caller(
            output,
            crate::mesh::with_progress(progress, async {
                crate::mesh::say_progress(ROUTE_PROGRESS);
                out_path_text("docs/plan.md");
            }),
        ))
        .await
        .unwrap();
    })
    .await;
    assert_eq!(captured, "docs/plan.md\n");
}

#[test]
#[serial_test::serial]
fn a_task_a_repl_verb_spawns_prints_its_progress() {
    let _cap = capture::install();
    progress_sink_of_caller()(ROUTE_PROGRESS);
    assert_eq!(capture::stdout_lines(), [ROUTE_PROGRESS]);
}

#[test]
#[serial_test::serial]
fn the_repl_prints_each_progress_line_and_a_blank_line_after_it() {
    let _cap = capture::install();
    list_like_verb();
    assert_eq!(
        capture::stdout_lines(),
        [
            ROUTE_PROGRESS,
            "",
            PROGRESS,
            "",
            "docs/plan.md",
            "notes/rollout.md"
        ]
    );
}

/// `run_captured` and a task handed its caller's sink collect without `capture_core`,
/// so they keep the progress lines and the blank lines as the terminal shows them.
#[tokio::test]
async fn a_sink_outside_capture_core_keeps_the_progress_lines() {
    let sink = Arc::new(parking_lot::Mutex::new(String::new()));
    with_output_of_caller(Some(Arc::clone(&sink)), async { list_like_verb() }).await;
    assert_eq!(
        *sink.lock(),
        format!("{ROUTE_PROGRESS}\n\n{PROGRESS}\n\ndocs/plan.md\nnotes/rollout.md\n")
    );
}
