use super::*;
use std::time::Duration;

#[test]
fn split_tokens_keeps_a_quoted_run_as_one_token() {
    assert_eq!(
        split_tokens("--label \"two words\" abc"),
        vec!["--label", "two words", "abc"]
    );
    assert_eq!(
        split_tokens("abc \"runs to the end"),
        vec!["abc", "runs to the end"]
    );
    assert_eq!(split_tokens("--label \"\" abc"), vec!["--label", "", "abc"]);
    assert!(split_tokens("   ").is_empty());
}

mod request_args {
    use super::*;

    #[test]
    fn a_quoted_reason_is_one_token_and_flags_stand_anywhere() {
        let args = parse_request_args("--yes peer a.md --reason \"need it now\" \" b.md \"")
            .unwrap()
            .unwrap();
        assert_eq!(
            args,
            RequestArgs {
                destination: "peer".to_string(),
                paths: vec!["a.md".to_string(), "b.md".to_string()],
                reason: Some("need it now".to_string()),
                yes: true,
            }
        );
    }

    #[test]
    fn an_unquoted_reason_takes_one_word_and_the_rest_are_paths() {
        let args = parse_request_args("peer --reason need the file")
            .unwrap()
            .unwrap();
        assert_eq!(args.reason.as_deref(), Some("need"));
        assert_eq!(args.paths, ["the", "file"]);
    }

    #[test]
    fn reason_without_a_value_names_the_usage() {
        let usage = render_verb_help("files", "request");
        for line in ["peer a.md --reason", "peer a.md --reason --yes"] {
            assert_eq!(
                parse_request_args(line).unwrap_err().to_string(),
                format!("'--reason' needs a value. {usage}"),
                "{line}"
            );
        }
        assert!(usage.contains("[--reason \"text\"]"), "{usage}");
    }

    #[test]
    fn an_unknown_flag_is_unexpected() {
        assert_eq!(
            parse_request_args("peer a.md --force")
                .unwrap_err()
                .to_string(),
            unexpected("--force", "files", "request").to_string()
        );
    }

    #[test]
    fn no_destination_or_no_path_is_the_usage() {
        for line in ["", "--yes", "peer", "peer --yes --reason why"] {
            assert_eq!(parse_request_args(line).unwrap(), None, "{line}");
        }
    }

    #[test]
    fn more_paths_than_a_request_carries_is_refused_with_the_cap() {
        let paths: Vec<String> = (0..=ACCESS_MAX_PATHS).map(|n| format!("p{n}.md")).collect();
        let err = parse_request_args(&format!("peer {}", paths.join(" ")))
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "The access request was not sent: it names {} paths and a request carries at most {ACCESS_MAX_PATHS}. Ask for at most {ACCESS_MAX_PATHS} paths per request.",
                ACCESS_MAX_PATHS + 1
            )
        );
        let at_the_cap = paths[..ACCESS_MAX_PATHS].join(" ");
        assert!(
            parse_request_args(&format!("peer {at_the_cap}"))
                .unwrap()
                .is_some()
        );
    }
}

mod task_send_args {
    use super::*;

    #[test]
    fn params_and_files_repeat_and_every_flag_stands_anywhere() {
        let args = parse_task_send_args(
            "--param repo=coyote bea \"fix the build\" --file a.md --param depth=3 --yes --profile coding --file b.md --expires-in 60 --thread th1 --param note=a=b",
        )
        .unwrap();
        assert_eq!(
            args,
            TaskSendArgs {
                destination: "bea".to_string(),
                text: "fix the build".to_string(),
                profile: Some("coding".to_string()),
                params: vec![
                    ("repo".to_string(), "coyote".to_string()),
                    ("depth".to_string(), "3".to_string()),
                    ("note".to_string(), "a=b".to_string()),
                ],
                files: vec!["a.md".to_string(), "b.md".to_string()],
                expires_in_secs: Some(60),
                thread: Some("th1".to_string()),
                yes: true,
            }
        );
        let bare = parse_task_send_args("bea \"say hi\"").unwrap();
        assert_eq!(
            bare,
            TaskSendArgs {
                destination: "bea".to_string(),
                text: "say hi".to_string(),
                ..TaskSendArgs::default()
            }
        );
        assert_eq!(
            parse_task_send_args("bea --param empty= \"x\"")
                .unwrap()
                .params,
            [("empty".to_string(), String::new())]
        );
    }

