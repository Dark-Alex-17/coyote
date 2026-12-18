//! `coyote vault ...` through the built binary: each verb behaves as the flag
//! it stands for, a bare or unknown verb is a usage error, and the verbs and
//! stored secret names complete through `COMPLETE=bash`.

mod common;

use common::cli::{CliSandbox, describe};
use std::fs;
use std::process::Stdio;

const SEEDED_SECRET: &str = "SEEDED_TOKEN_V7Q";

/// A sandbox whose local vault holds one secret. The local provider keeps
/// its secrets file at `<XDG_CONFIG_HOME>/<binary name>/vault.yml` on every
/// platform, Windows included, since it reads the variable itself rather
/// than through `dirs`. It lists names without decrypting, so a hand-written
/// entry is enough to be listed.
fn vault_sandbox() -> CliSandbox {
    let sandbox = CliSandbox::new("coyote-cli-vault");
    sandbox.seed(
        "xdg/coyote/vault.yml",
        &format!("{SEEDED_SECRET}: not-a-real-envelope\n"),
    );
    sandbox
}

#[test]
fn help_and_version_exit_zero_and_help_lists_no_help_command() {
    let sandbox = vault_sandbox();

    let help = sandbox.run(&["--help"]);
    assert_eq!(help.status.code(), Some(0), "{}", describe(&help));
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(
        stdout
            .lines()
            .any(|line| line.trim_start().starts_with("vault ")),
        "{stdout}"
    );
    assert!(
        !stdout
            .lines()
            .any(|line| line.trim_start().starts_with("help ")),
        "{stdout}"
    );

    let version = sandbox.run(&["--version"]);
    assert_eq!(version.status.code(), Some(0), "{}", describe(&version));
}

#[test]
fn vault_list_prints_what_list_secrets_prints() {
    let sandbox = vault_sandbox();

    let verb = sandbox.run(&["vault", "list"]);
    let flag = sandbox.run(&["--list-secrets"]);

    assert_eq!(verb.status.code(), Some(0), "{}", describe(&verb));
    assert_eq!(verb.status.code(), flag.status.code());
    assert_eq!(verb.stdout, flag.stdout, "{}", describe(&verb));
    assert!(
        String::from_utf8_lossy(&verb.stdout).contains(SEEDED_SECRET),
        "{}",
        describe(&verb)
    );
}

#[test]
fn a_bare_vault_prints_its_help_as_a_usage_error() {
    let sandbox = vault_sandbox();

    let output = sandbox.run(&["vault"]);

    // clap reports a missing subcommand under arg_required_else_help as a
    // usage error: help on stderr, exit 2.
    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    for verb in ["add", "get", "update", "delete", "list"] {
        assert!(
            stderr
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{verb} "))),
            "{verb} missing from the vault help:\n{stderr}"
        );
    }
    assert!(
        stderr.contains("Examples:\n  coyote vault list"),
        "{stderr}"
    );
}

#[test]
fn vault_help_exits_zero_lists_every_verb_and_shows_an_example() {
    let sandbox = vault_sandbox();

    let output = sandbox.run(&["vault", "--help"]);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    for verb in ["add", "get", "update", "delete", "list"] {
        assert!(
            stdout
                .lines()
                .any(|line| line.trim_start().starts_with(&format!("{verb} "))),
            "{verb} missing:\n{stdout}"
        );
    }
    assert!(
        stdout.contains("Examples:\n  coyote vault list"),
        "{stdout}"
    );
}

#[test]
fn an_unknown_vault_verb_exits_two_with_the_quoting_tip() {
    let sandbox = vault_sandbox();

    let output = sandbox.run(&["vault", "frobnicate"]);

    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("tip: to send a prompt that starts with \"vault\", quote it"),
        "{stderr}"
    );
    assert!(stderr.contains("Usage:"), "{stderr}");
}

#[test]
fn vault_completes_its_verbs_and_stored_secret_names() {
    let sandbox = vault_sandbox();

    let verbs = sandbox.complete(&["vault", ""]);
    assert_eq!(verbs, ["add", "get", "update", "delete", "list", "help"]);

    let names = sandbox.complete(&["vault", "get", ""]);
    assert_eq!(names, [SEEDED_SECRET]);
}

/// Stdout, stderr (with the sandbox path masked), exit code, and the vault
/// file afterwards: everything a consumer can observe from one invocation.
fn observe(sandbox: &CliSandbox, args: &[&str]) -> (Option<i32>, String, String, String) {
    let output = sandbox.run(args);
    let root = sandbox.root().display().to_string();
    let mask = |bytes: &[u8]| String::from_utf8_lossy(bytes).replace(&root, "<ROOT>");
    let vault_file =
        fs::read_to_string(sandbox.xdg_dir().join("coyote").join("vault.yml")).unwrap_or_default();
    (
        output.status.code(),
        mask(&output.stdout),
        mask(&output.stderr),
        vault_file,
    )
}

