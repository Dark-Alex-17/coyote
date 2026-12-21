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