    #[test]
    fn a_malformed_task_send_names_the_fix_and_the_usage() {
        let usage = render_verb_help("task", "send");
        let missing =
            format!("Name the session to send the task to, then its text in quotes. {usage}");
        let cases = [
            ("", missing.clone()),
            ("bea", missing.clone()),
            ("bea \"  \"", missing.clone()),
            ("--yes bea", missing.clone()),
            (
                "bea fix the build",
                format!("Unexpected 'the': quote the task text so it is one word. {usage}"),
            ),
            (
                "bea \"x\" --param repo",
                format!(
                    "`--param` takes key=value, such as `--param repo=coyote`; 'repo' is not one. {usage}"
                ),
            ),
            (
                "bea \"x\" --param =v",
                format!(
                    "`--param` takes key=value, such as `--param repo=coyote`; '=v' is not one. {usage}"
                ),
            ),
            (
                "bea \"x\" --param a=1 --param a=2",
                format!("Pass param \"a\" once. {usage}"),
            ),
            (
                "bea \"x\" --profile a --profile b",
                format!("Pass `--profile` once. {usage}"),
            ),
            (
                "bea \"x\" --expires-in 0",
                format!(
                    "`--expires-in` takes a whole number of seconds, at least 1; '0' is not one. {usage}"
                ),
            ),
            (
                "bea \"x\" --expires-in soon",
                format!(
                    "`--expires-in` takes a whole number of seconds, at least 1; 'soon' is not one. {usage}"
                ),
            ),
            (
                "bea \"x\" --file",
                format!("'--file' needs a value. {usage}"),
            ),
            (
                "bea \"x\" --thread --yes",
                format!("'--thread' needs a value. {usage}"),
            ),
            (
                "bea \"x\" --attach a.md",
                unexpected("--attach", "task", "send").to_string(),
            ),
        ];
        for (line, expected) in cases {
            assert_eq!(
                parse_task_send_args(line).unwrap_err().to_string(),
                expected,
                "{line}"
            );
        }
    }
}

#[test]
fn parse_mutation_args_reads_flags_anywhere_and_refuses_the_rest() {
    let hash = "ab".repeat(16);
    let args = parse_mutation_args(&format!("{hash} --yes"), "access", "trust").unwrap();
    assert!(args.yes);
    assert_eq!(args.positional, vec![hash.clone()]);

    let err = parse_mutation_args(&format!("{hash} --bogus"), "access", "trust")
        .unwrap_err()
        .to_string();
    assert!(err.contains("Unexpected '--bogus'"), "{err}");
    assert!(err.contains(&render_verb_help("access", "trust")), "{err}");

    let err = parse_mutation_args(&format!("{hash} --confirm"), "access", "trust")
        .unwrap_err()
        .to_string();
    assert!(err.contains("'--confirm' needs a value"), "{err}");
    let err = parse_mutation_args("--confirm --yes", "access", "trust")
        .unwrap_err()
        .to_string();
    assert!(err.contains("'--confirm' needs a value"), "{err}");

    let err = parse_mutation_args(&format!("{hash} {hash}"), "access", "trust")
        .unwrap_err()
        .to_string();
    assert!(err.contains(&format!("Unexpected '{hash}'")), "{err}");
}

#[test]
fn concurrency_zero_is_a_limit_the_grant_parser_takes() {
    let args = parse_mutation_args("bob --concurrency 0 --yes", "work", "grant").unwrap();
    assert_eq!(args.concurrency, Some(0));
    assert_eq!(args.positional, vec!["bob".to_string()]);
    assert!(args.yes);
}