#[test]
fn each_vault_verb_behaves_exactly_as_its_flag() {
    let cases: [(&[&str], &[&str]); 8] = [
        (
            &["vault", "get", SEEDED_SECRET],
            &["--get-secret", SEEDED_SECRET],
        ),
        (&["vault", "get", "MISSING"], &["--get-secret", "MISSING"]),
        (&["vault", "add", "NEW_ONE"], &["--add-secret", "NEW_ONE"]),
        (
            &["vault", "add", SEEDED_SECRET],
            &["--add-secret", SEEDED_SECRET],
        ),
        (
            &["vault", "update", SEEDED_SECRET],
            &["--update-secret", SEEDED_SECRET],
        ),
        (
            &["vault", "update", "MISSING"],
            &["--update-secret", "MISSING"],
        ),
        (
            &["vault", "delete", SEEDED_SECRET],
            &["--delete-secret", SEEDED_SECRET],
        ),
        (
            &["vault", "delete", "MISSING"],
            &["--delete-secret", "MISSING"],
        ),
    ];

    for (verb, flag) in cases {
        let by_verb = observe(&vault_sandbox(), verb);
        let by_flag = observe(&vault_sandbox(), flag);
        assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
    }
}

/// Deleting needs no decryption, so it succeeds on the seeded entry. A verb
/// mapped to the wrong flag, or a dropped name, would leave the entry behind
/// or fail.
#[test]
fn deleting_a_stored_secret_succeeds_through_the_verb_and_the_flag() {
    for args in [
        &["vault", "delete", SEEDED_SECRET][..],
        &["--delete-secret", SEEDED_SECRET][..],
    ] {
        let sandbox = vault_sandbox();
        let (code, stdout, _, vault_file) = observe(&sandbox, args);

        assert_eq!(code, Some(0), "{args:?}: {stdout}");
        assert!(stdout.contains(SEEDED_SECRET), "{args:?}: {stdout}");
        assert!(
            !vault_file.contains(SEEDED_SECRET),
            "{args:?}: {vault_file}"
        );

        let listed = sandbox.run(&["vault", "list"]);
        assert!(
            !String::from_utf8_lossy(&listed.stdout).contains(SEEDED_SECRET),
            "{}",
            describe(&listed)
        );
    }
}

/// `help` alone is a one-word prompt, not clap's help subcommand: it reaches
/// the model exactly as its quoted form does.
#[test]
fn a_lone_help_word_is_sent_as_a_prompt() {
    let sandbox = vault_sandbox();

    let output = sandbox.run(&["help"]);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("Usage:"), "{}", describe(&output));
    assert!(stdout.contains("help"), "{}", describe(&output));
}

/// Without a vault password file every verb fails exactly as its flag does:
/// same exit code, same stdout and stderr, vault file untouched.
#[test]
fn each_verb_fails_as_its_flag_without_a_vault_password() {
    let cases: [(&[&str], &[&str]); 3] = [
        (&["vault", "list"], &["--list-secrets"]),
        (
            &["vault", "get", SEEDED_SECRET],
            &["--get-secret", SEEDED_SECRET],
        ),
        (
            &["vault", "delete", SEEDED_SECRET],
            &["--delete-secret", SEEDED_SECRET],
        ),
    ];
    let unlock = |sandbox: CliSandbox| {
        fs::remove_file(sandbox.config_dir().join("vault-pass")).unwrap();
        sandbox
    };

    for (verb, flag) in cases {
        let verb_sandbox = unlock(vault_sandbox());
        let flag_sandbox = unlock(vault_sandbox());
        let by_verb = observe(&verb_sandbox, verb);
        let by_flag = observe(&flag_sandbox, flag);
        assert_eq!(by_verb, by_flag, "{verb:?} vs {flag:?}");
    }
}

/// The verb passes its name through: a stored and a missing name give
/// different results, so a dropped or swapped argument fails here.
#[test]
fn a_verb_acts_on_the_name_it_was_given() {
    let sandbox = vault_sandbox();

    let stored = observe(&sandbox, &["vault", "get", SEEDED_SECRET]);
    let missing = observe(&sandbox, &["vault", "get", "MISSING"]);
    assert_ne!(stored, missing);

    let missing = observe(&sandbox, &["vault", "delete", "MISSING"]);
    assert_ne!(missing.0, Some(0), "{missing:?}");
    assert!(missing.3.contains(SEEDED_SECRET), "{missing:?}");
}

#[test]
fn a_verb_without_its_secret_name_is_a_usage_error_without_the_tip() {
    let sandbox = vault_sandbox();

    for verb in ["add", "get", "update", "delete"] {
        let output = sandbox.run(&["vault", verb]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{verb}: {}",
            describe(&output)
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains("SECRET_NAME"), "{verb}: {stderr}");
        assert!(!stderr.contains("tip: to send"), "{verb}: {stderr}");
    }
}