#[test]
fn optional_positional_takes_one_word_and_refuses_flags_and_a_second() {
    assert_eq!(optional_positional(None, "work", "queue").unwrap(), None);
    assert_eq!(
        optional_positional(Some(" bob "), "work", "queue").unwrap(),
        Some("bob".to_string())
    );
    for (rest, stray) in [
        ("--yes", "--yes"),
        ("bob --yes", "--yes"),
        ("bob carol", "carol"),
    ] {
        let err = optional_positional(Some(rest), "work", "queue")
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!(
                "Unexpected '{stray}'. {}",
                render_verb_help("work", "queue")
            ),
            "{rest}"
        );
    }
}

#[test]
fn older_than_accepts_days_hours_minutes_only() {
    for (text, secs) in [("30d", 30 * 86_400), ("12h", 12 * 3_600), ("90m", 90 * 60)] {
        let duration = parse_duration_text(text).unwrap();
        assert_eq!(duration, Duration::from_secs(secs), "{text}");
        assert_eq!(older_than_text(duration), text);
    }
    for text in ["abc", "0d", "5w", ""] {
        let err = parse_duration_text(text).unwrap_err().to_string();
        assert!(err.contains("30d, 12h or 90m"), "{text:?}: {err}");
    }
}

#[test]
fn prune_token_names_the_count_or_is_refused() {
    assert_eq!(prune_token_count("prune-3").unwrap(), 3);
    for token in ["prune-x", "3", "revoke-3"] {
        let err = prune_token_count(token).unwrap_err().to_string();
        assert!(err.contains("prune-<N>"), "{token}: {err}");
    }
}

/// Only a word that is neither a flag nor the value of a valued flag counts.
#[test]
fn has_positional_skips_flags_and_their_values() {
    assert!(!has_positional("", &["--reason"]));
    assert!(!has_positional("--yes", &["--reason"]));
    assert!(!has_positional(
        "--reason \"two words\" --yes",
        &["--reason"]
    ));
    assert!(!has_positional("--if-sha256 abcd", &["--if-sha256"]));
    assert!(has_positional("--reason why docs/a.md", &["--reason"]));
    assert!(has_positional("--yes abcd", &["--reason"]));
}

/// A path handed over as its own token stays whole, quotes and spaces included.
#[test]
fn fetch_tokens_keep_a_typed_path_whole() {
    let hash = "ab".repeat(16);
    let args = parse_fetch_tokens(vec![
        hash.clone(),
        "notes/a \"b\" c.md".to_string(),
        "--if-sha256".to_string(),
        "cd".repeat(32),
    ])
    .unwrap()
    .unwrap();
    assert_eq!(args.destination, hash);
    assert_eq!(args.path, "notes/a \"b\" c.md");
    assert_eq!(args.if_sha256, Some([0xcd; 32]));
}

#[test]
fn split_verb_separates_the_verb_from_the_rest() {
    assert_eq!(split_verb(None), None);
    assert_eq!(split_verb(Some("   ")), None);
    assert_eq!(split_verb(Some("on")), Some(("on", None)));
    assert_eq!(
        split_verb(Some("status  \"ship it\" ")),
        Some(("status", Some("\"ship it\"")))
    );
}

#[test]
fn parse_args_accepts_known_flags_and_refuses_the_rest() {
    let args = parse_args(Some("--yes --fresh"), &["--yes", "--fresh"], "", "on").unwrap();
    assert!(args.has("--yes"));
    assert!(args.has("--fresh"));
    let none = parse_args(None, &["--yes"], "", "off").unwrap();
    assert!(!none.has("--yes"));
    let err = parse_args(Some("--force"), &["--yes"], "", "off")
        .unwrap_err()
        .to_string();
    assert!(err.contains("--force"), "{err}");
    assert!(err.contains("Usage: .mesh off"), "{err}");
}