#[test]
fn each_verb_help_has_an_about_line_and_an_example() {
    let sandbox = vault_sandbox();

    for verb in ["add", "get", "update", "delete", "list", "help"] {
        let output = sandbox.run(&["vault", verb, "--help"]);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{verb}: {}",
            describe(&output)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stdout.contains("Example:"), "{verb}: {stdout}");
        assert!(
            stdout.contains(&format!("coyote vault {verb}")),
            "{verb}: {stdout}"
        );
        let about = stdout.lines().next().unwrap_or_default();
        assert!(!about.trim().is_empty(), "{verb}: {stdout}");
    }
}

#[test]
fn help_as_the_first_word_is_sent_as_a_prompt() {
    let sandbox = vault_sandbox();

    let words = sandbox.run(&["help", "me", "out"]);
    let quoted = sandbox.run(&["help me out"]);

    assert_eq!(words.status.code(), Some(0), "{}", describe(&words));
    assert_eq!(words.status.code(), quoted.status.code());
    assert_eq!(words.stdout, quoted.stdout, "{}", describe(&words));
    assert!(
        !String::from_utf8_lossy(&words.stdout).contains("Usage:"),
        "{}",
        describe(&words)
    );
}

#[test]
fn a_quoted_vault_prompt_reaches_the_model() {
    let sandbox = vault_sandbox();

    let quoted = sandbox.run(&["vault is cool"]);
    let after_flag = sandbox.run(&["-m", "dryrun:dry-model", "vault", "is", "cool"]);

    assert_eq!(quoted.status.code(), Some(0), "{}", describe(&quoted));
    assert_eq!(
        after_flag.status.code(),
        Some(0),
        "{}",
        describe(&after_flag)
    );
    assert_eq!(quoted.stdout, after_flag.stdout);
    assert!(
        String::from_utf8_lossy(&quoted.stdout).contains("vault is cool"),
        "{}",
        describe(&quoted)
    );
}

#[test]
fn vault_list_matches_list_secrets_on_a_cold_vault() {
    let sandbox = vault_sandbox();
    fs::remove_file(sandbox.xdg_dir().join("coyote").join("vault.yml")).unwrap();

    let by_verb = observe(&sandbox, &["vault", "list"]);
    let by_flag = observe(&sandbox, &["--list-secrets"]);

    assert_eq!(by_verb, by_flag);
    assert_eq!(by_verb.0, Some(0), "{by_verb:?}");
}

#[test]
fn vault_list_with_a_stray_argument_is_a_usage_error() {
    let sandbox = vault_sandbox();

    let output = sandbox.run(&["vault", "list", "extra"]);

    assert_eq!(output.status.code(), Some(2), "{}", describe(&output));
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains(SEEDED_SECRET),
        "{}",
        describe(&output)
    );
}

#[test]
fn a_dash_led_secret_name_after_double_dash_behaves_as_the_flag() {
    let by_verb = observe(&vault_sandbox(), &["vault", "get", "--", "-x"]);
    let by_flag = observe(&vault_sandbox(), &["--get-secret=-x"]);

    assert_eq!(by_verb, by_flag);
}

/// Prompts whose first word is not a command, including near-misses of
/// `vault`, and a quoted prompt that starts with a command word, still reach
/// the model exactly as their quoted form does.
#[test]
fn prompts_that_only_resemble_a_command_reach_the_model() {
    let sandbox = vault_sandbox();

    for words in [
        &["vaults", "are", "cool"][..],
        &["valut", "is", "cool"][..],
        &["runs are fast"][..],
        &["list", "my", "secrets"][..],
    ] {
        let split = sandbox.run(words);
        let joined = words.join(" ");
        let quoted = sandbox.run(&[joined.as_str()]);
        assert_eq!(
            split.status.code(),
            Some(0),
            "{words:?}: {}",
            describe(&split)
        );
        assert_eq!(
            split.stdout,
            quoted.stdout,
            "{words:?}: {}",
            describe(&split)
        );
        assert!(
            String::from_utf8_lossy(&split.stdout).contains(&joined),
            "{words:?}: {}",
            describe(&split)
        );
    }
}

#[test]
fn a_vault_verb_after_a_flag_is_a_prompt_not_a_command() {
    let sandbox = vault_sandbox();

    let output = sandbox.run(&["-m", "dryrun:dry-model", "vault", "list"]);

    assert_eq!(output.status.code(), Some(0), "{}", describe(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("vault list"), "{}", describe(&output));
    assert!(
        !stdout.lines().any(|line| line.trim() == SEEDED_SECRET),
        "{}",
        describe(&output)
    );
}

/// Completing a secret name on a vault that holds nothing yet still succeeds
/// and offers no names.
#[test]
fn secret_name_completion_on_a_cold_vault_offers_nothing() {
    let sandbox = vault_sandbox();
    fs::remove_file(sandbox.xdg_dir().join("coyote").join("vault.yml")).unwrap();

    for verb in ["get", "update", "delete"] {
        let names = sandbox.complete(&["vault", verb, ""]);
        assert!(names.is_empty(), "{verb}: {names:?}");
    }
}

#[test]
fn secret_name_completion_filters_by_the_typed_prefix() {
    let sandbox = vault_sandbox();

    assert_eq!(sandbox.complete(&["vault", "get", "SEED"]), [SEEDED_SECRET]);
    assert!(sandbox.complete(&["vault", "get", "ZZZ"]).is_empty());
    let verbs = sandbox.complete(&["vault", "de"]);
    assert_eq!(verbs, ["delete"]);
}

/// Piped stdin does not turn the verb into a prompt: it lists exactly as the
/// flag does with the same stdin.
#[test]
fn vault_list_with_piped_stdin_matches_list_secrets() {
    use std::io::Write;
    let sandbox = vault_sandbox();
    let run = |args: &[&str]| {
        let mut child = sandbox
            .command()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(b"piped text\n");
        child.wait_with_output().unwrap()
    };

    let verb = run(&["vault", "list"]);
    let flag = run(&["--list-secrets"]);

    assert_eq!(
        verb.status.code(),
        flag.status.code(),
        "{}",
        describe(&verb)
    );
    assert_eq!(verb.stdout, flag.stdout, "{}", describe(&verb));
    assert!(
        String::from_utf8_lossy(&verb.stdout).contains(SEEDED_SECRET),
        "{}",
        describe(&verb)
    );
}

#[test]
fn any_unknown_vault_verb_gets_the_quoting_tip() {
    let sandbox = vault_sandbox();

    for verb in ["LIST", "ls", "is"] {
        let output = sandbox.run(&["vault", verb, "cool"]);
        assert_eq!(
            output.status.code(),
            Some(2),
            "{verb}: {}",
            describe(&output)
        );
        assert!(
            String::from_utf8_lossy(&output.stderr)
                .contains("tip: to send a prompt that starts with \"vault\", quote it"),
            "{verb}: {}",
            describe(&output)
        );
    }
}

/// Every verb that takes an existing secret completes the stored names, not
/// only `get`.
#[test]
fn update_and_delete_complete_stored_secret_names() {
    let sandbox = vault_sandbox();

    for verb in ["update", "delete"] {
        assert_eq!(
            sandbox.complete(&["vault", verb, ""]),
            [SEEDED_SECRET],
            "{verb}"
        );
    }
}

/// The first word completes to the `vault` group, and never to a `help`
/// command, which `coyote --help` does not list either.
#[test]
fn the_first_word_completes_vault_but_never_help() {
    let sandbox = vault_sandbox();

    let vault = sandbox.complete(&["va"]);
    assert!(vault.iter().any(|word| word == "vault"), "{vault:?}");
    let help = sandbox.complete(&["he"]);
    assert!(!help.iter().any(|word| word == "help"), "{help:?}");
}

/// A stray word after the secret name is a usage error: nothing is read or
/// deleted, and the vault file is left as it was.
#[test]
fn a_verb_with_a_stray_argument_after_the_name_changes_nothing() {
    for verb in ["get", "delete", "update", "add"] {
        let sandbox = vault_sandbox();
        let (code, stdout, stderr, vault_file) =
            observe(&sandbox, &["vault", verb, SEEDED_SECRET, "extra"]);

        assert_eq!(code, Some(2), "{verb}: {stdout}\n{stderr}");
        assert!(vault_file.contains(SEEDED_SECRET), "{verb}: {vault_file}");
        assert!(stderr.contains("extra"), "{verb}: {stderr}");
    }
}

/// `vault help [verb]` prints what `vault [verb] --help` prints, and exits 0.
#[test]
fn the_help_verb_prints_the_help_of_the_group_or_the_named_verb() {
    let sandbox = vault_sandbox();
    let cases: [(&[&str], &[&str]); 2] = [
        (&["vault", "help", "list"], &["vault", "list", "--help"]),
        (&["vault", "help"], &["vault", "--help"]),
    ];

    for (verb, flag) in cases {
        let by_verb = sandbox.run(verb);
        let by_flag = sandbox.run(flag);
        assert_eq!(by_verb.status.code(), Some(0), "{}", describe(&by_verb));
        assert_eq!(by_verb.stdout, by_flag.stdout, "{verb:?}");
    }
    let list = sandbox.run(&["vault", "help", "list"]);
    assert!(
        String::from_utf8_lossy(&list.stdout).contains("Example:\n  coyote vault list"),
        "{}",
        describe(&list)
    );
}