#[test]
fn status_argument_is_classified_by_shape() {
    assert!(matches!(classify_status(None), StatusArg::Own));
    assert!(matches!(classify_status(Some("clear")), StatusArg::Clear));
    assert!(matches!(classify_status(Some("\"\"")), StatusArg::Clear));
    assert!(matches!(
        classify_status(Some("\"ship it\"")),
        StatusArg::Set("ship it")
    ));
    let hex = "AB".repeat(16);
    match classify_status(Some(&hex)) {
        StatusArg::Fetch(token) => assert_eq!(token, hex),
        _ => panic!("a 32-hex argument fetches"),
    }
    match classify_status(Some("abcd1234")) {
        StatusArg::Fetch(token) => assert_eq!(token, "abcd1234"),
        _ => panic!("an 8-hex prefix fetches"),
    }
    assert!(matches!(classify_status(Some("ship it")), StatusArg::Help));
    for name in ["temp", "abc", "abcd123"] {
        match classify_status(Some(name)) {
            StatusArg::Fetch(token) => assert_eq!(token, name),
            _ => panic!("one word fetches, resolved as a name or a hash: {name}"),
        }
    }
}

#[test]
fn brief_argument_is_classified_by_shape() {
    assert!(matches!(classify_brief(None), BriefArg::Show));
    assert!(matches!(
        classify_brief(Some("auto")),
        BriefArg::Mode(MeshBrief::Auto)
    ));
    assert!(matches!(
        classify_brief(Some("manual")),
        BriefArg::Mode(MeshBrief::Manual)
    ));
    assert!(matches!(
        classify_brief(Some("off")),
        BriefArg::Mode(MeshBrief::Off)
    ));
    assert!(matches!(
        classify_brief(Some("note \"we ship on Friday\"")),
        BriefArg::Note("we ship on Friday")
    ));
    assert!(matches!(
        classify_brief(Some("note plain words")),
        BriefArg::Note("plain words")
    ));
    assert!(matches!(
        classify_brief(Some("note clear")),
        BriefArg::NoteClear
    ));
    assert!(matches!(
        classify_brief(Some("note clear now")),
        BriefArg::Note("clear now")
    ));
    assert!(matches!(
        classify_brief(Some("note \"clear\"")),
        BriefArg::Note("clear")
    ));
    assert!(matches!(classify_brief(Some("note")), BriefArg::Help));
    assert!(matches!(classify_brief(Some("note \"\"")), BriefArg::Help));
    assert!(matches!(classify_brief(Some("notes")), BriefArg::Help));
    assert!(matches!(
        classify_brief(Some("set \"x\"")),
        BriefArg::Retired("set")
    ));
    assert!(matches!(
        classify_brief(Some("set")),
        BriefArg::Retired("set")
    ));
    assert!(matches!(
        classify_brief(Some("clear")),
        BriefArg::Retired("clear")
    ));
    assert!(matches!(
        classify_brief(Some("clear now")),
        BriefArg::Retired("clear")
    ));
    assert!(matches!(classify_brief(Some("settle")), BriefArg::Help));
    assert!(matches!(classify_brief(Some("loud")), BriefArg::Help));
}

#[test]
fn attach_is_lifted_from_around_the_quoted_text_and_never_from_inside_it() {
    let (attach, rest) =
        take_attach("\"see this\" --attach docs/notes.md", "messaging", "send").unwrap();
    let attach = attach.unwrap();
    assert_eq!(
        (attach.path.as_str(), attach.force),
        ("docs/notes.md", false)
    );
    assert_eq!(message_text(&rest), Some("see this"));

    let (attach, rest) = take_attach(
        "--attach .env --force \"use --attach x\"",
        "envoy",
        "answer",
    )
    .unwrap();
    let attach = attach.unwrap();
    assert_eq!((attach.path.as_str(), attach.force), (".env", true));
    assert_eq!(message_text(&rest), Some("use --attach x"));

    let (attach, rest) =
        take_attach("plain words --force --attach a.txt", "messaging", "send").unwrap();
    assert!(attach.unwrap().force);
    assert_eq!(message_text(&rest), Some("plain words"));

    let (attach, rest) = take_attach("\"--attach inside\"", "messaging", "send").unwrap();
    assert!(attach.is_none());
    assert_eq!(message_text(&rest), Some("--attach inside"));

    let (attach, rest) = take_attach("--attachments are words", "messaging", "send").unwrap();
    assert!(attach.is_none());
    assert_eq!(rest, "--attachments are words");
}

#[test]
fn attach_without_a_value_and_force_without_attach_are_refused_with_the_usage() {
    for line in ["\"text\" --attach", "\"text\" --attach --force"] {
        let err = take_attach(line, "messaging", "send")
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with(&format!(
                "'--attach' needs a value. {}",
                render_verb_help("messaging", "send")
            )),
            "{line}: {err}"
        );
    }
    let err = take_attach("\"text\" --force", "envoy", "answer")
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        format!(
            "`--force` only lifts the built-in deny for an attached file; pass `--attach <path>` or drop it. {}",
            render_verb_help("envoy", "answer")
        )
    );
}

#[test]
fn yes_flag_is_taken_only_as_the_leading_word() {
    assert_eq!(take_flag("--yes hello", "--yes"), (true, "hello"));
    assert_eq!(take_flag("hello --yes", "--yes"), (false, "hello --yes"));
    assert_eq!(take_flag("--yes", "--yes"), (true, ""));
    assert_eq!(
        take_flag("say --yes now", "--yes"),
        (false, "say --yes now")
    );
    assert_eq!(take_flag("--yesterday", "--yes"), (false, "--yesterday"));

    let out = parse_outgoing("--yes \"ship it\"").unwrap();
    assert!(out.yes);
    assert_eq!(out.text, "ship it");
    let out = parse_outgoing("ship it").unwrap();
    assert!(!out.yes);
    assert_eq!(out.text, "ship it");
    let out = parse_outgoing("please say --yes").unwrap();
    assert!(!out.yes, "a trailing --yes is text, not consent");
    assert_eq!(out.text, "please say --yes");
    assert!(parse_outgoing("--yes").is_none());
    assert!(parse_outgoing("\"\"").is_none());
}

#[test]
fn yes_after_a_quoted_text_is_the_flag_and_after_unquoted_text_is_words() {
    let out = parse_outgoing("\"ship it\" --yes").unwrap();
    assert!(out.yes, "a --yes after the closing quote confirms");
    assert_eq!(out.text, "ship it");
    let out = parse_outgoing("ship it --yes").unwrap();
    assert!(
        !out.yes,
        "unquoted text has no closing quote to stand after"
    );
    assert_eq!(out.text, "ship it --yes");
    let out = parse_outgoing("\"ship it --yes\"").unwrap();
    assert!(!out.yes, "a --yes inside the quotes is text");
    assert_eq!(out.text, "ship it --yes");
    let out = parse_outgoing("\"say --yes\" --yes").unwrap();
    assert!(out.yes);
    assert_eq!(out.text, "say --yes");
    let out = parse_outgoing("\"ship it\" --yes now").unwrap();
    assert!(!out.yes, "the flag stands last, after the quoted text");
    assert_eq!(out.text, "\"ship it\" --yes now");
    assert!(parse_outgoing("\"\" --yes").is_none());
}

/// `messaging send` lifts `--attach` before it reads the text, so a trailing `--yes`
/// counts on either side of the attachment.
#[test]
fn send_takes_a_trailing_yes_on_either_side_of_an_attachment() {
    for line in [
        "\"see this\" --attach docs/a.md --yes",
        "\"see this\" --yes --attach docs/a.md",
    ] {
        let (attach, rest) = take_attach(line, "messaging", "send").unwrap();
        assert_eq!(attach.unwrap().path, "docs/a.md", "{line}");
        let out = parse_outgoing(&rest).unwrap();
        assert!(out.yes, "{line}");
        assert_eq!(out.text, "see this", "{line}");
    }
    let (_, rest) = take_attach("see this --attach docs/a.md --yes", "messaging", "send").unwrap();
    let out = parse_outgoing(&rest).unwrap();
    assert!(!out.yes, "unquoted text keeps a trailing --yes as words");
    assert_eq!(out.text, "see this --yes");
}
