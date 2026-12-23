//! Real-process checks of commands typed during a turn, the welcome
//! screen and the footer, the elapsed time a long turn shows, the mouse
//! reports, undo and rename in a session, the Alt+O pop-up leader and pop-ups.
//! Every module drives the binary
//! through the shared pty harness in `common`, so the file is unix-only.
#![cfg(unix)]

mod common;

mod mid_turn_commands {
    //! What a command typed while the model streams does: a setting
    //! reaches the next queued line's request, an editor command opens at
    //! once, and a setting with side effects waits for the turn.
    use std::fs;
    use std::time::Duration;

    use super::common::fake_llm::{Chunk, FakeLlm, Reply};
    use super::common::tui_harness::*;

    fn temperature_of(body: &str) -> Option<f64> {
        let json: serde_json::Value = serde_json::from_str(body).ok()?;
        json.get("temperature")?.as_f64()
    }

    /// A line queued during a turn and a `.set` typed after it: when the
    /// turn ends, the setting is in place before the queued line goes out,
    /// so the queued line's request carries it and the held turn's did not.
    #[test]
    fn a_dot_set_typed_after_a_queued_line_reaches_that_lines_request() {
        let dir = fresh_config_dir("set-before-queued");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![
            Reply::Streamed(vec![
                Chunk::Text("part one sq1 ".to_string()),
                Chunk::WaitFor(release.clone()),
                Chunk::Text("reply one sq1".to_string()),
            ]),
            Reply::Text("reply two sq1".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = spawn_tui(&dir, &[]);

        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let turn_at = pty.raw().len();
        pty.send(b"first prompt sq1\r").unwrap();
        wait_for_squeezed_after(&mut pty, "part one sq1", turn_at, "the held stream");
        pty.read_for(Duration::from_millis(300));

        let queued_at = pty.raw().len();
        pty.send(b"second prompt sq1\r").unwrap();
        wait_for_squeezed_after(&mut pty, "pending:", queued_at, "the queued line");
        let set_at = pty.raw().len();
        pty.send(b".set temperature 0.5\r").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "applies from the next turn",
            set_at,
            "the confirmation of `.set`",
        );

        fs::write(&release, b"").unwrap();
        wait_for_squeezed_after(&mut pty, "reply two sq1", set_at, "the queued turn");
        pty.read_for(Duration::from_millis(500));

        let bodies = fake.bodies();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        assert_ne!(
            temperature_of(&bodies[0]),
            Some(0.5),
            "the held turn's request already carried the setting: {}",
            bodies[0]
        );
        assert_eq!(
            temperature_of(&bodies[1]),
            Some(0.5),
            "the queued line went out without the setting typed during the turn: {}",
            bodies[1]
        );
        quit_and_check(&mut pty);
    }

    /// `.edit config` typed while the model streams opens the editor at
    /// once, before the turn ends, and never joins the queue.
    #[test]
    fn a_dot_edit_config_typed_mid_stream_opens_the_editor_at_once() {
        let dir = fresh_config_dir("edit-mid-stream");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let launched = dir.join("editor-launched");
        let fake = FakeLlm::start(vec![Reply::Streamed(vec![
            Chunk::Text("part one ed2 ".to_string()),
            Chunk::WaitFor(release.clone()),
            Chunk::Text("reply one ed2".to_string()),
        ])]);
        write_fake_llm_config(&dir, &fake);
        let editor = recording_editor(&dir, &launched);
        let mut pty = spawn_tui(&dir, &[("EDITOR", &editor), ("VISUAL", &editor)]);

        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let turn_at = pty.raw().len();
        pty.send(b"first prompt ed2\r").unwrap();
        wait_for_squeezed_after(&mut pty, "part one ed2", turn_at, "the held stream");
        pty.read_for(Duration::from_millis(300));

        let edit_at = pty.raw().len();
        pty.send(b".edit config\r").unwrap();
        wait_for_file(&mut pty, &launched, "the editor launched by `.edit config`");
        wait_for_squeezed_after(
            &mut pty,
            "Remember to restart",
            edit_at,
            "the reminder after `.edit config`",
        );
        assert_eq!(fake.served(), 1);
        let shown = since(&pty, edit_at);
        assert!(
            !squeezed(&shown).contains("replyoneed2"),
            "the turn ended before the editor opened and reported back:\n{shown}"
        );
        assert!(
            !shown.contains("pending:"),
            "`.edit config` was queued behind the turn:\n{shown}"
        );
        let opened = fs::read_to_string(&launched).unwrap();
        assert!(
            opened.contains("config.yaml"),
            "the editor was not handed the config file: {opened}"
        );

        fs::write(&release, b"").unwrap();
        wait_for_squeezed_after(&mut pty, "reply one ed2", edit_at, "the end of the turn");
        pty.read_for(Duration::from_millis(500));
        quit_and_check(&mut pty);
    }

    /// `.set` for a key that saves the RAG is queued like a prompt during
    /// a turn: it shows in the `pending:` strip and is not confirmed for
    /// the next turn.
    #[test]
    fn a_side_effecting_dot_set_typed_mid_stream_is_queued() {
        let dir = fresh_config_dir("set-queued-key");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![Reply::Streamed(vec![
            Chunk::Text("part one rq6 ".to_string()),
            Chunk::WaitFor(release.clone()),
            Chunk::Text("reply one rq6".to_string()),
        ])]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = spawn_tui(&dir, &[]);

        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let turn_at = pty.raw().len();
        pty.send(b"first prompt rq6\r").unwrap();
        wait_for_squeezed_after(&mut pty, "part one rq6", turn_at, "the held stream");
        pty.read_for(Duration::from_millis(300));

        let set_at = pty.raw().len();
        pty.send(b".set rag_top_k 3\r").unwrap();
        wait_for_squeezed_after(&mut pty, "pending:", set_at, "the queued `.set rag_top_k`");
        pty.read_for(Duration::from_millis(500));
        let shown = since(&pty, set_at);
        assert!(
            !squeezed(&shown).contains(&squeezed("applies from the next turn")),
            "a RAG-saving `.set` was taken for the next turn instead of queued:\n{shown}"
        );
        assert_eq!(fake.served(), 1, "`.set` reached the model as a prompt");

        fs::write(&release, b"").unwrap();
        wait_for_squeezed_after(&mut pty, "reply one rq6", set_at, "the end of the turn");
        pty.read_for(Duration::from_millis(800));
        quit_clearing_any_draft(&mut pty);
    }
}

mod vault_popup {
    //! The vault pop-up as a first-time user meets it: a cold vault opens
    //! empty, the add form stores a secret, the "used by" column names the
    //! MCP server that refers to it, `r` reveals the value until the
    //! highlight moves, the add form warns before it overwrites, `u`
    //! replaces a value, delete asks first and names the reference, and no
    //! value reaches the screen or a file in plain text except while
    //! revealed.
    use std::fs;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const UP: &[u8] = b"\x1b[A";
    const TAB: &[u8] = b"\t";
    const CTRL_S: &[u8] = b"\x13";
    const ENTER: &[u8] = b"\r";
    const HEADER: &str = ".vault·Alt+Ov";
    const EMPTY_COMPOSER: &str = "Typeapromptora.command";

    fn boot(scenario: &str, mcp_json: Option<&str>) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "");
        secure_vault_password_file(&dir);
        if let Some(json) = mcp_json {
            fs::write(dir.join("mcp.json"), json).unwrap();
        }
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 36, 120, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    /// The footer count of an empty vault, in either wording.
    fn says_empty(f: &str) -> bool {
        f.contains("0secrets") || f.to_lowercase().contains("nosecrets")
    }

    fn open_vault(pty: &mut Pty) -> String {
        key(pty, ALT_O);
        key(pty, b"v");
        frame(pty, |f| f.contains(HEADER) && f.contains("secret"))
    }

    /// `n`, the name, Tab, the value, Ctrl+S; hands back the frame once
    /// the list shows `name` with the form closed.
    fn add_secret(pty: &mut Pty, name: &str, value: &str) -> String {
        key(pty, b"n");
        let form = frame(pty, |f| f.contains("Addasecret"));
        assert!(
            form.contains("Addasecret"),
            "`n` opened no add form:\n{form}"
        );
        pty.send(name.as_bytes()).unwrap();
        key(pty, TAB);
        pty.send(value.as_bytes()).unwrap();
        key(pty, CTRL_S);
        frame(pty, |f| f.contains(name) && !f.contains("Addasecret"))
    }

    /// A cold vault opens through Alt+O v with its header, no crash and
    /// no row; Esc goes back to the composer.
    #[test]
    fn a_cold_vault_opens_empty_and_esc_closes_it() {
        let (mut pty, _guard) = boot("probe-vault-cold", None);
        let open = open_vault(&mut pty);
        assert!(
            open.contains("Vault") && open.contains(HEADER),
            "Alt+O v did not open the vault pop-up:\n{open}"
        );
        assert!(
            says_empty(&open),
            "an empty vault does not say it holds no secrets:\n{open}"
        );
        key(&mut pty, ESC);
        let back = frame(&mut pty, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains(HEADER)
        });
        assert!(
            back.contains(EMPTY_COMPOSER) && !back.contains(HEADER),
            "Esc did not close the vault pop-up:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// Add stores the secret without painting its value; `r` paints it,
    /// moving the highlight clears it, and adding the same name again
    /// warns before anything is saved. Nothing in the config dir holds
    /// the value in plain text.
    #[test]
    fn add_reveal_clears_on_move_and_overwrite_warns_before_save() {
        let (mut pty, guard) = boot("probe-vault-add", None);
        let start = pty.raw().len();
        open_vault(&mut pty);
        let after_a = add_secret(&mut pty, "AAA_K9", "v4lueAk9q");
        assert!(
            after_a.contains("AAA_K9"),
            "AAA_K9 is not listed:\n{after_a}"
        );
        let listed = add_secret(&mut pty, "BBB_K9", "v4lueBk9q");
        assert!(
            listed.contains("AAA_K9") && listed.contains("BBB_K9"),
            "both secrets are not listed:\n{listed}"
        );
        let before_reveal = since(&pty, start);
        assert!(
            !before_reveal.contains("v4lueAk9q") && !before_reveal.contains("v4lueBk9q"),
            "a value was painted before `r`:\n{before_reveal}"
        );

        key(&mut pty, UP);
        key(&mut pty, UP);
        let at = pty.raw().len();
        key(&mut pty, b"r");
        let shown = frame(&mut pty, |f| {
            f.contains("v4lueAk9q") || f.contains("v4lueBk9q")
        });
        assert!(
            shown.contains("v4lueAk9q") || shown.contains("v4lueBk9q"),
            "`r` did not reveal the highlighted value:\n{}",
            since(&pty, at)
        );
        let revealed = if shown.contains("v4lueAk9q") {
            "v4lueAk9q"
        } else {
            "v4lueBk9q"
        };
        key(&mut pty, DOWN);
        let moved = frame(&mut pty, |f| !f.contains(revealed));
        assert!(
            !moved.contains(revealed)
                && !moved.contains("v4lueAk9q")
                && !moved.contains("v4lueBk9q"),
            "the revealed value stayed on screen after the highlight moved:\n{moved}"
        );
        key(&mut pty, UP);
        let back = frame(&mut pty, |f| f.contains(HEADER));
        assert!(
            !back.contains(revealed),
            "moving back re-revealed the value without `r`:\n{back}"
        );

        key(&mut pty, b"n");
        let _ = frame(&mut pty, |f| f.contains("Addasecret"));
        pty.send(b"AAA_K9").unwrap();
        let warned = frame(&mut pty, |f| f.contains("Alreadyinthevault"));
        assert!(
            warned.contains("Alreadyinthevault") && warned.contains("Addasecret"),
            "typing an existing name gave no overwrite warning before save:\n{warned}"
        );
        key(&mut pty, ESC);
        let closed = frame(&mut pty, |f| {
            !f.contains("Addasecret") && f.contains(HEADER)
        });
        assert!(
            !closed.contains("Addasecret") && closed.contains("AAA_K9"),
            "Esc on the add form did not go back to the list:\n{closed}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);

        for path in walk(&guard.0) {
            let bytes = fs::read(&path).unwrap_or_default();
            let text = String::from_utf8_lossy(&bytes);
            assert!(
                !text.contains("v4lueAk9q") && !text.contains("v4lueBk9q"),
                "{} holds a secret value in plain text",
                path.display()
            );
        }
    }

    /// Adding a name the vault already holds replaces its value: one
    /// entry stays, and a reveal shows the new value and not the old.
    #[test]
    fn saving_over_a_warned_name_replaces_its_value() {
        let (mut pty, _guard) = boot("probe-vault-overwrite", None);
        open_vault(&mut pty);
        add_secret(&mut pty, "OVR_K9", "firstV4lk9");
        let after = add_secret(&mut pty, "OVR_K9", "secondV4lk9");
        assert!(
            after.contains("1secret"),
            "saving over 'OVR_K9' did not keep a single entry:\n{after}"
        );
        let reported = frame(&mut pty, |f| f.contains("updatedinthevault"));
        assert!(
            reported.contains("updatedinthevault"),
            "saving over 'OVR_K9' showed no update banner:\n{reported}"
        );
        key(&mut pty, b"r");
        let shown = frame(&mut pty, |f| {
            f.contains("secondV4lk9") || f.contains("firstV4lk9")
        });
        assert!(
            shown.contains("secondV4lk9") && !shown.contains("firstV4lk9"),
            "after saving over 'OVR_K9' the reveal does not show the new value:\n{shown}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// A key pressed while a save runs leaves no "another action is
    /// running" reason behind once the save reports.
    #[test]
    fn a_key_pressed_while_a_save_runs_leaves_no_stale_disabled_reason() {
        let (mut pty, _guard) = boot("probe-vault-stale-block", None);
        open_vault(&mut pty);
        add_secret(&mut pty, "STL_K9", "oldV4lk9");
        key(&mut pty, b"u");
        let _ = frame(&mut pty, |f| f.contains("Ctrl+S"));
        pty.send(b"newV4lk9").unwrap();
        // Ctrl+S and a key with no action in one write: the key lands
        // while the save is still running.
        key(&mut pty, b"\x13x");
        let done = frame(&mut pty, |f| f.contains("updatedinthevault"));
        assert!(
            done.contains("updatedinthevault"),
            "the update reported no result:\n{done}"
        );
        pty.read_for(std::time::Duration::from_secs(2));
        let settled = frame(&mut pty, |f| !f.contains("Anotheractionisrunning"));
        assert!(
            !settled.contains("Anotheractionisrunning"),
            "the finished save left 'Another action is running' on the actions:\n{settled}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// A save in the sandbox shows the sandbox refusal and never paints
    /// the value.
    #[test]
    fn a_save_in_the_sandbox_shows_the_refusal() {
        let dir = fresh_config_dir("probe-vault-sandbox");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "");
        secure_vault_password_file(&dir);
        let mut pty = spawn_tui(&dir, &[("IS_SANDBOX", "1")]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, ALT_O);
        key(&mut pty, b"v");
        let _ = frame(&mut pty, |f| f.contains(HEADER) && f.contains("secret"));
        key(&mut pty, b"n");
        let _ = frame(&mut pty, |f| f.contains("Addasecret"));
        pty.send(b"SBX_K9").unwrap();
        key(&mut pty, TAB);
        pty.send(b"sbxV4lk9").unwrap();
        key(&mut pty, CTRL_S);
        let refused = frame(&mut pty, |f| f.to_lowercase().contains("sandbox"));
        assert!(
            refused.to_lowercase().contains("sandbox") && !refused.contains("sbxV4lk9"),
            "a save in the sandbox did not show the sandbox refusal:\n{refused}"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// `u` replaces the value: a reveal afterwards shows the new one and
    /// not the old.
    #[test]
    fn update_replaces_the_value() {
        let (mut pty, _guard) = boot("probe-vault-update", None);
        open_vault(&mut pty);
        add_secret(&mut pty, "UPD_K9", "oldV4lk9");
        key(&mut pty, b"u");
        let form = frame(&mut pty, |f| f.contains("UPD_K9") && f.contains("Ctrl+S"));
        assert!(
            form.contains("Ctrl+S"),
            "`u` opened no update form:\n{form}"
        );
        pty.send(b"newV4lk9").unwrap();
        key(&mut pty, CTRL_S);
        let done = frame(&mut pty, |f| f.contains("updatedinthevault"));
        assert!(
            done.contains("updatedinthevault"),
            "the update reported no result:\n{done}"
        );
        // The run is over once its result shows: after a short settle the
        // other actions are free again.
        pty.read_for(std::time::Duration::from_secs(2));
        let settled = frame(&mut pty, |f| !f.contains("Anotheractionisrunning"));
        assert!(
            !settled.contains("Anotheractionisrunning"),
            "the actions still say another action is running after the update finished:\n{settled}"
        );
        key(&mut pty, b"r");
        let shown = frame(&mut pty, |f| {
            f.contains("newV4lk9") || f.contains("oldV4lk9")
        });
        assert!(
            shown.contains("newV4lk9") && !shown.contains("oldV4lk9"),
            "after `u` the reveal does not show the new value:\n{shown}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// An MCP server whose header refers to the secret shows in "used
    /// by"; `D` asks first, names the server, keeps it on Enter by
    /// default, and deletes it only on the explicit choice.
    #[test]
    fn used_by_names_the_server_and_delete_asks_first() {
        let mcp = r#"{"mcpServers":{"docs-k9":{"type":"http","url":"http://127.0.0.1:9/mcp","headers":{"Authorization":"Bearer {{DOCS_K9}}"}}}}"#;
        let (mut pty, _guard) = boot("probe-vault-delete", Some(mcp));
        open_vault(&mut pty);
        add_secret(&mut pty, "DOCS_K9", "docsV4lk9");
        // Reopen so the "used by" scan runs on the stored secret.
        key(&mut pty, ESC);
        let _ = frame(&mut pty, |f| f.contains(EMPTY_COMPOSER));
        let list = open_vault(&mut pty);
        let list = if list.contains("docs-k9") {
            list
        } else {
            frame(&mut pty, |f| f.contains("docs-k9"))
        };
        assert!(
            list.contains("DOCS_K9") && list.contains("docs-k9"),
            "the used-by column does not name MCP server 'docs-k9':\n{list}"
        );

        key(&mut pty, b"D");
        let dialog = frame(&mut pty, |f| f.contains("Delete'DOCS_K9'?"));
        assert!(
            dialog.contains("Delete'DOCS_K9'?")
                && dialog.contains("'docs-k9'")
                && dialog.contains("Keepit"),
            "`D` did not ask first, naming 'docs-k9':\n{dialog}"
        );
        key(&mut pty, ENTER);
        let kept = frame(&mut pty, |f| !f.contains("Keepit") && f.contains(HEADER));
        assert!(
            kept.contains("DOCS_K9") && !kept.contains("Keepit"),
            "Enter on the default choice did not keep the secret:\n{kept}"
        );

        key(&mut pty, b"D");
        let _ = frame(&mut pty, |f| f.contains("Keepit"));
        key(&mut pty, DOWN);
        key(&mut pty, ENTER);
        pty.read_for(HOTKEY_GAP);
        let gone = frame(&mut pty, |f| !f.contains("Keepit") && says_empty(f));
        assert!(
            !gone.contains("Keepit") && says_empty(&gone),
            "the confirmed delete did not empty the vault:\n{gone}"
        );
        key(&mut pty, ESC);
        let _ = frame(&mut pty, |f| f.contains(EMPTY_COMPOSER));
        let at = pty.raw().len();
        pty.send(b".vault list\r").unwrap();
        let _ = wait_for_squeezed_after(&mut pty, ".vaultlist", at, "`.vault list`");
        pty.read_for(HOTKEY_GAP);
        let after = squeezed(&since(&pty, at));
        assert!(
            !after
                .rsplit(".vaultlist")
                .next()
                .unwrap_or("")
                .contains("DOCS_K9"),
            "`.vault list` still lists DOCS_K9 after the confirmed delete:\n{after}"
        );
        quit_and_check(&mut pty);
    }

    /// `?` inside the pop-up lists its keys.
    #[test]
    fn key_help_lists_the_vault_keys() {
        let (mut pty, _guard) = boot("probe-vault-help", None);
        open_vault(&mut pty);
        key(&mut pty, b"?");
        let mut help = frame(&mut pty, |f| f.contains("Keys"));
        for _ in 0..15 {
            if help.contains("reveal") && help.contains("update") && help.contains("delete") {
                break;
            }
            key(&mut pty, b"\x1b[6~");
            let at = repaint_in_place(&mut pty);
            help.push_str(&squeezed(&since(&pty, at)));
        }
        for word in ["reveal", "update", "delete", "add"] {
            assert!(
                help.to_lowercase().contains(word),
                "the key help does not list the vault's '{word}' key:\n{help}"
            );
        }
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }
}

mod macro_run_on_a_terminal {
    //! A prompt-less `--macro` run on a terminal starts no shell, so its
    //! tools are told the REPL's `COYOTE_UI` even where a bare run would
    //! start the full-screen UI.
    use std::fs;

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::tui_harness::*;

    const UI_RECORD_TOOL: &str = "#!/usr/bin/env bash\n\
    \n\
    # @describe Record the UI the tool runs under.\n\
    # @option --out! Path to write the UI name to.\n\
    \n\
    # @env LLM_OUTPUT=/dev/stdout The output path\n\
    \n\
    main() {\n\
    \x20   local out\n\
    \x20   out=\"$(jq -r '.out' <<< \"$LLM_TOOL_RAW_JSON\")\"\n\
    \x20   printf '%s' \"${COYOTE_UI:-unset}\" > \"$out.part\"\n\
    \x20   mv \"$out.part\" \"$out\"\n\
    \x20   echo \"fixture recorded ui m3q\" >> \"$LLM_OUTPUT\"\n\
    }\n";

    fn ui_seen_by_a_macro_tool(scenario: &str, extra: &str) -> String {
        let dir = fresh_config_dir(scenario);
        let _guard = TempDirGuard(dir.clone());
        let out = dir.join("ui-seen");
        let fake = FakeLlm::start(vec![
            Reply::ToolCall {
                name: "fixture_ui".to_string(),
                arguments: format!("{{\"out\": \"{}\"}}", out.display()),
            },
            Reply::Text("macro done k8v".to_string()),
        ]);
        write_fake_llm_config_with(&dir, &fake, extra);
        write_tool(&dir, "fixture_ui.sh", UI_RECORD_TOOL);
        write_macro(&dir, "ui", &["\"call the ui tool\""]);
        let mut pty = spawn_with_args(&dir, &[], &["--macro", "ui"]);
        wait_for_file(&mut pty, &out, "the macro tool's COYOTE_UI record");
        let transcript = pty.wait_for("tty-probe-done", PTY_DEADLINE).unwrap();
        assert_eq!(exit_code(&transcript), 0, "{transcript}");
        assert_tty_restored(&transcript);
        fs::read_to_string(&out).unwrap()
    }

    /// No `ui` key: a bare run on this terminal would be the TUI, but the
    /// macro's tool is told `repl`.
    #[test]
    fn a_macro_run_on_a_tty_tells_its_tool_the_repl_by_default() {
        let seen = ui_seen_by_a_macro_tool("probe-macro-ui-default", "");
        assert_eq!(
            seen, "repl",
            "a --macro run on a tty told its tool {seen:?}"
        );
    }

    /// `ui: tui` in the config does not make a macro run the TUI's.
    #[test]
    fn a_macro_run_on_a_tty_tells_its_tool_the_repl_under_ui_tui() {
        let seen = ui_seen_by_a_macro_tool("probe-macro-ui-key", "ui: tui\n");
        assert_eq!(
            seen, "repl",
            "a --macro run on a tty under `ui: tui` told its tool {seen:?}"
        );
    }
}

mod welcome_and_footer {
    //! The welcome wordmark at each width and under NO_COLOR.
    use super::common::tui_harness::*;
    use super::welcome_sweep::{sweep_settled_at, white_in};

    /// Two rows of the small "coyote" wordmark, squeezed of spaces.
    const MARK_ROWS: [&str; 2] = [r"/_/_\||/_\_/-_)", r"\__\___/\_,\___/\__\___|"];

    /// Two rows of the wide "COYOTE" wordmark, squeezed of spaces.
    const BIG_MARK_ROWS: [&str; 2] = [
        "██╔════╝██╔═══██╗╚██╗██╔╝██╔═══██╗╚══██╔══╝██╔════╝",
        "╚██████╗╚██████╔╝██║╚██████╔╝██║███████╗",
    ];

    fn shows_mark(frame: &str) -> bool {
        let flat = squeezed(frame);
        MARK_ROWS.iter().all(|row| flat.contains(row))
    }

    fn shows_big_mark(frame: &str) -> bool {
        let flat = squeezed(frame);
        BIG_MARK_ROWS.iter().all(|row| flat.contains(row))
    }

    /// The welcome shows the wide wordmark from 54 columns, the small one
    /// below that down to 40x20, and neither on a terminal narrower than
    /// the small one, keeping the version under each and on its own.
    #[test]
    fn the_welcome_wordmark_narrows_to_the_small_one_and_then_leaves() {
        let dir = fresh_config_dir("welcome-logo");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let version = concat!("v", env!("CARGO_PKG_VERSION"));
        // The wordmark builds in over the first frames; once the startup
        // animation is over each repaint shows it whole.
        pty.read_for(std::time::Duration::from_millis(3700));

        // The pty starts at 100x40, so 101 columns forces a full repaint.
        let at = repaint_until(&mut pty, 40, 101, |f| {
            shows_big_mark(f) && f.contains(version)
        });
        let wide = since(&pty, at);
        assert!(shows_big_mark(&wide), "no wide wordmark at 101x40:\n{wide}");
        assert!(!shows_mark(&wide), "the small wordmark at 101x40:\n{wide}");
        assert!(wide.contains(version), "no version at 101x40:\n{wide}");

        let at = repaint_until(&mut pty, 24, 53, |f| shows_mark(f) && !shows_big_mark(f));
        let fallback = since(&pty, at);
        assert!(
            shows_mark(&fallback) && !shows_big_mark(&fallback),
            "no small wordmark in place of the wide one at 53x24:\n{fallback}"
        );

        let at = repaint_until(&mut pty, 20, 40, |f| shows_mark(f) && f.contains(version));
        let small = since(&pty, at);
        assert!(shows_mark(&small), "no wordmark at 40x20:\n{small}");
        assert!(small.contains(version), "no version at 40x20:\n{small}");

        let at = repaint_showing(&mut pty, 40, 24, &[version]);
        let narrow = since(&pty, at);
        assert!(
            !shows_mark(&narrow) && !shows_big_mark(&narrow),
            "the wordmark is drawn at 24 columns:\n{narrow}"
        );
        assert!(
            squeezed(&narrow).contains(version),
            "the welcome lost its version at 24 columns:\n{narrow}"
        );

        let at = repaint_until(&mut pty, 40, 100, shows_big_mark);
        let back = since(&pty, at);
        assert!(
            shows_big_mark(&back),
            "the wordmark did not come back at 100 columns:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// The wordmark's startup animation repaints the screen for a few
    /// seconds and then stops: an idle TUI writes nothing more to the
    /// terminal. The quiet span is measured from the sweep's settled
    /// paint, so it holds on a host that runs the sweep late.
    #[test]
    fn the_welcome_sweep_runs_at_startup_and_then_goes_quiet() {
        let dir = fresh_config_dir("welcome-sweep");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        // What arrives after the first frame is the sweep's repainting.
        let booted = pty.raw().len();
        pty.read_for(std::time::Duration::from_millis(400));
        let painted = pty.raw().len() - booted;
        assert!(
            painted > 0,
            "the sweep repainted nothing after the first frame"
        );
        let settled = pty.read_until(booted, PTY_DEADLINE, |raw| {
            sweep_settled_at(raw, 0).is_some()
        });
        assert!(
            settled,
            "the sweep never painted the settled wordmark after its band: {:?}",
            String::from_utf8_lossy(&pty.raw()[booted..])
        );
        let settled_at = booted + sweep_settled_at(&pty.raw()[booted..], 0).unwrap();
        pty.read_for(std::time::Duration::from_millis(1500));
        let after = &pty.raw()[settled_at..];
        assert!(
            !white_in(after),
            "the sweep painted its band again after it settled: {:?}",
            String::from_utf8_lossy(after)
        );
        assert!(
            after.is_empty(),
            "the idle TUI kept writing after the sweep: {:?}",
            String::from_utf8_lossy(after)
        );
        quit_and_check(&mut pty);
    }

    /// Under NO_COLOR the welcome screen, wordmark included, carries no
    /// foreground or background color.
    #[test]
    fn no_color_draws_the_welcome_coyote_without_color() {
        let dir = fresh_config_dir("welcome-no-color");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[("NO_COLOR", "1")]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();

        // The pty starts at 100x40, so 101 columns forces a full repaint.
        let at = repaint_until(&mut pty, 40, 101, shows_big_mark);
        let frame = since(&pty, at);
        assert!(shows_big_mark(&frame), "no wordmark at 101x40:\n{frame}");
        let colored: Vec<Vec<u16>> = sgr_params(&pty.raw()[at..])
            .into_iter()
            .filter(|p| {
                p.iter().any(|&n| {
                    (30..=37).contains(&n)
                        || (40..=47).contains(&n)
                        || (90..=97).contains(&n)
                        || (100..=107).contains(&n)
                        || n == 38
                        || n == 48
                })
            })
            .collect();
        assert!(
            colored.is_empty(),
            "NO_COLOR frame still sets colors: {colored:?}\n{frame}"
        );
        quit_and_check(&mut pty);
    }
}

mod popup_leave_lines_under_every_prefix {
    //! A pop-up action that leaves (or stays) with a command line runs it
    //! as a command whatever `command_prefix` is: under `slash` a role or
    //! a RAG picked from its pop-up becomes active and Clients `a` opens
    //! the Sign in pop-up; under `dot` and `both` an agent and a model
    //! still start. None of them sends a request to the model.
    use std::fs;
    use std::path::Path;

    use super::common::fake_llm::FakeLlm;
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const AGENT: &str = "zq-lead";
    const MODEL: &str = "zeta-model-p7d";

    fn boot_with(
        scenario: &str,
        fake: &FakeLlm,
        prefix: &str,
        seed: impl Fn(&Path),
    ) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_fake_llm_config_with(&dir, fake, &format!("command_prefix: {prefix}\n"));
        seed(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 36, 120, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn filter(pty: &mut Pty, text: &str) {
        key(pty, b"/");
        pty.send(text.as_bytes()).unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
    }

    fn seed_roles(dir: &Path) {
        let roles = dir.join("roles");
        fs::create_dir_all(&roles).unwrap();
        fs::write(roles.join("probe-rev.md"), "You review diffs p7d.\n").unwrap();
    }

    fn seed_rags(dir: &Path) {
        replace_in_config(
            dir,
            "\x20     - name: fake-model\n",
            "\x20     - name: fake-embed\n\
             \x20       type: embedding\n\
             \x20       max_input_tokens: 2048\n\
             \x20       default_chunk_size: 1000\n\
             \x20       max_batch_size: 100\n\
             \x20     - name: fake-model\n",
        );
        let rags = dir.join("rags");
        fs::create_dir_all(&rags).unwrap();
        fs::write(
            rags.join("beta-p7d.yaml"),
            "embedding_model: fake:fake-embed\nchunk_size: 1000\nchunk_overlap: 50\n\
             top_k: 4\ndocument_paths: []\nfiles: {}\n",
        )
        .unwrap();
    }

    fn seed_agent_and_model(dir: &Path) {
        replace_in_config(
            dir,
            "\x20     - name: fake-model\n",
            &format!(
                "\x20     - name: {MODEL}\n\
                 \x20       max_input_tokens: 100000\n\
                 \x20     - name: fake-model\n"
            ),
        );
        let agent_dir = dir.join("agents").join(AGENT);
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {AGENT}\ninstructions: You lead.\n"),
        )
        .unwrap();
    }

    /// Under slash, Enter on a role in the Roles pop-up enters the role,
    /// echoes `/role probe-rev` and sends nothing to the model.
    #[test]
    fn slash_enter_on_a_role_enters_it_without_a_model_request() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, _guard) = boot_with("probe-p7d-slash-role", &fake, "slash", seed_roles);
        key(&mut pty, ALT_O);
        key(&mut pty, b"r");
        frame(&mut pty, |f| f.contains("\u{250c}Roles"));
        filter(&mut pty, "probe-rev");
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(&mut pty, "entered role probe-rev", at, "the role divider");
        let seen = squeezed(&since(&pty, at));
        assert!(seen.contains("/roleprobe-rev"), "no `/role` echo:\n{seen}");
        pty.read_for(HOTKEY_GAP);
        assert_eq!(
            fake.served(),
            0,
            "using the role sent a request to the model"
        );
        quit_and_check(&mut pty);
    }

    /// Under slash, Enter on a named RAG makes it active (the reopened
    /// pop-up names it) and sends nothing to the model.
    #[test]
    fn slash_enter_on_a_rag_makes_it_active_without_a_model_request() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, _guard) = boot_with("probe-p7d-slash-rag", &fake, "slash", seed_rags);
        key(&mut pty, ALT_O);
        key(&mut pty, b"g");
        let mut seen = frame(&mut pty, |f| f.contains("beta-p7d"));
        for _ in 0..4 {
            if seen.contains("beta-p7d.yaml") {
                break;
            }
            key(&mut pty, DOWN);
            seen = frame(&mut pty, |f| f.contains("beta-p7d"));
        }
        assert!(
            seen.contains("beta-p7d.yaml"),
            "never reached beta-p7d:\n{seen}"
        );
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(&mut pty, "/rag beta-p7d", at, "the rag command's echo");
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, ALT_O);
        key(&mut pty, b"g");
        let again = frame(&mut pty, |f| f.contains("'beta-p7d'active"));
        assert!(
            again.contains("'beta-p7d'active"),
            "the picked RAG is not active:\n{again}"
        );
        key(&mut pty, ESC);
        pty.read_for(HOTKEY_GAP);
        assert_eq!(
            fake.served(),
            0,
            "using the RAG sent a request to the model"
        );
        quit_and_check(&mut pty);
    }

    /// Under slash, Clients `a` on an OAuth client opens the Sign in
    /// pop-up for it (no browser: `o` is never pressed); Ctrl+C cancels
    /// with nothing saved, and the model got no request.
    #[test]
    fn slash_clients_a_opens_the_sign_in_popup() {
        let fake = FakeLlm::start(Vec::new());
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let seed = |dir: &Path| {
            replace_in_config(
                dir,
                "workspace_instructions: false\n",
                &format!(
                    "\x20 - type: openai-compatible\n\
                     \x20   name: demo-p7d\n\
                     \x20   api_base: http://127.0.0.1:1/v1\n\
                     \x20   auth: oauth\n\
                     \x20   oauth:\n\
                     \x20     client_id: demo-id\n\
                     \x20     token_url: http://127.0.0.1:1/token\n\
                     \x20     authorize_url: http://127.0.0.1:1/authorize\n\
                     \x20     redirect_port: {port}\n\
                     \x20   models:\n\
                     \x20     - name: d1\n\
                     \x20       max_input_tokens: 1000\n\
                     workspace_instructions: false\n"
                ),
            );
        };
        let (mut pty, _guard) = boot_with("probe-p7d-slash-signin", &fake, "slash", seed);
        key(&mut pty, ALT_O);
        key(&mut pty, b"c");
        frame(&mut pty, |f| f.contains("\u{250c}Clients"));
        filter(&mut pty, "demo-p7d");
        let at = pty.raw().len();
        key(&mut pty, b"a");
        let shown =
            wait_for_squeezed_after(&mut pty, "Sign in to 'demo-p7d'", at, "the Sign in pop-up");
        assert!(!shown.contains("Unknowncommand"), "{shown}");
        let at = pty.raw().len();
        key(&mut pty, CTRL_C);
        wait_for_squeezed_after(&mut pty, "Sign-in cancelled", at, "the cancel");
        pty.read_for(HOTKEY_GAP);
        assert_eq!(fake.served(), 0, "sign-in sent a request to the model");
        // Esc dismisses what the cancel left in the pane, then Clients.
        let mut closed = String::new();
        for _ in 0..3 {
            key(&mut pty, ESC);
            pty.read_for(HOTKEY_GAP);
            closed = frame(&mut pty, |f| f.contains("yourturn"));
            if !closed.contains("\u{250c}Clients") {
                break;
            }
        }
        assert!(
            !closed.contains("\u{250c}Clients"),
            "Esc left Clients open:\n{closed}"
        );
        quit_clearing_any_draft(&mut pty);
    }

    /// Under `both`, starting an agent from the Agents pop-up still runs
    /// `.agent <name>`: the footer names it and the model got no request.
    #[test]
    fn both_starting_an_agent_from_its_popup_still_runs_it() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, _guard) =
            boot_with("probe-p7d-both-agent", &fake, "both", seed_agent_and_model);
        key(&mut pty, ALT_O);
        key(&mut pty, b"a");
        frame(&mut pty, |f| f.contains("\u{250c}Agents"));
        filter(&mut pty, AGENT);
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(&mut pty, &format!(".agent{AGENT}"), at, "the agent echo");
        let active = format!("{AGENT}.fake:fake-model");
        let footer = frame(&mut pty, |f| {
            !f.contains("\u{250c}Agents") && f.contains(&active)
        });
        assert!(
            footer.contains(&active),
            "the agent is not active:\n{footer}"
        );
        pty.read_for(HOTKEY_GAP);
        assert_eq!(
            fake.served(),
            0,
            "starting the agent sent a request to the model"
        );
        quit_declining_save(&mut pty);
    }

    /// Under `dot`, picking a model from the Models pop-up still runs
    /// `.model <id>`: the footer shows it and the model got no request.
    #[test]
    fn dot_picking_a_model_from_its_popup_still_runs_it() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, _guard) =
            boot_with("probe-p7d-dot-model", &fake, "dot", seed_agent_and_model);
        key(&mut pty, ALT_O);
        key(&mut pty, b"o");
        frame(&mut pty, |f| f.contains(MODEL));
        filter(&mut pty, MODEL);
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(
            &mut pty,
            &format!(".modelfake:{MODEL}"),
            at,
            "the model echo",
        );
        let active = format!("fake:{MODEL}.nosession");
        let footer = frame(&mut pty, |f| f.contains(&active));
        assert!(
            footer.contains(&active),
            "the model is not active:\n{footer}"
        );
        pty.read_for(HOTKEY_GAP);
        assert_eq!(
            fake.served(),
            0,
            "picking the model sent a request to the model"
        );
        quit_and_check(&mut pty);
    }
}

#[cfg(unix)]
mod agent_listings_read_no_session_file {
    //! Listing agents and their saved sessions reads directory metadata
    //! alone. A saved session that is a named pipe blocks whoever opens it,
    //! so a listing that still paints beside one never read it. The Agents
    //! list, the Sessions pop-up, the start form and the resume view each
    //! paint with such a pipe in place; the start form and the resume view
    //! read the chosen agent and the chosen session alone.
    use std::fs;
    use std::path::Path;
    use std::process::Command;
    use std::time::{Duration, SystemTime};

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ROWS: u16 = 40;
    const COLS: u16 = 130;
    const ALT_O: &[u8] = b"\x1bo";
    const AGENTS: &str = "\u{250c}Agents";
    const DAY: u64 = 86_400;

    fn write_agent(dir: &Path, name: &str, extra: &str) {
        let agent_dir = dir.join("agents").join(name);
        fs::create_dir_all(agent_dir.join("sessions")).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {name}\ninstructions: be brief\n{extra}"),
        )
        .unwrap();
    }

    fn session(dir: &Path, agent: &str, name: &str, body: &str, age_secs: u64) {
        let path = dir
            .join("agents")
            .join(agent)
            .join("sessions")
            .join(format!("{name}.yaml"));
        fs::write(&path, body).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(age_secs))
            .unwrap();
    }

    /// A saved session of `agent` that is a named pipe: reading it blocks
    /// until a writer opens it, which none does.
    fn pipe(dir: &Path, agent: &str, name: &str) {
        let path = dir
            .join("agents")
            .join(agent)
            .join("sessions")
            .join(format!("{name}.yaml"));
        let status = Command::new("mkfifo").arg(&path).status().unwrap();
        assert!(status.success(), "mkfifo {}", path.display());
    }

    /// Agent `writer` (variable `audience`) with saved session `launch`
    /// (2 messages, audience `devsq9v`) and `torn` (not YAML), and agent
    /// `stuck` with no variables and a `broken` session that is not YAML.
    fn seed(dir: &Path) {
        write_dry_run_config_with(dir, "");
        write_agent(
            dir,
            "writer",
            "description: Drafts q9w\n\
             variables:\n\
             \x20 - name: audience\n\
             \x20   description: who reads it\n",
        );
        session(
            dir,
            "writer",
            "launch",
            "model: dryrun:dry-model\n\
             agent_variables:\n  audience: devsq9v\n\
             messages:\n  - role: user\n    content: a\n  - role: assistant\n    content: b\n",
            DAY,
        );
        session(dir, "writer", "torn", "messages: [unclosed\n", 5 * DAY);
        write_agent(dir, "stuck", "description: Stuck q9s\n");
        session(dir, "stuck", "broken", "messages: [unclosed\n", 2 * DAY);
    }

    fn boot(dir: &Path) -> Pty {
        let mut pty = spawn_tui(dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(ROWS, COLS).unwrap();
        pty.read_for(HOTKEY_GAP);
        pty
    }

    fn screen(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, ROWS, COLS, |f| shows(&squeezed(f)));
        screen_after(pty.raw(), at, ROWS, COLS).join("\n")
    }

    /// Opens the Agents list and puts the highlight on `writer`.
    fn open_agents_on_writer(pty: &mut Pty) -> String {
        pty.send(b".agent\r").unwrap();
        let at = repaint_until(pty, ROWS, COLS, |f| {
            let f = squeezed(f);
            f.contains(AGENTS) && f.contains("q9w") && f.contains("q9s")
        });
        let grid = screen_after(pty.raw(), at, ROWS, COLS);
        let row = |marker: &str| grid.iter().position(|r| r.contains(marker));
        if let (Some(target), Some(cursor)) = (row("q9w"), row("\u{25b8} ")) {
            let step: &[u8] = if target > cursor { DOWN } else { b"\x1b[A" };
            for _ in 0..target.abs_diff(cursor) {
                key(pty, step);
            }
        }
        grid.join("\n")
    }

    /// Enter on `writer` opens the chooser, whose counts load for writer.
    fn open_writer_chooser(pty: &mut Pty) -> String {
        key(pty, b"\r");
        screen(pty, |f| {
            f.contains("Resumeasavedsession") && f.contains("2messages")
        })
    }

    fn leave(pty: &mut Pty) {
        for _ in 0..3 {
            key(pty, ESC);
        }
        quit_declining_save(pty);
    }

    /// The Agents list paints every agent with its saved-session count
    /// although one of stuck's sessions is a pipe and another is not YAML,
    /// and no row is left loading.
    #[test]
    fn the_agents_list_paints_beside_a_session_that_cannot_be_read() {
        let dir = fresh_config_dir("probe-agents-list-pipe");
        let _guard = TempDirGuard(dir.clone());
        seed(&dir);
        pipe(&dir, "stuck", "pipe");
        let mut pty = boot(&dir);

        let frame = open_agents_on_writer(&mut pty);
        let flat = squeezed(&frame);
        assert!(flat.contains("stuckStuckq9s2"), "stuck's row:\n{frame}");
        assert!(flat.contains("writerDraftsq9w2"), "writer's row:\n{frame}");
        assert!(
            !flat.contains("Loading"),
            "the list is still loading:\n{frame}"
        );
        leave(&mut pty);
    }

    /// The Sessions pop-up lists stuck's pipe and broken sessions by name
    /// beside writer's.
    #[test]
    fn the_sessions_popup_lists_a_session_that_cannot_be_read() {
        let dir = fresh_config_dir("probe-sessions-popup-pipe");
        let _guard = TempDirGuard(dir.clone());
        seed(&dir);
        pipe(&dir, "stuck", "pipe");
        let mut pty = boot(&dir);

        key(&mut pty, ALT_O);
        key(&mut pty, b"s");
        let frame = screen(&mut pty, |f| {
            f.contains("\u{250c}Sessions")
                && ["pipe", "broken", "launch", "torn"]
                    .iter()
                    .all(|name| f.contains(name))
        });
        let flat = squeezed(&frame);
        for name in ["pipe", "broken", "launch", "torn"] {
            assert!(flat.contains(name), "`{name}` is not listed:\n{frame}");
        }
        assert!(!flat.contains("Loading"), "still loading:\n{frame}");
        leave(&mut pty);
    }

    /// After the chooser counted writer's sessions, a pipe appears among
    /// stuck's sessions and writer's own; the start form for a new writer
    /// session still opens with writer's variable, as it reads writer's
    /// definition alone.
    #[test]
    fn the_start_form_reads_only_the_chosen_agent() {
        let dir = fresh_config_dir("probe-agent-vars-only-chosen");
        let _guard = TempDirGuard(dir.clone());
        seed(&dir);
        let mut pty = boot(&dir);
        open_agents_on_writer(&mut pty);
        let chooser = open_writer_chooser(&mut pty);
        let flat = squeezed(&chooser);
        assert!(flat.contains("Newsession"), "no chooser:\n{chooser}");
        assert!(flat.contains("5d·0messages"), "torn's note:\n{chooser}"); // debris-exempt: the note's separator

        pipe(&dir, "stuck", "pipe");
        pipe(&dir, "writer", "pipe");
        key(&mut pty, b"\r");
        let form = screen(&mut pty, |f| {
            f.contains("Ctrl+Sstart") && f.contains("audience")
        });
        let flat = squeezed(&form);
        assert!(
            flat.contains("Ctrl+Sstart") && flat.contains("audience"),
            "the start form did not open with writer's variable:\n{form}"
        );
        assert!(
            !flat.contains("Loading"),
            "the form is still loading:\n{form}"
        );
        leave(&mut pty);
    }

    /// Resuming `launch` shows the variables it was started with and its
    /// message count with pipes beside it in writer's and stuck's session
    /// folders: the resume view reads the chosen session file alone.
    #[test]
    fn the_resume_view_reads_only_the_chosen_session() {
        let dir = fresh_config_dir("probe-agent-vars-resume-chosen");
        let _guard = TempDirGuard(dir.clone());
        seed(&dir);
        let mut pty = boot(&dir);
        open_agents_on_writer(&mut pty);
        open_writer_chooser(&mut pty);

        pipe(&dir, "stuck", "pipe");
        pipe(&dir, "writer", "pipe");
        // The chooser lists what the Agents list read before the pipes
        // appeared: `launch` sits right under the new session.
        key(&mut pty, DOWN);
        key(&mut pty, b"\r");
        let view = screen(&mut pty, |f| {
            f.contains("Enterresume") && f.contains("devsq9v")
        });
        let flat = squeezed(&view);
        for want in [
            "Enterresume",
            "launch",
            "2messages",
            "Setwhenthesessionstarted",
            "devsq9v",
        ] {
            assert!(
                flat.contains(want),
                "the resume view lacks `{want}`:\n{view}"
            );
        }
        leave(&mut pty);
    }

    /// Resuming a session whose file is not YAML says the file can't be
    /// read rather than listing variables.
    #[test]
    fn the_resume_view_of_a_torn_session_says_it_cannot_be_read() {
        let dir = fresh_config_dir("probe-agent-vars-resume-torn");
        let _guard = TempDirGuard(dir.clone());
        seed(&dir);
        let mut pty = boot(&dir);
        open_agents_on_writer(&mut pty);
        open_writer_chooser(&mut pty);

        key(&mut pty, DOWN);
        key(&mut pty, DOWN);
        key(&mut pty, b"\r");
        let view = screen(&mut pty, |f| {
            f.contains("Enterresume") && f.contains("can'tberead")
        });
        let flat = squeezed(&view);
        assert!(flat.contains("torn"), "not torn's resume view:\n{view}");
        assert!(
            flat.contains("Thesessionfilecan'tberead."),
            "the resume view does not say the file can't be read:\n{view}"
        );
        assert!(!flat.contains("Thesessionhasnone."), "{view}");
        leave(&mut pty);
    }
}

mod popup_editor_lines_under_slash {
    //! Under `command_prefix: slash`, the pop-up actions that leave with
    //! an editor command still run it: Skills `e` opens the skill's
    //! SKILL.md, Skills `n` scaffolds a new skill, Roles `n` asks to
    //! create the role and opens it, and MCP `E` opens `mcp.json`, each in
    //! `$EDITOR`. The transcript echoes the slash spelling and the model
    //! gets no request.
    use std::fs;
    use std::path::{Path, PathBuf};

    use super::common::fake_llm::FakeLlm;
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const SKILLS: &str = "\u{250c}Skills";
    const ROLES: &str = "\u{250c}Roles";

    fn frame(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 36, 120, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    /// A slash-prefix config on a fake LLM, a recording `$EDITOR`, and
    /// `seed` run on the config dir before boot.
    fn boot(scenario: &str, fake: &FakeLlm, seed: impl Fn(&Path)) -> (Pty, TempDirGuard, PathBuf) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_fake_llm_config_with(&dir, fake, "command_prefix: slash\n");
        seed(&dir);
        let launched = dir.join("editor-launched");
        let editor = recording_editor(&dir, &launched);
        let mut pty = spawn_tui(&dir, &[("EDITOR", &editor), ("VISUAL", &editor)]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard, launched)
    }

    fn install_skill(dir: &Path, name: &str) -> PathBuf {
        let at = dir.join("skills").join(name);
        fs::create_dir_all(&at).unwrap();
        fs::write(
            at.join("SKILL.md"),
            format!("---\ndescription: Probe skill {name}\n---\nBody of {name}.\n"),
        )
        .unwrap();
        at
    }

    /// Skills `e` on the only global skill opens its SKILL.md in the
    /// editor under slash; no model request.
    #[test]
    fn slash_skills_e_opens_the_skill_in_the_editor() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, guard, launched) = boot("probe-q1-slash-skill-e", &fake, |dir| {
            install_skill(dir, "solo-q1");
        });
        key(&mut pty, ALT_O);
        key(&mut pty, b"k");
        frame(&mut pty, |f| f.contains(SKILLS) && f.contains("solo-q1"));
        key(&mut pty, b"/");
        pty.send(b"solo-q1").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b"\r");
        let at = pty.raw().len();
        key(&mut pty, b"e");
        wait_for_file(&mut pty, &launched, "the editor Skills `e` launches");
        let opened = fs::read_to_string(&launched).unwrap();
        let want = guard.0.join("skills").join("solo-q1").join("SKILL.md");
        assert!(
            opened.starts_with(want.to_str().unwrap()),
            "`e` under slash did not open the skill's SKILL.md: {opened}\n{}",
            squeezed(&since(&pty, at))
        );
        pty.read_for(HOTKEY_GAP);
        assert_eq!(fake.served(), 0, "Skills `e` sent a request to the model");
        quit_and_check(&mut pty);
    }

    /// Skills `n` + a name scaffolds `skills/<name>/SKILL.md` and opens it
    /// in the editor under slash; no model request.
    #[test]
    fn slash_skills_n_creates_the_skill_in_the_editor() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, guard, launched) = boot("probe-q1-slash-skill-n", &fake, |dir| {
            install_skill(dir, "seed-q1");
        });
        key(&mut pty, ALT_O);
        key(&mut pty, b"k");
        frame(&mut pty, |f| f.contains(SKILLS) && f.contains("seed-q1"));
        key(&mut pty, b"n");
        frame(&mut pty, |f| f.contains("Newskill"));
        pty.send(b"fresh-q1").unwrap();
        pty.read_for(HOTKEY_GAP);
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_file(&mut pty, &launched, "the editor Skills `n` launches");
        let want = guard.0.join("skills").join("fresh-q1").join("SKILL.md");
        let opened = fs::read_to_string(&launched).unwrap();
        assert!(
            opened.starts_with(want.to_str().unwrap()) && want.exists(),
            "`n` under slash did not scaffold the skill: {opened}\n{}",
            squeezed(&since(&pty, at))
        );
        let seen = squeezed(&since(&pty, at));
        assert!(seen.contains("/skillfresh-q1"), "no `/skill` echo:\n{seen}");
        pty.read_for(HOTKEY_GAP);
        assert_eq!(fake.served(), 0, "Skills `n` sent a request to the model");
        quit_and_check(&mut pty);
    }

    /// Roles `n` + a name asks "Create a new role?" and `y` opens the new
    /// role file in the editor under slash; no model request.
    #[test]
    fn slash_roles_n_creates_the_role_in_the_editor() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, guard, launched) = boot("probe-q1-slash-role-n", &fake, |dir| {
            let roles = dir.join("roles");
            fs::create_dir_all(&roles).unwrap();
            fs::write(roles.join("probe-q1.md"), "You review q1.\n").unwrap();
        });
        key(&mut pty, ALT_O);
        key(&mut pty, b"r");
        frame(&mut pty, |f| f.contains(ROLES) && f.contains("probe-q1"));
        key(&mut pty, b"n");
        frame(&mut pty, |f| f.contains("Newrole"));
        pty.send(b"fresh-role-q1").unwrap();
        pty.read_for(HOTKEY_GAP);
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(&mut pty, "Create a new role?", at, "the create prompt");
        key(&mut pty, b"y");
        wait_for_file(&mut pty, &launched, "the editor Roles `n` launches");
        let want = guard.0.join("roles").join("fresh-role-q1.md");
        let opened = fs::read_to_string(&launched).unwrap();
        assert!(
            opened.starts_with(want.to_str().unwrap()),
            "`n` under slash did not open the new role: {opened}"
        );
        let seen = squeezed(&since(&pty, at));
        assert!(
            seen.contains("/rolefresh-role-q1"),
            "no `/role` echo:\n{seen}"
        );
        pty.read_for(HOTKEY_GAP);
        assert_eq!(fake.served(), 0, "Roles `n` sent a request to the model");
        quit_and_check(&mut pty);
    }

    /// MCP `E` opens `mcp.json` in the editor under slash; the echo is
    /// `/edit mcp-config` and the model gets no request.
    #[test]
    fn slash_mcp_e_opens_the_mcp_config_in_the_editor() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, guard, launched) = boot("probe-q1-slash-mcp-e", &fake, |dir| {
            fs::write(
                dir.join("mcp.json"),
                "{\"mcpServers\": {\"alpha-q1\": {\"type\": \"stdio\", \
                 \"command\": \"echo\", \"args\": [\"hi\"]}}}\n",
            )
            .unwrap();
        });
        pty.send(b"/mcp").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b"\r");
        frame(&mut pty, |f| {
            f.contains("MCPservers") && f.contains("alpha-q1")
        });
        let at = pty.raw().len();
        key(&mut pty, b"E");
        wait_for_file(&mut pty, &launched, "the editor MCP `E` launches");
        let opened = fs::read_to_string(&launched).unwrap();
        let want = guard.0.join("mcp.json");
        assert!(
            opened.starts_with(want.to_str().unwrap()),
            "`E` under slash did not open mcp.json: {opened}"
        );
        let seen = squeezed(&since(&pty, at));
        assert!(
            seen.contains("/editmcp-config") && !seen.contains("Unknowncommand"),
            "no `/edit mcp-config` echo:\n{seen}"
        );
        pty.read_for(HOTKEY_GAP);
        assert_eq!(fake.served(), 0, "MCP `E` sent a request to the model");
        quit_and_check(&mut pty);
    }
}

mod sessions_popup {
    //! The Sessions pop-up from a bare `/session` or Alt+O s: Enter on its
    //! first row starts a temporary session, rows sit under Today / This
    //! week / Older by file age and `s` sorts them by name, `n` starts a
    //! named session, Enter opens a saved one (an agent's through that
    //! agent), `D` deletes a file after asking, and inside a session the
    //! pop-up marks it, `x` exits it and `D` on it deletes nothing.
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, SystemTime};

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const TITLE: &str = "\u{250c}Sessions";
    const TEMP_ROW: &str = "+Startatemporarysession";
    const EMPTY_COMPOSER: &str = "Typeapromptora/command";
    const DAY: u64 = 24 * 60 * 60;

    fn boot_in(dir: &Path) -> Pty {
        let mut pty = spawn_tui(dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        pty
    }

    fn frame(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 36, 120, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    /// The full 120x36 screen, row by row, once it shows `shows`.
    fn screen(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> Vec<String> {
        let at = repaint_until(pty, 36, 120, |f| shows(&squeezed(f)));
        screen_after(pty.raw(), at, 36, 120)
    }

    fn flat(rows: &[String]) -> String {
        squeezed(&rows.join("\n"))
    }

    /// The pop-up closed into a session: the footer no longer says "no
    /// session" and no error was printed. The typed command's echo also
    /// holds the names, so the names alone prove nothing.
    fn entered(f: &str, names: &[&str]) -> bool {
        !f.contains(TITLE)
            && !f.contains("nosession")
            && !f.contains("Error")
            && names.iter().all(|n| f.contains(n))
    }

    fn row_of(rows: &[String], needle: &str) -> usize {
        rows.iter()
            .position(|r| r.contains(needle))
            .unwrap_or_else(|| panic!("{needle:?} is not on screen:\n{}", rows.join("\n")))
    }

    fn session_file(dir: &Path, name: &str, age: Duration) -> PathBuf {
        let path = dir.join("sessions").join(format!("{name}.yaml"));
        aged_file(&path, age);
        path
    }

    fn aged_file(path: &Path, age: Duration) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "model: dryrun:dry-model\nmessages: []\n").unwrap();
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(SystemTime::now() - age).unwrap();
    }

    fn open_bare(pty: &mut Pty, expect: &str) -> Vec<String> {
        pty.send(b"/session").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        let expect = squeezed(expect);
        screen(pty, |f| f.contains(TITLE) && f.contains(&expect))
    }

    /// Rows grouped Today / This week / Older by file mtime, newest
    /// first; `s` sorts by name; the pop-up also opens on Alt+O s.
    #[test]
    fn alt_o_s_groups_rows_by_age_and_s_sorts_them_by_name() {
        let dir = fresh_config_dir("probe-sessions-age");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        session_file(&dir, "alpha-old-q1", Duration::from_secs(35 * DAY));
        session_file(&dir, "mid-week-q1", Duration::from_secs(3 * DAY));
        session_file(&dir, "zeta-today-q1", Duration::from_secs(60 * 60));
        let mut pty = boot_in(&dir);
        key(&mut pty, ALT_O);
        key(&mut pty, b"s");
        let rows = screen(&mut pty, |f| {
            f.contains(TITLE) && f.contains("alpha-old-q1")
        });
        let order = [
            row_of(&rows, TEMP_ROW.get(1..6).unwrap()),
            row_of(&rows, "Today"),
            row_of(&rows, "zeta-today-q1"),
            row_of(&rows, "This week"),
            row_of(&rows, "mid-week-q1"),
            row_of(&rows, "Older"),
            row_of(&rows, "alpha-old-q1"),
        ];
        assert!(
            order.windows(2).all(|w| w[0] < w[1]),
            "rows are not grouped Today / This week / Older newest first ({order:?}):\n{}",
            rows.join("\n")
        );
        key(&mut pty, b"s");
        let sorted = screen(&mut pty, |f| {
            f.contains(TITLE) && f.contains("alpha-old-q1") && f.contains("zeta-today-q1")
        });
        let by_name = [
            row_of(&sorted, "alpha-old-q1"),
            row_of(&sorted, "mid-week-q1"),
            row_of(&sorted, "zeta-today-q1"),
        ];
        assert!(
            by_name.windows(2).all(|w| w[0] < w[1]),
            "`s` did not sort the rows by name ({by_name:?}):\n{}",
            sorted.join("\n")
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// `n` asks for a name in a one-field form, then Leave
    /// `.session <name>`. A cold config lists only the temporary row.
    #[test]
    fn n_on_a_cold_config_starts_a_named_session() {
        let dir = fresh_config_dir("probe-sessions-new");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let mut pty = boot_in(&dir);
        let open = flat(&open_bare(&mut pty, TEMP_ROW));
        assert!(
            !open.contains("Today") && !open.contains("Older"),
            "a cold config shows group headers with no sessions:\n{open}"
        );
        key(&mut pty, b"n");
        pty.send(b"fresh-notes-k9").unwrap();
        pty.read_for(HOTKEY_GAP);
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(&mut pty, "fresh-notes-k9", at, "the named session");
        let after = flat(&screen(&mut pty, |f| entered(f, &["fresh-notes-k9"])));
        assert!(
            entered(&after, &["fresh-notes-k9"]),
            "`n` + a name did not enter session 'fresh-notes-k9':\n{after}"
        );
        quit_declining_save(&mut pty);
    }

    /// Enter is Leave `.session <name>`; inside a session `D` is
    /// disabled on the current session, so its file stays. `D` waits for
    /// the divider the loader prints, since before it the pop-up is not
    /// inside the session and `D` would open the dialog.
    #[test]
    fn enter_opens_a_saved_session_and_d_spares_the_current_one() {
        let dir = fresh_config_dir("probe-sessions-open");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let file = session_file(&dir, "notes-k8", Duration::from_secs(60));
        let mut pty = boot_in(&dir);
        open_bare(&mut pty, "notes-k8");
        key(&mut pty, DOWN);
        key(&mut pty, DOWN);
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(
            &mut pty,
            "entered session notes-k8",
            at,
            "Enter on the saved session 'notes-k8'",
        );
        let inside = flat(&screen(&mut pty, |f| entered(f, &["notes-k8"])));
        assert!(
            entered(&inside, &["notes-k8"]),
            "Enter on 'notes-k8' did not open it:\n{inside}"
        );
        open_bare(&mut pty, "exit'notes-k8'");
        for _ in 0..3 {
            key(&mut pty, DOWN);
        }
        key(&mut pty, b"D");
        pty.read_for(HOTKEY_GAP);
        let after = flat(&screen(&mut pty, |f| f.contains(TITLE)));
        assert!(
            !after.contains("Deletesession'notes-k8'?"),
            "`D` offered to delete the session you are in:\n{after}"
        );
        assert!(file.exists(), "`D` deleted the current session's file");
        key(&mut pty, ESC);
        quit_declining_save(&mut pty);
    }

    /// Agent sessions come from every agent's session dirs; Enter on
    /// one is Leave `.agent <agent> <name>`.
    #[test]
    fn an_agent_session_is_listed_with_its_agent_and_enter_opens_it_there() {
        let dir = fresh_config_dir("probe-sessions-agent");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let agent_dir = dir.join("agents").join("scribe-k9");
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            "name: scribe-k9\nmodel: dryrun:dry-model\ninstructions: You write.\n",
        )
        .unwrap();
        aged_file(
            &agent_dir.join("sessions").join("draft-k9.yaml"),
            Duration::from_secs(60),
        );
        let mut pty = boot_in(&dir);
        let rows = open_bare(&mut pty, "draft-k9");
        let row = &rows[row_of(&rows, "draft-k9")];
        assert!(
            row.contains("scribe-k9"),
            "the agent session's row does not name its agent:\n{}",
            rows.join("\n")
        );
        key(&mut pty, DOWN);
        key(&mut pty, DOWN);
        key(&mut pty, b"\r");
        let after = flat(&screen(&mut pty, |f| {
            entered(f, &["draft-k9", "scribe-k9"])
        }));
        assert!(
            entered(&after, &["draft-k9", "scribe-k9"]),
            "Enter on the agent session did not open it under its agent:\n{after}"
        );
        quit_declining_save(&mut pty);
    }

    #[test]
    fn bare_session_then_enter_starts_a_temporary_session() {
        let dir = fresh_config_dir("probe-sessions-temp");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let mut pty = boot_in(&dir);
        let open = flat(&open_bare(&mut pty, TEMP_ROW));
        assert!(
            open.contains("start(/session)") && open.contains("sortedbylastchange"),
            "bare /session did not open the pop-up on its temporary row:\n{open}"
        );
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(
            &mut pty,
            "entered session temp",
            at,
            "the temporary session",
        );
        let after = frame(&mut pty, |f| {
            !f.contains(TITLE) && f.contains("sessiontemp")
        });
        assert!(
            !after.contains(TITLE) && after.contains("sessiontemp"),
            "Enter on the first row did not close the pop-up into a temporary session:\n{after}"
        );
        quit_and_check(&mut pty);
    }

    #[test]
    fn d_deletes_only_the_highlighted_session_after_asking() {
        let dir = fresh_config_dir("probe-sessions-delete");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let gone = session_file(&dir, "old-notes-k7", Duration::from_secs(60));
        let kept = session_file(&dir, "keep-notes-k7", Duration::ZERO);
        let mut pty = boot_in(&dir);
        let open = flat(&open_bare(&mut pty, "old-notes-k7"));
        assert!(
            open.contains("Today") && open.contains("keep-notes-k7"),
            "the saved sessions are not listed under Today:\n{open}"
        );
        key(&mut pty, DOWN);
        key(&mut pty, DOWN);
        key(&mut pty, b"D");
        let dialog = frame(&mut pty, |f| f.contains("Deletesession'old-notes-k7'?"));
        assert!(
            dialog.contains("Keepit"),
            "`D` did not ask before deleting:\n{dialog}"
        );
        key(&mut pty, b"\r");
        let kept_both = frame(&mut pty, |f| {
            f.contains(TITLE) && !f.contains("Deletesession'old-notes-k7'?")
        });
        assert!(
            kept_both.contains("old-notes-k7") && kept_both.contains("keep-notes-k7"),
            "Keep it did not go back to the list:\n{kept_both}"
        );
        assert!(gone.exists(), "Keep it deleted the highlighted session");

        key(&mut pty, b"D");
        frame(&mut pty, |f| f.contains("Deletesession'old-notes-k7'?"));
        key(&mut pty, DOWN);
        key(&mut pty, b"\r");
        let done = frame(&mut pty, |f| {
            f.contains("Deletedglobalsession'old-notes-k7'.")
        });
        assert!(
            done.contains("keep-notes-k7"),
            "the delete did not report or the other session left the list:\n{done}"
        );
        assert!(
            !gone.exists(),
            "the highlighted session's file is still there"
        );
        assert!(kept.exists(), "the other session's file was deleted");
        key(&mut pty, ESC);
        let back = frame(&mut pty, |f| f.contains(EMPTY_COMPOSER));
        assert!(back.contains(EMPTY_COMPOSER), "{back}");
        quit_and_check(&mut pty);
    }

    #[test]
    fn inside_a_session_the_popup_offers_to_exit_it() {
        let dir = fresh_config_dir("probe-sessions-inside");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let mut pty = boot_in(&dir);
        start_temporary_session(&mut pty, "/session");
        let open = flat(&open_bare(&mut pty, "exit'temp'"));
        assert!(
            open.contains("start:you'rein'temp'"),
            "inside a session the temporary row is not disabled with its reason:\n{open}"
        );
        key(&mut pty, b"x");
        let exited = frame(&mut pty, |f| {
            !f.contains(TITLE) && f.contains("nosession") && f.contains(EMPTY_COMPOSER)
        });
        assert!(
            !exited.contains(TITLE) && exited.contains("nosession"),
            "`x` did not close the pop-up and exit the session:\n{exited}"
        );
        quit_and_check(&mut pty);
    }
}

mod main_screen_popups_and_chrome {
    //! What a first-time user sees on the main screen: the idle hints, the
    //! threads and todo pop-ups opened with their chords and closed back to
    //! the composer, the `your turn` label around a turn, the context label
    //! and the dividers of a session and a role, and the palette's order.
    use std::fs;
    use std::time::{Duration, Instant};

    use super::common::fake_llm::{Chunk, FakeLlm, Reply};
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_S: &[u8] = b"\x1bs";
    const ALT_X: &[u8] = b"\x1bx";

    fn boot_dry_run(scenario: &str, extra: &str) -> (Pty, TempDirGuard, std::path::PathBuf) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, extra);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(40, 100).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard, dir)
    }

    /// Repaints until `shows` holds or the deadline lapses; the last frame.
    fn frame_where(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 40, 100, |frame| shows(&squeezed(frame)));
        since(pty, at)
    }

    /// What the composer's top rule starts with: the squeezed text just
    /// before the run of rule characters that ends in `your turn`.
    fn label_before_your_turn(frame: &str) -> String {
        let flat = squeezed(frame);
        let Some(at) = flat.rfind("yourturn") else {
            return String::new();
        };
        flat[..at].trim_end_matches('\u{2500}').to_string()
    }

    const EMPTY_COMPOSER: &str = "Typeapromptora.command";

    /// The idle hints name the thread picker's chord; Alt+S opens the
    /// `Threads` pop-up with the root thread over the main screen, and Esc
    /// goes back to the composer, which then quits on Ctrl+D (a pop-up
    /// still open would take the Ctrl+D as close instead).
    #[test]
    fn alt_s_on_the_main_screen_opens_the_threads_popup_and_esc_goes_back() {
        let (mut pty, _guard, _dir) = boot_dry_run("probe-alt-s", "");
        let idle = frame_where(&mut pty, |f| f.contains("Alt+S=threads"));
        assert!(
            squeezed(&idle).contains(
                "?=keysAlt+T=tasksAlt+S=threadsAlt+R=runsAlt+X=todoAlt+M=meshAlt+O=manage"
            ),
            "the idle hints do not read `? = keys  Alt+T = tasks  Alt+S = threads  Alt+R = runs  Alt+X = todo  Alt+M = mesh  Alt+O = manage`:\n{idle}"
        );

        pty.send(ALT_S).unwrap();
        pty.read_for(Duration::from_millis(500));
        let open = frame_where(&mut pty, |f| f.contains("Threads") && f.contains("main"));
        let flat = squeezed(&open);
        assert!(
            flat.contains("\u{250c}Threads") && flat.contains("main"),
            "Alt+S on the main screen did not open the Threads pop-up with `main`:\n{open}"
        );
        assert!(
            flat.contains("dryrun:dry-model"),
            "the Threads pop-up opened from the main screen did not keep the footer in view:\n{open}"
        );

        pty.send(ESC).unwrap();
        pty.read_for(Duration::from_millis(500));
        let back = frame_where(&mut pty, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains("\u{250c}Threads")
        });
        assert!(
            !squeezed(&back).contains("\u{250c}Threads"),
            "Esc did not close the Threads pop-up:\n{back}"
        );
        assert!(
            squeezed(&back).contains(EMPTY_COMPOSER),
            "Esc from the Threads pop-up did not go back to the empty composer:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// Alt+X opens the todo pop-up, titled `Todo`, over the main screen;
    /// Esc closes it and the composer has the keyboard again.
    #[test]
    fn alt_x_opens_the_todo_popup_and_esc_goes_back() {
        let (mut pty, _guard, _dir) = boot_dry_run("probe-alt-x", "");
        pty.send(ALT_X).unwrap();
        pty.read_for(Duration::from_millis(500));
        let open = frame_where(&mut pty, |f| f.contains("\u{250c}Todo"));
        assert!(
            squeezed(&open).contains("\u{250c}Todo"),
            "Alt+X did not open the todo pop-up:\n{open}"
        );
        pty.send(ESC).unwrap();
        pty.read_for(Duration::from_millis(500));
        let back = frame_where(&mut pty, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains("\u{250c}Todo")
        });
        assert!(
            !squeezed(&back).contains("\u{250c}Todo"),
            "Esc did not close the todo pop-up:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// Alt+X is also a close key for the todo pop-up it opened.
    #[test]
    fn alt_x_again_closes_the_todo_popup() {
        let (mut pty, _guard, _dir) = boot_dry_run("probe-alt-x-toggle", "");
        pty.send(ALT_X).unwrap();
        pty.read_for(Duration::from_millis(500));
        let open = frame_where(&mut pty, |f| f.contains("\u{250c}Todo"));
        assert!(
            squeezed(&open).contains("\u{250c}Todo"),
            "Alt+X did not open the todo pop-up:\n{open}"
        );
        pty.send(ALT_X).unwrap();
        pty.read_for(Duration::from_millis(500));
        let back = frame_where(&mut pty, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains("\u{250c}Todo")
        });
        assert!(
            !squeezed(&back).contains("\u{250c}Todo") && squeezed(&back).contains(EMPTY_COMPOSER),
            "a second Alt+X did not close the todo pop-up:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// In the Threads pop-up, Ctrl+P neither closes it nor reaches the
    /// composer; q, Tab and Ctrl+C each close it back to the composer, and
    /// Ctrl+C there does not quit the app.
    #[test]
    fn the_threads_popup_ignores_ctrl_p_and_closes_on_q_tab_and_ctrl_c() {
        let (mut pty, _guard, _dir) = boot_dry_run("probe-alt-s-keys", "");
        for (name, close) in [("q", &b"q"[..]), ("Tab", &b"\t"[..]), ("Ctrl+C", CTRL_C)] {
            pty.send(ALT_S).unwrap();
            pty.read_for(Duration::from_millis(500));
            let open = frame_where(&mut pty, |f| f.contains("\u{250c}Threads"));
            assert!(
                squeezed(&open).contains("\u{250c}Threads"),
                "Alt+S did not open the Threads pop-up (before {name}):\n{open}"
            );
            if name == "q" {
                pty.send(b"\x10").unwrap();
                pty.read_for(Duration::from_millis(500));
                let still = frame_where(&mut pty, |f| f.contains("\u{250c}Threads"));
                assert!(
                    squeezed(&still).contains("\u{250c}Threads"),
                    "Ctrl+P closed the Threads pop-up:\n{still}"
                );
            }
            pty.send(close).unwrap();
            pty.read_for(Duration::from_millis(500));
            let back = frame_where(&mut pty, |f| {
                f.contains(EMPTY_COMPOSER) && !f.contains("\u{250c}Threads")
            });
            let flat = squeezed(&back);
            assert!(
                !flat.contains("\u{250c}Threads") && flat.contains(EMPTY_COMPOSER),
                "{name} did not close the Threads pop-up back to an empty composer:\n{back}"
            );
        }
        quit_and_check(&mut pty);
    }

    /// `your turn` ends the composer's top rule on boot, is gone while the
    /// model streams (also with a line typed mid-turn), and is back once
    /// the reply is in.
    #[test]
    fn your_turn_shows_on_boot_goes_during_the_turn_and_comes_back_after() {
        let dir = fresh_config_dir("probe-your-turn");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![Reply::Streamed(vec![
            Chunk::Text("held part yt9 ".to_string()),
            Chunk::WaitFor(release.clone()),
            Chunk::Text("reply done yt9".to_string()),
        ])]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(40, 100).unwrap();
        pty.read_for(HOTKEY_GAP);

        let boot = frame_where(&mut pty, |f| f.contains("yourturn"));
        assert!(
            squeezed(&boot).contains("yourturn"),
            "the composer does not say `your turn` on boot:\n{boot}"
        );

        let sent = pty.raw().len();
        pty.send(b"hello yt9\r").unwrap();
        wait_for_squeezed_after(&mut pty, "held part yt9", sent, "the held stream");
        let busy = frame_where(&mut pty, |f| f.contains("Esctointerrupt"));
        assert!(
            !squeezed(&busy).contains("yourturn"),
            "`your turn` still shows while the model streams:\n{busy}"
        );
        pty.send(b"typing mid turn").unwrap();
        pty.read_for(Duration::from_millis(400));
        let typing = frame_where(&mut pty, |f| f.contains("typingmidturn"));
        assert!(
            !squeezed(&typing).contains("yourturn"),
            "`your turn` shows for a draft typed mid-turn:\n{typing}"
        );
        // Ctrl+U cuts the draft; Ctrl+C would interrupt the turn.
        pty.send(b"\x15").unwrap();
        pty.read_for(Duration::from_millis(300));

        fs::write(&release, b"").unwrap();
        wait_for_squeezed_after(&mut pty, "reply done yt9", sent, "the released reply");
        let deadline = Instant::now() + PTY_DEADLINE;
        let mut after = String::new();
        while Instant::now() < deadline {
            after = frame_where(&mut pty, |f| f.contains("yourturn"));
            if squeezed(&after).contains("yourturn") {
                break;
            }
        }
        assert!(
            squeezed(&after).contains("yourturn"),
            "`your turn` did not come back once the turn ended:\n{after}"
        );
        quit_and_check(&mut pty);
    }

    /// `.session probe-ctx` puts the session name in the composer's context
    /// label and draws an `entered session` divider; `.exit session` draws a
    /// `left session` divider over a fresh view that no longer holds the
    /// line sent inside the session.
    #[test]
    fn entering_and_leaving_a_session_draws_dividers_and_clears_the_view() {
        let (mut pty, _guard, _dir) = boot_dry_run("probe-ctx-session", "");
        let at = pty.raw().len();
        pty.send(b".session probe-ctx\r").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "entered session probe-ctx",
            at,
            "the enter divider",
        );
        let inside = frame_where(&mut pty, |f| {
            label_before_your_turn(f).ends_with("probe-ctx")
        });
        let label = label_before_your_turn(&inside);
        assert!(
            label.ends_with("probe-ctx"),
            "the composer's top rule does not start with the session name ({label:?}):\n{inside}"
        );

        dry_run_exchange(&mut pty, "inside-line-c3x");
        let left_at = pty.raw().len();
        pty.send(b".exit session\r").unwrap();
        let deadline = Instant::now() + PTY_DEADLINE;
        loop {
            let text = pty.read_for(Duration::from_millis(300));
            if text.contains("Save session?") {
                pty.read_for(HOTKEY_GAP);
                pty.send(b"n").unwrap();
            }
            if squeezed(&since(&pty, left_at)).contains("leftsessionprobe-ctx") {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "no `left session probe-ctx` divider:\n{}",
                since(&pty, left_at)
            );
        }
        let after = frame_where(&mut pty, |f| f.contains("leftsessionprobe-ctx"));
        let flat = squeezed(&after);
        assert!(flat.contains("leftsessionprobe-ctx"), "{after}");
        assert!(
            !flat.contains("inside-line-c3x"),
            "leaving the session did not clear the view:\n{after}"
        );
        quit_declining_save(&mut pty);
    }

    /// Saving a temp session under a name, with either prefix, keeps the
    /// conversation on screen: the divider says what it was saved as and
    /// the line sent before the save is still drawn, with no redraw.
    #[test]
    fn saving_a_temp_session_under_a_name_keeps_the_conversation_on_screen() {
        for (prefix, sigil) in [("dot", "."), ("slash", "/")] {
            let (mut pty, _guard, _dir) = boot_dry_run(
                &format!("probe-save-{prefix}"),
                &format!("command_prefix: {prefix}\n"),
            );
            start_temporary_session(&mut pty, &format!("{sigil}session"));
            dry_run_exchange(&mut pty, "kept-line-s4v");
            let at = pty.raw().len();
            pty.send(format!("{sigil}save session saved-s4v\r").as_bytes())
                .unwrap();
            wait_for_squeezed_after(
                &mut pty,
                "session temp saved as saved-s4v",
                at,
                "the rename divider",
            );
            let after = frame_where(&mut pty, |f| f.contains("sessiontempsavedassaved-s4v"));
            let flat = squeezed(&after);
            assert!(
                flat.contains("kept-line-s4v"),
                "{prefix}: saving the session cleared the view:\n{after}"
            );
            assert!(
                !flat.contains("leftsession"),
                "{prefix}: the save reads as a leave:\n{after}"
            );
            quit_declining_save(&mut pty);
        }
    }

    /// `.role probe-role` puts the role in the context label as the REPL
    /// prompt shows it with no session (`probe-role`), and an `entered
    /// role` divider; `.exit role` draws `left role` and drops the label.
    #[test]
    fn entering_and_leaving_a_role_draws_dividers_and_labels_the_composer() {
        let dir = fresh_config_dir("probe-ctx-role");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "");
        fs::create_dir_all(dir.join("roles")).unwrap();
        fs::write(dir.join("roles").join("probe-role.md"), "You are terse.\n").unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(40, 100).unwrap();
        pty.read_for(HOTKEY_GAP);

        let at = pty.raw().len();
        pty.send(b".role probe-role\r").unwrap();
        wait_for_squeezed_after(&mut pty, "entered role probe-role", at, "the enter divider");
        let inside = frame_where(&mut pty, |f| {
            label_before_your_turn(f).ends_with("probe-role")
        });
        assert!(
            label_before_your_turn(&inside).ends_with("probe-role"),
            "the context label does not show `probe-role`:\n{inside}"
        );
        let left_at = pty.raw().len();
        pty.send(b".exit role\r").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "left role probe-role",
            left_at,
            "the leave divider",
        );
        let after = frame_where(&mut pty, |f| {
            f.contains("yourturn") && !label_before_your_turn(f).ends_with("probe-role")
        });
        assert!(
            !label_before_your_turn(&after).ends_with("probe-role"),
            "the context label kept the role after `.exit role`:\n{after}"
        );
        quit_and_check(&mut pty);
    }

    /// The palette for `.a` lists the built-ins A-Z, then the macros: a
    /// macro named `aaa-probe` sorts after every built-in, though it would
    /// come first in a plain A-Z of all rows.
    #[test]
    fn the_palette_lists_built_ins_before_a_macro_that_sorts_first() {
        let dir = fresh_config_dir("probe-palette-order");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "");
        write_macro(&dir, "aaa-probe", &[".info"]);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(60, 140).unwrap();
        pty.read_for(HOTKEY_GAP);
        pty.send(b".a").unwrap();
        pty.read_for(Duration::from_millis(600));
        let at = repaint_showing(&mut pty, 60, 141, &["aaa-probe", ".agent"]);
        let frame = since(&pty, at);
        let row_of = |needle: &str| -> Option<u16> {
            painted_at(pty.raw(), needle.as_bytes(), at)
                .into_iter()
                .map(|(row, _)| row)
                .max()
        };
        let agent = row_of(".agent ");
        let mac = row_of("aaa-probe");
        assert!(
            agent.is_some() && mac.is_some(),
            "the palette for `.a` lacks `.agent` or the macro (agent {agent:?}, macro {mac:?}):\n{frame}"
        );
        assert!(
            mac > agent,
            "the macro `aaa-probe` is listed above the built-in `.agent` (macro row {mac:?}, agent row {agent:?}):\n{frame}"
        );
        pty.send(ESC).unwrap();
        pty.read_for(Duration::from_millis(300));
        quit_clearing_any_draft(&mut pty);
    }
}

mod footer_usage {
    //! The right prompt's usage segment at the footer's right end.
    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    /// Once the first reply of a session is in, the footer row shows the
    /// session's tokens and the context percentage, counting that reply.
    #[test]
    fn the_footer_shows_the_session_tokens_and_percent_after_the_first_reply() {
        let dir = fresh_config_dir("footer-usage");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text("first reply u4a".to_string())]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        start_temporary_session(&mut pty, ".session");
        let sent = pty.raw().len();
        pty.send(b"hello\r").unwrap();
        wait_for_squeezed(&mut pty, "first reply u4a", "the first reply");
        pty.wait_for_after("%)", sent, PTY_DEADLINE).unwrap();
        let rows: Vec<u16> = painted_at(pty.raw(), b"%)", sent)
            .into_iter()
            .map(|(row, _)| row)
            .collect();
        let height = pty.rows().unwrap();
        let raw = String::from_utf8_lossy(&pty.raw()[sent..]).into_owned();
        let footer_paints: Vec<&str> = raw
            .match_indices(&format!("\x1b[{height};"))
            .map(|(at, _)| &raw[at..(at + 160).min(raw.len())])
            .collect();
        assert!(
            rows.contains(&height),
            "no tokens(percent%) on the footer row {height}: {rows:?}\n{footer_paints:#?}"
        );
        quit_and_check(&mut pty);
    }

    /// A reply whose provider reports usage: prompt tokens with cached
    /// reads among them, and output tokens, priced per million.
    fn priced_turn(dir: &std::path::Path, text: &str) -> FakeLlm {
        let fake = FakeLlm::start(vec![Reply::WithUsage {
            reply: Box::new(Reply::Text(text.to_string())),
            usage: serde_json::json!({
                "prompt_tokens": 11000,
                "completion_tokens": 1000,
                "total_tokens": 12000,
                "prompt_tokens_details": {"cached_tokens": 10000},
            }),
        }]);
        write_fake_llm_config(dir, &fake);
        let path = dir.join("config.yaml");
        let config = std::fs::read_to_string(&path).unwrap().replace(
            "max_input_tokens: 100000\n",
            "max_input_tokens: 100000\n        input_price: 3\n        output_price: 15\n        cache_read_price: 0.3\n",
        );
        std::fs::write(&path, config).unwrap();
        fake
    }

    /// The footer row of a forced repaint, whitespace squeezed out: from the
    /// left half, which starts with `left`, to the end of the frame, as the
    /// footer is the last row the repaint writes.
    fn footer_row(pty: &mut Pty, left: &str) -> String {
        let left = squeezed(left);
        let at = repaint_showing(pty, 24, 100, &[&left]);
        let flat = squeezed(&since(pty, at));
        let at = flat
            .rfind(&left)
            .unwrap_or_else(|| panic!("no footer starting {left:?}: {flat}"));
        flat[at..].to_string()
    }

    /// On a real turn in a session with a provider that reports usage, the
    /// footer keeps every segment it had: the model, the session and the
    /// task counts on the left, then on the right the cached reads, the
    /// session's spend and its tokens with the context percentage, in the
    /// REPL right prompt's order and format.
    #[test]
    fn a_priced_turn_puts_cache_spend_and_context_on_the_footer() {
        let dir = fresh_config_dir("footer-priced");
        let _guard = TempDirGuard(dir.clone());
        let _fake = priced_turn(&dir, "priced reply p7c");
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        start_temporary_session(&mut pty, ".session");
        let sent = pty.raw().len();
        pty.send(b"hello\r").unwrap();
        wait_for_squeezed(&mut pty, "priced reply p7c", "the priced reply");
        pty.wait_for_after("$0.0210", sent, PTY_DEADLINE).unwrap();
        let left = squeezed("fake:fake-model . temp . agents 0 . jobs 0");
        let footer = footer_row(&mut pty, &left);
        let right = &footer[left.len()..];
        let cache = right.find("\u{26a1}10000");
        let spend = right.find("$0.0210");
        let context = right.find("%)");
        assert!(
            cache.is_some() && cache < spend && spend < context,
            "the right half is not cache, spend, tokens(percent%): {footer}"
        );
        assert!(right.ends_with("%)"), "{footer}");
        quit_and_check(&mut pty);
    }

    /// Without a session the right prompt has no spend or tokens to show,
    /// as in the REPL, but the cached reads of the last reply still show.
    #[test]
    fn without_a_session_the_footer_still_shows_the_cached_reads() {
        let dir = fresh_config_dir("footer-priced-nosession");
        let _guard = TempDirGuard(dir.clone());
        let _fake = priced_turn(&dir, "priced reply q8d");
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let sent = pty.raw().len();
        pty.send(b"hello\r").unwrap();
        wait_for_squeezed(&mut pty, "priced reply q8d", "the priced reply");
        pty.wait_for_after("\u{26a1}10000", sent, PTY_DEADLINE)
            .unwrap();
        let footer = footer_row(&mut pty, "fake:fake-model . no session . agents 0 . jobs 0");
        assert!(footer.ends_with("jobs0\u{26a1}10000"), "{footer}");
        quit_and_check(&mut pty);
    }
}

mod elapsed_format {
    //! The elapsed time a running tool row and the status row show.
    use std::fs;
    use std::time::{Duration, Instant};

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::tui_harness::*;

    const SLOW_TOOL: &str = "#!/usr/bin/env bash\n\
    \n\
    # @describe Wait until released, a minute at most and a bit.\n\
    # @option --release! The file that ends the wait.\n\
    \n\
    # @env LLM_OUTPUT=/dev/stdout The output path\n\
    \n\
    main() {\n\
    \x20   local release\n\
    \x20   release=\"$(jq -r '.release' <<< \"$LLM_TOOL_RAW_JSON\")\"\n\
    \x20   for _ in $(seq 1 90); do [ -e \"$release\" ] && break; sleep 1; done\n\
    \x20   echo \"slept el4\" >> \"$LLM_OUTPUT\"\n\
    }\n";

    /// Past a minute, the running tool row and the Working status both
    /// count in `<m>m <s>s`, never in bare seconds such as `61s`.
    #[test]
    fn a_turn_past_a_minute_reads_minutes_and_seconds() {
        let dir = fresh_config_dir("elapsed-minute");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![
            Reply::ToolCall {
                name: "fixture_slow".to_string(),
                arguments: format!("{{\"release\": \"{}\"}}", release.display()),
            },
            Reply::Text("slow done el4".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        write_tool(&dir, "fixture_slow.sh", SLOW_TOOL);
        // A debug binary starts every clock a minute in; a release one
        // ignores the hook, and the test then waits the minute out.
        let mut pty = spawn_tui(&dir, &[(ELAPSED_OFFSET_ENV, "60")]);
        let past_a_minute = Duration::from_secs(if cfg!(debug_assertions) { 4 } else { 64 });

        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let turn_at = pty.raw().len();
        pty.send(b"run the slow tool\r").unwrap();
        wait_for_squeezed_after(&mut pty, "fixture_slow(", turn_at, "the running row");
        let started = Instant::now();
        while started.elapsed() < past_a_minute {
            pty.read_for(Duration::from_millis(500));
        }
        // A full repaint, since a cell-diffing frame only rewrites the
        // digits that changed.
        let late_at = pty.raw().len();
        let at = repaint_showing(&mut pty, 24, 100, &["fixture_slow(", "Working"]);
        let late = squeezed(&since(&pty, at));
        fs::write(&release, b"").unwrap();
        wait_for_squeezed_after(&mut pty, "slow done el4", late_at, "the reply");

        assert!(
            has_minutes_and_seconds(&late),
            "no `1m<s>s` elapsed was painted past a minute:\n{late}"
        );
        assert!(
            late.matches("1m").count() >= 2,
            "the running row and the Working status do not both read minutes:\n{late}"
        );
        for bare in [
            "61s", "62s", "63s", "64s", "65s", "66s", "67s", "68s", "69s",
        ] {
            let at = late.find(bare);
            let preceded_by_digit =
                at.is_some_and(|i| i > 0 && late.as_bytes()[i - 1].is_ascii_digit());
            assert!(
                at.is_none() || preceded_by_digit,
                "a bare `{bare}` was painted past a minute:\n{late}"
            );
        }
        quit_and_check(&mut pty);
    }

    /// `1m<digits>s` anywhere in the squeezed text.
    fn has_minutes_and_seconds(text: &str) -> bool {
        text.match_indices("1m").any(|(i, _)| {
            let rest = &text[i + 2..];
            let digits = rest.chars().take_while(char::is_ascii_digit).count();
            digits > 0 && rest[digits..].starts_with('s')
        })
    }

    /// While a tool runs, the status row is the Working style with a
    /// seconds count, not a `Running <tool>` line.
    #[test]
    fn a_running_tool_shows_working_not_running_the_tool() {
        let dir = fresh_config_dir("working-status");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![
            Reply::ToolCall {
                name: "fixture_slow".to_string(),
                arguments: format!("{{\"release\": \"{}\"}}", release.display()),
            },
            Reply::Text("slow done ws5".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        write_tool(&dir, "fixture_slow.sh", SLOW_TOOL);
        let mut pty = spawn_tui(&dir, &[]);

        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let turn_at = pty.raw().len();
        pty.send(b"run the slow tool\r").unwrap();
        wait_for_squeezed_after(&mut pty, "fixture_slow(", turn_at, "the running row");
        pty.read_for(Duration::from_secs(3));
        let during = since(&pty, turn_at);
        let at = repaint_showing(&mut pty, 24, 100, &["fixture_slow(", "Working"]);
        let frame = squeezed(&since(&pty, at));
        fs::write(&release, b"").unwrap();
        wait_for_squeezed_after(&mut pty, "slow done ws5", turn_at, "the reply");

        assert!(
            frame.contains("Working"),
            "no Working status while the tool runs:\n{frame}"
        );
        assert!(
            !squeezed(&during).contains("Runningfixture_slow")
                && !frame.contains("Runningfixture_slow"),
            "the old `Running <tool>` status is still painted:\n{frame}"
        );
        let has_seconds = ["2s", "3s", "4s", "5s", "6s"]
            .iter()
            .any(|s| frame.contains(s));
        assert!(
            has_seconds,
            "no `<n>s` elapsed while the tool runs:\n{frame}"
        );
        quit_and_check(&mut pty);
    }
}

mod welcome_sweep {
    //! The welcome wordmark's startup animation as a user sees it: the
    //! letters build in, then a bright band moves over them for a few
    //! seconds, never under NO_COLOR, settled at once by the first key or
    //! click, and a 40x20 welcome that keeps the small wordmark and the
    //! version.
    use std::time::{Duration, Instant};

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    /// Whether an SGR parameter list sets a white or bright-white
    /// foreground, in any of the spellings a backend may use. The
    /// components of an extended colour are skipped, so an RGB channel of
    /// 97 is not read as bright white.
    fn sets_white(params: &[u16]) -> bool {
        let mut i = 0;
        while i < params.len() {
            match params[i] {
                38 | 48 | 58 => match params.get(i + 1) {
                    Some(5) => {
                        if params[i] == 38 && matches!(params.get(i + 2), Some(15 | 7)) {
                            return true;
                        }
                        i += 3;
                    }
                    Some(2) => i += 5,
                    _ => i += 1,
                },
                37 | 97 => return true,
                _ => i += 1,
            }
        }
        false
    }

    pub(super) fn white_in(raw: &[u8]) -> bool {
        sgr_params(raw).iter().any(|p| sets_white(p))
    }

    /// Whether the foreground is white after one SGR parameter list, given
    /// whether it was before; the spellings are those of [`sets_white`].
    fn white_after(params: &[u16], mut white: bool) -> bool {
        let mut i = 0;
        while i < params.len() {
            match params[i] {
                38 => match params.get(i + 1) {
                    Some(5) => {
                        white = matches!(params.get(i + 2), Some(15 | 7));
                        i += 3;
                    }
                    Some(2) => {
                        white = false;
                        i += 5;
                    }
                    _ => i += 1,
                },
                48 | 58 => match params.get(i + 1) {
                    Some(5) => i += 3,
                    Some(2) => i += 5,
                    _ => i += 1,
                },
                37 | 97 => {
                    white = true;
                    i += 1;
                }
                0 | 30..=36 | 39 | 90..=96 => {
                    white = false;
                    i += 1;
                }
                _ => i += 1,
            }
        }
        white
    }

    /// Every cell one frame writes, as its 1-based (row, column) and
    /// whether it is drawn with a white foreground. The wordmark's glyphs
    /// are one column wide each.
    fn painted_cells(frame: &[u8]) -> Vec<((u16, u16), bool)> {
        let text = String::from_utf8_lossy(frame);
        let mut cells = Vec::new();
        let (mut row, mut column) = (0u16, 0u16);
        let mut white = false;
        let mut chars = text.chars();
        while let Some(c) = chars.next() {
            if c != '\x1b' {
                cells.push(((row, column), white));
                column += 1;
                continue;
            }
            if chars.next() != Some('[') {
                continue;
            }
            let mut params = String::new();
            let mut final_byte = None;
            for c in chars.by_ref() {
                if ('\x40'..='\x7e').contains(&c) {
                    final_byte = Some(c);
                    break;
                }
                params.push(c);
            }
            match final_byte {
                Some('H') => {
                    if let Some((r, c)) = params.split_once(';')
                        && let (Ok(r), Ok(c)) = (r.parse(), c.parse())
                    {
                        (row, column) = (r, c);
                    }
                }
                Some('m') => {
                    let list: Vec<u16> = if params.is_empty() {
                        vec![0]
                    } else {
                        params
                            .split([';', ':'])
                            .map(|p| p.parse().unwrap_or(u16::MAX))
                            .collect()
                    };
                    white = white_after(&list, white);
                }
                _ => {}
            }
        }
        cells
    }

    /// Where the sweep's settled paint ends in `raw`, searched from
    /// `from`: the end of the frame that turns the last cell the band
    /// painted white back to its settled colour. The band trails off the
    /// wordmark's right edge, so its last frames paint no white at all;
    /// only the cells it left white say whether it is still on screen.
    /// The rules are white too, so a full paint (the only kind that draws
    /// them) is not read as band.
    pub(super) fn sweep_settled_at(raw: &[u8], from: usize) -> Option<usize> {
        const SYNC_START: &[u8] = b"\x1b[?2026h";
        const SYNC_END: &[u8] = b"\x1b[?2026l";
        let mut band = std::collections::HashSet::new();
        let mut banded = false;
        let mut at = from;
        while let Some(start) = find(raw, SYNC_START, at) {
            let end = find(raw, SYNC_END, start)? + SYNC_END.len();
            let frame = &raw[start..end];
            let full_paint = stripped(frame).contains('\u{2500}');
            for (cell, white) in painted_cells(frame) {
                if white && !full_paint {
                    band.insert(cell);
                    banded = true;
                } else {
                    band.remove(&cell);
                }
            }
            if banded && band.is_empty() {
                return Some(end);
            }
            at = end;
        }
        None
    }

    /// The primary device-attributes query a terminal answers at once.
    const DA1_QUERY: &[u8] = b"\x1b[c";
    /// A VT220-class terminal's answer to it.
    const DA1_REPLY: &[u8] = b"\x1b[?62;22c";
    /// What precedes the query when it closes the keyboard-enhancement
    /// probe, which the harness answers itself.
    const KEYBOARD_FLAGS_QUERY: &[u8] = b"\x1b[?u";

    /// Reads in short slices for `window`, answering each device-attributes
    /// query outside the keyboard probe as a real terminal would, and
    /// returns per slice when it ended (since `start`) and the raw range it
    /// added. `answered` is how far the queries have been answered, so none
    /// is answered twice.
    fn slices(
        pty: &mut Pty,
        start: Instant,
        window: Duration,
        answered: &mut usize,
    ) -> Vec<(Duration, usize, usize)> {
        let mut out = Vec::new();
        let end = Instant::now() + window;
        while Instant::now() < end {
            let from = pty.raw().len();
            pty.read_for(Duration::from_millis(20));
            while let Some(at) = find(pty.raw(), DA1_QUERY, *answered) {
                *answered = at + DA1_QUERY.len();
                if !pty.raw()[..at].ends_with(KEYBOARD_FLAGS_QUERY) {
                    pty.send(DA1_REPLY).unwrap();
                }
            }
            out.push((start.elapsed(), from, pty.raw().len()));
        }
        out
    }

    /// Boots the TUI as a terminal that answers its probes would, and
    /// returns once the first frame is on screen: the instant it showed,
    /// the raw offset it starts at, and how far the queries are answered.
    fn boot(pty: &mut Pty) -> (Instant, usize, usize) {
        let mut answered = 0;
        let deadline = Instant::now() + PTY_DEADLINE;
        loop {
            slices(
                pty,
                Instant::now(),
                Duration::from_millis(20),
                &mut answered,
            );
            if let Some(at) = find(pty.raw(), ENTER_ALT, 0)
                && squeezed(&since(pty, at)).contains("nosession")
            {
                return (Instant::now(), at, answered);
            }
            assert!(
                Instant::now() < deadline,
                "the TUI never drew its first frame"
            );
        }
    }

    /// On start, with a terminal that answers its probes, the wordmark is
    /// repainted several times with a white band once it has built in
    /// (long enough to be seen, about three seconds in all), and then the
    /// band is gone and the screen goes still. The end is the settled
    /// paint itself, so a slow host that paints it late still has the
    /// whole quiet second measured from it.
    #[test]
    fn the_sweep_paints_a_moving_band_for_a_moment_and_ends() {
        let dir = fresh_config_dir("sweep-moves");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        let (shown, first, mut answered) = boot(&mut pty);
        let mut seen = Vec::new();
        let deadline = Instant::now() + PTY_DEADLINE;
        let settled_at = loop {
            seen.extend(slices(
                &mut pty,
                shown,
                Duration::from_millis(100),
                &mut answered,
            ));
            if let Some(end) = sweep_settled_at(pty.raw(), first) {
                break end;
            }
            assert!(
                Instant::now() < deadline,
                "the sweep never painted the settled wordmark after its band: {:?}",
                String::from_utf8_lossy(&pty.raw()[first..])
            );
        };
        let frames: Vec<Duration> = std::iter::once((Duration::ZERO, first, seen[0].1))
            .chain(seen.iter().copied())
            .filter(|(_, from, _)| *from < settled_at)
            .filter(|(_, from, to)| white_in(&pty.raw()[*from..(*to).min(settled_at)]))
            .map(|(at, _, _)| at)
            .collect();
        assert!(
            frames.len() >= 3,
            "the band was painted in {} slices from the first frame on, not a sweep: {frames:?}",
            frames.len()
        );
        let last = *frames.last().unwrap();
        assert!(
            last >= Duration::from_millis(500),
            "the band was gone {last:?} after the first frame: too short to be seen"
        );
        assert!(
            last <= Duration::from_millis(3500),
            "the band was still painted {last:?} after the first frame"
        );
        slices(
            &mut pty,
            Instant::now(),
            Duration::from_millis(1000),
            &mut answered,
        );
        let after = &pty.raw()[settled_at..];
        assert!(
            !white_in(after),
            "the band was painted again after the settled wordmark: {:?}",
            String::from_utf8_lossy(after)
        );
        assert_eq!(
            pty.raw().len(),
            settled_at,
            "the screen kept changing after the sweep: {:?}",
            String::from_utf8_lossy(after)
        );
        let settled = repaint(&mut pty, 40, 101);
        // The rules under the transcript are white too, so only the rows
        // down to the version line under the wordmark are read.
        let version = concat!("v", env!("CARGO_PKG_VERSION"));
        let below = find(pty.raw(), version.as_bytes(), settled).expect("no version line");
        assert!(
            !white_in(&pty.raw()[settled..below]),
            "the settled wordmark still carries the band"
        );
        quit_and_check(&mut pty);
    }

    /// Under NO_COLOR the sweep does not run: from the first frame on the
    /// idle screen is still, and no frame carries the band.
    #[test]
    fn no_color_starts_still() {
        let dir = fresh_config_dir("sweep-no-color");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[("NO_COLOR", "1")]);
        let (_, _, mut answered) = boot(&mut pty);
        slices(
            &mut pty,
            Instant::now(),
            Duration::from_millis(150),
            &mut answered,
        );
        let quiet_from = pty.raw().len();
        slices(
            &mut pty,
            Instant::now(),
            Duration::from_millis(1000),
            &mut answered,
        );
        assert_eq!(
            pty.raw().len(),
            quiet_from,
            "the NO_COLOR screen kept changing at startup: {:?}",
            String::from_utf8_lossy(&pty.raw()[quiet_from..])
        );
        assert!(!white_in(pty.raw()), "a NO_COLOR frame carried the band");
        quit_and_check(&mut pty);
    }

    /// Waits for the band to show, then asserts the screen goes still soon
    /// after an input sent at that moment, well before the sweep would have
    /// run its course.
    fn settles_after(pty: &mut Pty, input: &[u8], what: &str) {
        let (_, first, mut answered) = boot(pty);
        let by = Instant::now() + Duration::from_millis(1000);
        while !white_in(&pty.raw()[first..]) && Instant::now() < by {
            slices(
                pty,
                Instant::now(),
                Duration::from_millis(20),
                &mut answered,
            );
        }
        assert!(
            white_in(&pty.raw()[first..]),
            "the sweep was not running after the first frame, so {what} settles nothing"
        );
        pty.send(input).unwrap();
        slices(
            pty,
            Instant::now(),
            Duration::from_millis(250),
            &mut answered,
        );
        let quiet_from = pty.raw().len();
        slices(
            pty,
            Instant::now(),
            Duration::from_millis(800),
            &mut answered,
        );
        assert_eq!(
            pty.raw().len(),
            quiet_from,
            "the sweep kept running after {what}: {:?}",
            String::from_utf8_lossy(&pty.raw()[quiet_from..])
        );
    }

    #[test]
    fn the_first_key_settles_the_sweep() {
        let dir = fresh_config_dir("sweep-key");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        settles_after(&mut pty, b"x", "a key");
        quit_declining_save(&mut pty);
    }

    #[test]
    fn a_click_settles_the_sweep() {
        let dir = fresh_config_dir("sweep-click");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        settles_after(&mut pty, b"\x1b[<0;10;3M\x1b[<0;10;3m", "a click");
        quit_and_check(&mut pty);
    }

    /// At 40x20 the welcome is the small wordmark with the version under
    /// it, and nothing else: no model, no hints.
    #[test]
    fn forty_by_twenty_keeps_the_small_wordmark_and_the_version() {
        let dir = fresh_config_dir("sweep-40x20");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.read_for(Duration::from_millis(3700));
        let at = repaint(&mut pty, 20, 40);
        let frame = since(&pty, at);
        let flat = squeezed(&frame);
        let version = concat!("v", env!("CARGO_PKG_VERSION"));
        assert!(
            flat.contains(r"\__\___/\_,\___/\__\___|"),
            "no wordmark at 40x20:\n{frame}"
        );
        assert!(flat.contains(version), "no version at 40x20:\n{frame}");
        for gone in [
            "model:",
            "Type \".help\"",
            "Tip: Press Ctrl-C",
            "Empty prompt",
        ] {
            assert!(
                !flat.contains(&squeezed(gone)),
                "{gone:?} shows at 40x20:\n{frame}"
            );
        }
        // The repaint writes the screen top to bottom.
        let mark_at = flat.find(r"\__\___/\_,\___/\__\___|");
        let version_at = flat.find(version);
        assert!(
            matches!((mark_at, version_at), (Some(m), Some(v)) if m < v),
            "the wordmark is not above the version at 40x20:\n{frame}"
        );
        quit_and_check(&mut pty);
    }

    #[test]
    fn a_paste_settles_the_sweep() {
        let dir = fresh_config_dir("sweep-paste");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        settles_after(&mut pty, b"\x1b[200~pasted p4s\x1b[201~", "a paste");
        quit_declining_save(&mut pty);
    }

    /// A resize while the band moves does not settle it: the band is
    /// still painted well after the resize's own repaint.
    #[test]
    fn a_resize_does_not_settle_the_sweep() {
        let dir = fresh_config_dir("sweep-resize");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        let (_, first, mut answered) = boot(&mut pty);
        let by = Instant::now() + Duration::from_millis(1000);
        while !white_in(&pty.raw()[first..]) && Instant::now() < by {
            slices(
                &mut pty,
                Instant::now(),
                Duration::from_millis(20),
                &mut answered,
            );
        }
        assert!(
            white_in(&pty.raw()[first..]),
            "the sweep was not running after the first frame"
        );
        pty.resize(40, 101).unwrap();
        slices(
            &mut pty,
            Instant::now(),
            Duration::from_millis(250),
            &mut answered,
        );
        let later = pty.raw().len();
        slices(
            &mut pty,
            Instant::now(),
            Duration::from_millis(600),
            &mut answered,
        );
        assert!(
            white_in(&pty.raw()[later..]),
            "the band stopped with the resize: {:?}",
            String::from_utf8_lossy(&pty.raw()[later..])
        );
        quit_and_check(&mut pty);
    }

    /// The wordmark builds in from the left: the first frame lacks its
    /// right part, and once the animation has run the whole wordmark is
    /// there, bold and not dim.
    #[test]
    fn the_wordmark_builds_in_and_settles_bold() {
        let full_row = "██╔════╝██╔═══██╗╚██╗██╔╝██╔═══██╗╚══██╔══╝██╔════╝";
        let dir = fresh_config_dir("sweep-reveal");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        let (_, first, mut answered) = boot(&mut pty);
        let built = squeezed(&since(&pty, first));
        assert!(
            !built.contains(full_row),
            "the whole wordmark is on the first frame:\n{built}"
        );
        slices(
            &mut pty,
            Instant::now(),
            Duration::from_millis(3700),
            &mut answered,
        );
        let settled = repaint(&mut pty, 40, 101);
        let frame = squeezed(&since(&pty, settled));
        assert!(
            frame.contains(full_row),
            "the settled frame lacks the whole wordmark:\n{frame}"
        );
        let raw = pty.raw();
        let at = find(raw, "█".as_bytes(), settled).expect("no wordmark after the sweep");
        let params = sgr_params(&raw[settled..at]);
        let dim = params
            .iter()
            .fold(false, |dim, p| dim_after(p).unwrap_or(dim));
        // Bold is `1` on its own; `22` or `0` resets it.
        let bold = params.iter().fold(false, |bold, p| {
            let mut state = None;
            let mut i = 0;
            while i < p.len() {
                match p[i] {
                    38 | 48 | 58 => {
                        i += match p.get(i + 1) {
                            Some(5) => 3,
                            Some(2) => 5,
                            _ => 1,
                        };
                        continue;
                    }
                    1 => state = Some(true),
                    0 | 22 => state = Some(false),
                    _ => {}
                }
                i += 1;
            }
            state.unwrap_or(bold)
        });
        let shown = String::from_utf8_lossy(&raw[settled..at]).into_owned();
        assert!(!dim, "the settled wordmark is still dim: {shown:?}");
        assert!(bold, "the settled wordmark is not bold: {shown:?}");
        quit_and_check(&mut pty);
    }

    /// A short terminal gives up the wordmark before the version: at every
    /// height the version shows, the wide wordmark from 80x16 up, and no
    /// wordmark at all at 80x12.
    #[test]
    fn a_short_terminal_drops_the_wordmark_before_the_version() {
        let dir = fresh_config_dir("sweep-short");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.read_for(Duration::from_millis(3700));
        let version = concat!("v", env!("CARGO_PKG_VERSION"));
        let big_row = "╚██████╗╚██████╔╝██║╚██████╔╝██║███████╗";
        let small_row = r"\__\___/\_,\___/\__\___|";
        let mut seen = Vec::new();
        for (i, rows) in (12u16..=20).enumerate() {
            // Alternate the width so no resize is coalesced away.
            let cols = if i % 2 == 0 { 80 } else { 81 };
            // The footer is the frame's last row, so a frame that shows it
            // has painted the welcome above it too.
            let at = repaint_showing(&mut pty, rows, cols, &[version, "no session"]);
            let frame = since(&pty, at);
            let flat = squeezed(&frame);
            let big = flat.contains(big_row);
            let small = flat.contains(small_row);
            assert!(
                flat.contains(version),
                "at {cols}x{rows} the version is gone:\n{frame}"
            );
            if rows >= 16 {
                assert!(big, "at {cols}x{rows} the wide wordmark is gone:\n{frame}");
            }
            if rows == 12 {
                assert!(
                    !big && !small,
                    "at {cols}x{rows} a wordmark is drawn:\n{frame}"
                );
            }
            seen.push((rows, big, small));
        }
        eprintln!("rows/wide/small: {seen:?}");
        quit_and_check(&mut pty);
    }
}

mod wait_race {
    //! A line sent mid-turn ends a wait only while the awaited work is
    //! still running: a job already finished when the line is waiting is
    //! reported ready, and the line reaches the model with that result.
    use std::fs;
    use std::time::{Duration, Instant};

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::tui_harness::*;

    fn quick_tool(done: &std::path::Path) -> String {
        format!(
            "#!/usr/bin/env bash\n\
             \n\
             # @describe Finish at once.\n\
             \n\
             # @env LLM_OUTPUT=/dev/stdout The output path\n\
             \n\
             main() {{\n\
             \x20   echo \"own result r8k\" >> \"$LLM_OUTPUT\"\n\
             \x20   echo done > \"{}\"\n\
             }}\n",
            done.display()
        )
    }

    /// The job finishes, a line is sent while the model is still deciding
    /// to wait, and then the model calls `job__wait`: the wait reports the
    /// job ready rather than `user_message`, and the same request carries
    /// the line twice: the notification copy and the user turn.
    #[test]
    fn a_wait_on_a_finished_job_reports_it_ready_with_a_line_waiting() {
        let dir = fresh_config_dir("wait-race-ready");
        let _guard = TempDirGuard(dir.clone());
        let done = dir.join("job.done");
        let gate = dir.join("gate");
        let fake = FakeLlm::start(vec![
            Reply::ToolCall {
                name: "job__start".to_string(),
                arguments: r#"{"tool":"fixture_quick","arguments":{}}"#.to_string(),
            },
            Reply::After {
                gate: gate.clone(),
                reply: Box::new(Reply::ToolCall {
                    name: "job__wait".to_string(),
                    arguments: "{}".to_string(),
                }),
            },
            Reply::Text("waited r8k".to_string()),
        ]);
        write_fake_llm_config_with(&dir, &fake, "enabled_tools:\n  - fixture_quick\n");
        write_tool(&dir, "fixture_quick.sh", &quick_tool(&done));
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();

        pty.send(b"start it then wait\r").unwrap();
        wait_for_file(&mut pty, &done, "the job's done file");
        let deadline = Instant::now() + PTY_DEADLINE;
        while fake.served() < 2 {
            assert!(Instant::now() < deadline, "the model was never asked again");
            pty.read_for(Duration::from_millis(100));
        }
        // Let the job's process exit and its task end.
        pty.read_for(Duration::from_millis(800));
        pty.send(b"sent with it r8k\r").unwrap();
        pty.read_for(Duration::from_millis(800));
        fs::write(&gate, b"").unwrap();
        wait_for_squeezed_after(&mut pty, "waited r8k", 0, "the reply after the wait");

        let bodies = fake.bodies();
        let after_wait = bodies.get(2).expect("no request followed the wait");
        assert!(
            after_wait.contains(r#"\"status\":\"ready\""#),
            "the finished job's wait did not report it ready: {after_wait}"
        );
        assert!(
            !after_wait.contains(r#"\"status\":\"user_message\""#),
            "the wait gave up a finished job for the line: {after_wait}"
        );
        assert_eq!(
            after_wait.matches("sent with it r8k").count(),
            MID_TURN_COPIES,
            "the line did not reach the model as the result's notification copy plus the \
             user turn after it: {after_wait}"
        );
        let rows = messages(after_wait);
        let drained = rows
            .iter()
            .rposition(|r| r.0 == "tool" && r.1.contains("sent with it r8k"));
        let next = drained.and_then(|at| rows.get(at + 1));
        assert!(
            next.is_some_and(|r| r.0 == "user"
                && r.1.contains("[The user sent you")
                && r.1.contains("sent with it r8k")),
            "the message after the drained tool result is not a mid-turn user turn carrying the line \
             (got {next:?}): {after_wait}"
        );
        quit_clearing_any_draft(&mut pty);
    }
}

mod mouse {
    //! Mouse reports, drags included, come back on when the screen comes
    //! back from an editor the terminal was lent to.
    use std::time::Duration;

    use super::common::tui_harness::*;

    #[test]
    fn the_mouse_reports_come_back_after_a_lent_editor() {
        let dir = fresh_config_dir("mouse-after-lend");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let editor = if std::path::Path::new("/usr/bin/true").exists() {
            "/usr/bin/true"
        } else {
            "/bin/true"
        };
        let mut pty = spawn_tui(&dir, &[("EDITOR", editor), ("VISUAL", editor)]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.read_for(HOTKEY_GAP);

        let edit_at = pty.raw().len();
        pty.send(b".edit config\r").unwrap();
        let left = pty
            .wait_for_raw(LEAVE_ALT, edit_at, PTY_DEADLINE)
            .expect("`.edit config` did not release the terminal");
        let re_entered = wait_for_re_entry(&mut pty, left);
        pty.read_for(Duration::from_millis(800));
        let back = String::from_utf8_lossy(&pty.raw()[re_entered..]).into_owned();
        for mode in ["\x1b[?1000h", "\x1b[?1002h", "\x1b[?1006h"] {
            assert!(
                back.contains(mode),
                "the return from the editor did not ask for {mode:?}: {back:?}"
            );
        }
        quit_and_check(&mut pty);
    }
}

mod session_undo_and_rename {
    //! What the model is sent after `.undo` takes back a line sent mid-turn,
    //! and what a named session's rename and later leave draw.
    use std::fs;
    use std::time::{Duration, Instant};

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    /// After a tool turn that took a line mid-turn, one `.undo` puts the line
    /// back in the composer; sending it again goes to the model once, as a
    /// user prompt after the kept opener, with nothing of the reply that
    /// followed the line and every tool call still answered by its result.
    #[test]
    fn a_resent_line_after_undo_reaches_the_model_once_without_the_undone_reply() {
        let dir = fresh_config_dir("probe-undo-resend");
        let _guard = TempDirGuard(dir.clone());
        let tool_a = dir.join("tool-a");
        let fake = FakeLlm::start(vec![
            sleep_call(&tool_a),
            Reply::Text("undone-reply-p7q".to_string()),
            Reply::Text("fresh-reply-p7q".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        write_tool(&dir, "fixture_sleep.sh", SLEEP_TOOL);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(40, 100).unwrap();
        pty.read_for(Duration::from_millis(400));
        start_temporary_session(&mut pty, ".session");

        let turn_at = pty.raw().len();
        pty.send(b"opener-p7q\r").unwrap();
        wait_for_file(
            &mut pty,
            &dir.join("tool-a-started"),
            "the sleep tool's start",
        );
        pty.read_for(Duration::from_millis(300));
        pty.send(b"midline-p7q\r").unwrap();
        pty.read_for(Duration::from_millis(800));
        fs::write(dir.join("tool-a-release"), b"").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "undone-reply-p7q",
            turn_at,
            "the tool turn's reply",
        );
        wait_until_no_pending(&mut pty);
        assert_eq!(
            fake.served(),
            2,
            "the mid-turn line went out as its own turn"
        );

        clear_any_draft(&mut pty);
        pty.send(b".undo\r").unwrap();
        pty.read_for(Duration::from_millis(1500));
        let mut toggle = false;
        let frame = next_frame(&mut pty, &mut toggle);
        let draft = composer_row_with_footer(&frame, "fake:fake-model");
        assert_eq!(
            draft, "midline-p7q",
            "the undo did not put the line back:\n{frame}"
        );

        let sent_at = pty.raw().len();
        pty.send(b"\r").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "fresh-reply-p7q",
            sent_at,
            "the resent line's reply",
        );
        pty.read_for(Duration::from_millis(800));
        quit_declining_save(&mut pty);

        let bodies = fake.bodies();
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        let last = &bodies[2];
        let rows = messages(last);
        let users: Vec<&str> = rows
            .iter()
            .filter(|r| r.0 == "user")
            .map(|r| r.1.as_str())
            .collect();
        assert!(
            users.iter().any(|t| t.contains("opener-p7q")),
            "the kept opener is not in the next request: {rows:?}"
        );
        assert_eq!(
            last.matches("midline-p7q").count(),
            1,
            "the resent line is not in the request exactly once: {rows:?}"
        );
        assert!(
            users.last().is_some_and(|t| t.contains("midline-p7q")),
            "the resent line is not the last user prompt: {rows:?}"
        );
        assert!(
            !last.contains("undone-reply-p7q"),
            "the reply that followed the undone line still reached the model: {rows:?}"
        );
        let called: Vec<&String> = rows.iter().flat_map(|r| r.2.iter()).collect();
        let answered: Vec<&String> = rows.iter().filter_map(|r| r.3.as_ref()).collect();
        for id in &called {
            assert!(
                answered.contains(id),
                "tool call {id} has no result in the request: {rows:?}"
            );
        }
    }

    /// Waits for `marker` after `from`, answering a save question `n`.
    fn wait_declining(pty: &mut Pty, marker: &str, from: usize) -> String {
        let deadline = Instant::now() + PTY_DEADLINE;
        loop {
            let text = pty.read_for(Duration::from_millis(300));
            if text.contains("Save session?") {
                pty.read_for(HOTKEY_GAP);
                pty.send(b"n").unwrap();
            }
            let shown = since(pty, from);
            if squeezed(&shown).contains(&squeezed(marker)) {
                return shown;
            }
            assert!(
                Instant::now() < deadline,
                "{marker:?} never appeared:\n{shown}"
            );
        }
    }

    fn frame_where(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 40, 100, |frame| shows(&squeezed(frame)));
        since(pty, at)
    }

    /// A named session saved under a new name says `session <old> saved as
    /// <new>`, keeps the conversation on screen and writes the new file; a
    /// re-save under its own name keeps the view too; a later `.exit
    /// session` leaves under the new name and clears the view.
    #[test]
    fn renaming_a_named_session_keeps_the_view_and_a_later_leave_clears_it() {
        let dir = fresh_config_dir("probe-rename-named");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "");
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(40, 100).unwrap();
        pty.read_for(HOTKEY_GAP);

        let at = pty.raw().len();
        pty.send(b".session alpha-r9\r").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "entered session alpha-r9",
            at,
            "the enter divider",
        );
        dry_run_exchange(&mut pty, "kept-line-r9");

        let at = pty.raw().len();
        pty.send(b".save session\r").unwrap();
        pty.read_for(Duration::from_millis(1500));
        let resaved = frame_where(&mut pty, |f| f.contains("kept-line-r9"));
        let flat = squeezed(&resaved);
        assert!(
            flat.contains("kept-line-r9") && !squeezed(&since(&pty, at)).contains("leftsession"),
            "re-saving under the same name cleared the view or read as a leave:\n{resaved}"
        );

        let at = pty.raw().len();
        pty.send(b".save session beta-r9\r").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "session alpha-r9 saved as beta-r9",
            at,
            "the rename divider",
        );
        let renamed = frame_where(&mut pty, |f| f.contains("sessionalpha-r9savedasbeta-r9"));
        let flat = squeezed(&renamed);
        assert!(
            flat.contains("kept-line-r9"),
            "the rename cleared the view:\n{renamed}"
        );
        assert!(
            !squeezed(&since(&pty, at)).contains("leftsession"),
            "the rename reads as a leave:\n{renamed}"
        );
        let saved: Vec<_> = walk(&dir)
            .into_iter()
            .filter(|p| p.display().to_string().contains("beta-r9"))
            .collect();
        assert!(
            !saved.is_empty(),
            "no file for the session saved as beta-r9"
        );

        let left_at = pty.raw().len();
        pty.send(b".exit session\r").unwrap();
        wait_declining(&mut pty, "left session beta-r9", left_at);
        let after = frame_where(&mut pty, |f| f.contains("leftsessionbeta-r9"));
        assert!(
            !squeezed(&after).contains("kept-line-r9"),
            "leaving the renamed session did not clear the view:\n{after}"
        );
        quit_declining_save(&mut pty);
    }

    /// A saved session of two exchanges on the fake model, numbered so
    /// they can be told apart.
    fn write_two_exchange_session(dir: &std::path::Path, name: &str) {
        let sessions = dir.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        let mut yaml = String::from("model: fake:fake-model\nmessages:\n");
        for n in 0..2 {
            yaml.push_str(&format!(
                "- role: user\n  content: 'asked-{n}-u5r'\n\
                 - role: assistant\n  content: 'replied-{n}-u5r'\n"
            ));
        }
        fs::write(sessions.join(format!("{name}.yaml")), yaml).unwrap();
    }

    /// A session entered from inside the TUI with `/session <name>` (slash
    /// prefix) draws its two restored exchanges; `/undo` takes the newest
    /// one off the screen and hands its prompt back, and a fresh line sent
    /// next reaches the model after the kept exchange only: session and
    /// transcript stay in step on an undo into restored history.
    #[test]
    fn undo_into_a_session_resumed_in_app_keeps_the_model_in_step_with_the_screen() {
        let dir = fresh_config_dir("probe-undo-resumed-in-app");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text("fresh-reply-u5r".to_string())]);
        write_fake_llm_config_with(&dir, &fake, "command_prefix: slash\n");
        write_two_exchange_session(&dir, "kept-u5r");
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(40, 100).unwrap();
        pty.read_for(HOTKEY_GAP);

        let at = pty.raw().len();
        pty.send(b"/session kept-u5r\r").unwrap();
        wait_for_squeezed_after(&mut pty, "replied-1-u5r", at, "the restored history");
        let shown = frame_where(&mut pty, |f| f.contains("replied-1-u5r"));
        for text in ["asked-0-u5r", "replied-0-u5r", "asked-1-u5r"] {
            assert!(
                squeezed(&shown).contains(text),
                "{text:?} is not shown after the in-app resume:\n{shown}"
            );
        }

        clear_any_draft(&mut pty);
        pty.send(b"/undo\r").unwrap();
        pty.read_for(Duration::from_millis(1200));
        let undone = frame_where(&mut pty, |f| !f.contains("replied-1-u5r"));
        let flat = squeezed(&undone);
        assert!(
            !flat.contains("replied-1-u5r") && !flat.contains("\u{258E}asked-1-u5r"),
            "/undo left the newest restored exchange on screen:\n{undone}"
        );
        assert!(
            !flat.contains(">/undo"),
            "the /undo line stayed on screen:\n{undone}"
        );
        assert!(
            flat.contains("asked-0-u5r") && flat.contains("replied-0-u5r"),
            "/undo took more than the newest exchange:\n{undone}"
        );
        assert_eq!(
            composer_row_with_footer(&undone, "fake:fake-model"),
            "asked-1-u5r",
            "the composer does not hold the undone prompt:\n{undone}"
        );

        clear_any_draft(&mut pty);
        let sent_at = pty.raw().len();
        pty.send(b"new-line-u5r\r").unwrap();
        wait_for_squeezed_after(&mut pty, "fresh-reply-u5r", sent_at, "the new reply");
        pty.read_for(Duration::from_millis(600));
        quit_declining_save(&mut pty);

        let bodies = fake.bodies();
        assert_eq!(bodies.len(), 1, "{bodies:?}");
        let rows = messages(&bodies[0]);
        let talk: Vec<(&str, &str)> = rows
            .iter()
            .filter(|r| r.0 == "user" || r.0 == "assistant")
            .map(|r| (r.0.as_str(), r.1.as_str()))
            .collect();
        assert!(
            !bodies[0].contains("asked-1-u5r") && !bodies[0].contains("replied-1-u5r"),
            "the undone restored exchange still reached the model: {talk:?}"
        );
        let user_texts: Vec<&str> = talk
            .iter()
            .filter(|(role, _)| *role == "user")
            .map(|(_, t)| *t)
            .collect();
        assert!(
            user_texts.len() == 2
                && user_texts[0].contains("asked-0-u5r")
                && user_texts[1].contains("new-line-u5r"),
            "the request is not the kept exchange then the new line: {talk:?}"
        );
        assert!(
            bodies[0].contains("replied-0-u5r"),
            "the kept restored reply did not reach the model: {talk:?}"
        );
    }
}

mod surfaces_hints_and_anchored_wordmark {
    //! What the main screen looks like on a truecolor terminal and while
    //! typing: each region on its own shade of the dark or light theme,
    //! no fills under NO_COLOR, idle hints that are never cut mid-hint,
    //! and a welcome wordmark that holds its rows while the command
    //! palette opens and closes above the composer.
    use std::time::Duration;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const VERSION: &str = concat!("v", env!("CARGO_PKG_VERSION"));

    fn boot(scenario: &str, extra: &str, env: &[(&str, &str)]) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, extra);
        let mut pty = spawn_tui(&dir, env);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    /// Whether some SGR from `from` on sets `kind` (38 foreground, 48
    /// background) to the exact truecolor `rgb`.
    fn sets_rgb(raw: &[u8], from: usize, kind: u16, rgb: (u16, u16, u16)) -> bool {
        let wanted = [kind, 2, rgb.0, rgb.1, rgb.2];
        sgr_params(&raw[from..])
            .iter()
            .any(|params| params.windows(5).any(|w| w == wanted))
    }

    /// Every truecolor background set from `from` on.
    fn backgrounds(raw: &[u8], from: usize) -> Vec<(u16, u16, u16)> {
        let mut out = Vec::new();
        for params in sgr_params(&raw[from..]) {
            for w in params.windows(5) {
                if w[0] == 48 && w[1] == 2 && !out.contains(&(w[2], w[3], w[4])) {
                    out.push((w[2], w[3], w[4]));
                }
            }
        }
        out
    }

    /// The default themes' palette: the transcript on the
    /// base shade, the composer raised, the status row and footer on the
    /// chrome shade, faded text (the composer's placeholder) in its own
    /// colour; the light theme mirrors the lightness.
    #[test]
    fn each_theme_draws_the_ruled_surface_shades_on_a_truecolor_terminal() {
        for (theme, base, raised, chrome, faded) in [
            (
                "dark",
                (30, 34, 48),
                (42, 48, 66),
                (22, 25, 34),
                (154, 165, 191),
            ),
            (
                "light",
                (236, 239, 245),
                (221, 226, 236),
                (246, 247, 250),
                (86, 96, 122),
            ),
        ] {
            let (mut pty, _guard) = boot(
                &format!("probe-surfaces-{theme}"),
                &format!("theme: {theme}\n"),
                &[("COLORTERM", "truecolor")],
            );
            let at = repaint_until(&mut pty, 24, 80, |f| {
                squeezed(f).contains("nosession") && f.contains(VERSION)
            });
            let raw = pty.raw();
            for (what, kind, rgb) in [
                ("the transcript's base background", 48, base),
                ("the composer's raised background", 48, raised),
                ("the status and footer chrome background", 48, chrome),
                ("the faded placeholder text", 38, faded),
            ] {
                assert!(
                    sets_rgb(raw, at, kind, rgb),
                    "theme {theme}: {what} is not rgb{rgb:?}; backgrounds drawn: {:?}\n{}",
                    backgrounds(raw, at),
                    since(&pty, at)
                );
            }
            quit_and_check(&mut pty);
        }
    }

    /// NO_COLOR on a truecolor terminal fills no region: no background
    /// colour is set anywhere on the main screen.
    #[test]
    fn no_color_on_a_truecolor_terminal_fills_no_surface() {
        let (mut pty, _guard) = boot(
            "probe-surfaces-no-color",
            "theme: dark\n",
            &[("COLORTERM", "truecolor"), ("NO_COLOR", "1")],
        );
        let at = repaint_until(&mut pty, 24, 80, |f| {
            squeezed(f).contains("nosession") && f.contains(VERSION)
        });
        let fills: Vec<Vec<u16>> = sgr_params(&pty.raw()[at..])
            .into_iter()
            .filter(|p| {
                p.iter()
                    .any(|&n| n == 48 || (40..=47).contains(&n) || (100..=107).contains(&n))
            })
            .collect();
        assert!(
            fills.is_empty(),
            "NO_COLOR still fills a background: {fills:?}\n{}",
            since(&pty, at)
        );
        quit_and_check(&mut pty);
    }

    /// The idle hints, whatever the width: every hint drawn is whole
    /// (`Alt+S = threads`, never `Alt+S = thr` or a bare `Alt+S`), and at
    /// 80 columns all five show in order.
    #[test]
    fn the_idle_hints_are_whole_at_every_width() {
        let (mut pty, _guard) = boot("probe-hints-widths", "", &[]);
        let full = repaint_until(&mut pty, 24, 80, |f| squeezed(f).contains("Alt+X=todo"));
        let frame = squeezed(&since(&pty, full));
        assert!(
            frame.contains("?=keysAlt+T=tasksAlt+S=threadsAlt+R=runsAlt+X=todo"),
            "at 80 columns the idle hints are not `? = keys  Alt+T = tasks  Alt+S = threads  Alt+R = runs  Alt+X = todo`:\n{frame}"
        );
        let mut drafted = false;
        for (draft, cols) in [
            ("", 60),
            ("", 50),
            ("", 44),
            ("", 40),
            ("", 33),
            ("", 28),
            ("x", 50),
            ("x", 40),
            ("x", 30),
        ] {
            if !draft.is_empty() && !drafted {
                drafted = true;
                pty.send(draft.as_bytes()).unwrap();
                pty.read_for(Duration::from_millis(400));
            }
            let at = repaint_until(&mut pty, 20, cols, |f| f.contains(VERSION));
            let flat = squeezed(&since(&pty, at));
            for (key, word) in [
                ("?=", "keys"),
                ("Alt+T", "=tasks"),
                ("Alt+S", "=threads"),
                ("Alt+R", "=runs"),
                ("Alt+X", "=todo"),
                ("Alt+O", "=manage"),
            ] {
                for (hit, _) in flat.match_indices(key) {
                    assert!(
                        flat[hit + key.len()..].starts_with(word),
                        "draft {draft:?} at {cols} columns: a hint is cut after {key:?}: {:?}\n{flat}",
                        &flat[hit..(hit + key.len() + 12).min(flat.len())]
                    );
                }
            }
        }
        quit_clearing_any_draft(&mut pty);
    }

    /// The screen rows `needle` was painted on from `from` on.
    fn rows_of(pty: &Pty, needle: &str, from: usize) -> Vec<u16> {
        let mut rows: Vec<u16> = painted_at(pty.raw(), needle.as_bytes(), from)
            .into_iter()
            .map(|(row, _)| row)
            .collect();
        rows.sort_unstable();
        rows.dedup();
        rows
    }

    /// The user's report: the wordmark jumped while the completion list
    /// above the composer grew and shrank. Typing `.` (the palette opens),
    /// then `.ag` (it narrows), then erasing it all (it closes) leaves the
    /// version line under the wordmark on the row it started on, and the
    /// diff paints in between never draw the wordmark or the version
    /// anywhere else.
    #[test]
    fn the_welcome_wordmark_keeps_its_rows_while_the_palette_comes_and_goes() {
        let (mut pty, _guard) = boot("probe-wordmark-anchor", "", &[("NO_COLOR", "1")]);
        let at = repaint_until(&mut pty, 40, 101, |f| f.contains(VERSION));
        let home = rows_of(&pty, VERSION, at);
        assert_eq!(
            home.len(),
            1,
            "the version is not on one row: {home:?}\n{}",
            since(&pty, at)
        );

        let mut typed_from = pty.raw().len();
        for (keys, palette_up) in [
            (&b"."[..], true),
            (&b"ag"[..], true),
            (&b"\x7f\x7f"[..], true),
            (&b"\x7f"[..], false),
        ] {
            pty.send(keys).unwrap();
            pty.read_for(Duration::from_millis(700));
            let moved = rows_of(&pty, VERSION, typed_from);
            assert!(
                moved.iter().all(|row| home.contains(row)),
                "after {keys:?} the version line was drawn on rows {moved:?}, not {home:?}:\n{}",
                since(&pty, typed_from)
            );
            let at = repaint_until(&mut pty, 40, 101, |f| {
                f.contains(VERSION) && (f.contains(".agent") == palette_up)
            });
            let frame = since(&pty, at);
            assert_eq!(
                frame.contains(".agent"),
                palette_up,
                "after {keys:?} the palette is not {}:\n{frame}",
                if palette_up { "open" } else { "closed" }
            );
            let now = rows_of(&pty, VERSION, at);
            assert_eq!(
                now,
                home,
                "after {keys:?} (palette {}) the version under the wordmark moved:\n{frame}",
                if palette_up { "open" } else { "closed" }
            );
            typed_from = pty.raw().len();
        }
        quit_clearing_any_draft(&mut pty);
    }
}

mod drained_undo_and_unsaved_exit {
    //! Two lines sent mid-turn that reach the model together are taken back
    //! by one `.undo`, on screen and in the session; and a named session
    //! that is never saved leaves no resume note on the normal screen.
    use std::fs;
    use std::time::Duration;

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::tui_harness::*;

    /// A tool sleeps while two lines are typed, so both ride the request
    /// after its result. The first `.undo` takes both lines and the reply
    /// that followed them off the screen, keeps the opener, and hands the
    /// lines back in the composer; the second takes the opener back. A line
    /// sent next reaches the model with none of the undone text.
    #[test]
    fn one_undo_takes_back_two_lines_sent_in_one_drain_then_the_opener() {
        let dir = fresh_config_dir("probe-undo-drain");
        let _guard = TempDirGuard(dir.clone());
        let tool_a = dir.join("tool-a");
        let fake = FakeLlm::start(vec![
            sleep_call(&tool_a),
            Reply::Text("after-reply-d4n".to_string()),
            Reply::Text("fresh-reply-d4n".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        write_tool(&dir, "fixture_sleep.sh", SLEEP_TOOL);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(40, 100).unwrap();
        pty.read_for(Duration::from_millis(400));
        start_temporary_session(&mut pty, ".session");

        let turn_at = pty.raw().len();
        pty.send(b"opener-d4n\r").unwrap();
        wait_for_file(&mut pty, &dir.join("tool-a-started"), "the tool's start");
        pty.read_for(Duration::from_millis(300));
        pty.send(b"mid-one-d4n\r").unwrap();
        pty.read_for(Duration::from_millis(500));
        pty.send(b"mid-two-d4n\r").unwrap();
        pty.read_for(Duration::from_millis(600));
        let mut toggle = false;
        let frame = next_frame(&mut pty, &mut toggle);
        assert!(
            squeezed(&frame).contains("pending:2"),
            "the two lines were not both queued:\n{frame}"
        );
        fs::write(dir.join("tool-a-release"), b"").unwrap();
        wait_for_squeezed_after(&mut pty, "after-reply-d4n", turn_at, "the reply");
        wait_until_no_pending(&mut pty);
        assert_eq!(fake.served(), 2, "the two lines did not ride one request");

        clear_any_draft(&mut pty);
        pty.send(b".undo\r").unwrap();
        pty.read_for(Duration::from_millis(1500));
        let frame = next_frame(&mut pty, &mut toggle);
        let draft = composer_row_with_footer(&frame, "fake:fake-model");
        let flat = squeezed(&frame);
        assert!(
            draft.contains("mid-one-d4n") && draft.contains("mid-two-d4n"),
            "one undo did not hand both drained lines back: {draft:?}\n{frame}"
        );
        assert!(
            !flat.contains("after-reply-d4n")
                && flat.matches("mid-one-d4n").count() == 1
                && flat.matches("mid-two-d4n").count() == 1,
            "one undo left a drained line or its reply on screen:\n{frame}"
        );
        assert!(
            flat.contains("opener-d4n"),
            "one undo took the opener too:\n{frame}"
        );

        clear_any_draft(&mut pty);
        pty.send(b".undo\r").unwrap();
        pty.read_for(Duration::from_millis(1500));
        let frame = next_frame(&mut pty, &mut toggle);
        let draft = composer_row_with_footer(&frame, "fake:fake-model");
        assert_eq!(
            draft, "opener-d4n",
            "the second undo did not hand the opener back:\n{frame}"
        );

        clear_any_draft(&mut pty);
        let sent_at = pty.raw().len();
        pty.send(b"fresh-d4n\r").unwrap();
        wait_for_squeezed_after(&mut pty, "fresh-reply-d4n", sent_at, "the fresh reply");
        pty.read_for(Duration::from_millis(600));
        quit_declining_save(&mut pty);

        let bodies = fake.bodies();
        assert_eq!(bodies.len(), 3, "{bodies:?}");
        let last = &bodies[2];
        for undone in [
            "opener-d4n",
            "mid-one-d4n",
            "mid-two-d4n",
            "after-reply-d4n",
        ] {
            assert!(
                !last.contains(undone),
                "{undone:?} reached the model after both undos: {last}"
            );
        }
        assert!(last.contains("fresh-d4n"), "{last}");
    }

    /// `-s <name>` under `save_session: false`: a turn dirties the session,
    /// Ctrl+D asks nothing, writes no session file, and the normal screen
    /// holds no resume note naming it.
    #[test]
    fn an_unsaved_named_session_exit_prints_no_resume_note() {
        let dir = fresh_config_dir("probe-exit-unsaved");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text("reply-u7x".to_string())]);
        write_fake_llm_config(&dir, &fake);
        let config = fs::read_to_string(dir.join("config.yaml")).unwrap();
        assert!(config.contains("save_session: false"), "{config}");
        let mut pty = spawn_tui_with_args(&dir, &[], &["-s", "notes-u7x"]);
        pty.wait_for("notes-u7x", PTY_DEADLINE).unwrap();
        pty.send(b"prompt-u7x\r").unwrap();
        wait_for_squeezed(&mut pty, "reply-u7x", "the reply");
        pty.read_for(Duration::from_millis(800));
        let quit_at = pty.raw().len();
        pty.send(CTRL_D).unwrap();
        let transcript = pty.wait_for("tty-probe-done", PTY_DEADLINE).unwrap();
        assert_eq!(exit_code(&transcript), 0, "{transcript}");
        assert!(
            !since(&pty, quit_at).contains("Save session?"),
            "save_session: false still asked to save"
        );
        let printed = printed_after_the_leave(&pty);
        assert!(
            printed.trim().is_empty(),
            "an unsaved session's exit printed: {:?}",
            printed.trim()
        );
        let files: Vec<_> = walk(&dir)
            .into_iter()
            .filter(|p| {
                p.extension().is_some_and(|e| e == "yaml")
                    && p.display().to_string().contains("notes-u7x")
            })
            .collect();
        assert!(files.is_empty(), "a session file was written: {files:?}");
    }
}

mod tall_question_at_80x12 {
    //! A 60-line tool confirm on an 80x12
    //! terminal says `lines a-b of 60`, no longer tells the user to enlarge
    //! the terminal, refuses the approving keys until its last line has been
    //! on screen, and then takes `y` with the terminal no larger.
    use std::fs;
    use std::time::Duration;

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::tui_harness::*;

    /// A confirm question of exactly 60 short lines, `q7z-line-01` to
    /// `q7z-line-60`.
    fn sixty_line_tool() -> String {
        let patched = RECORDING_CONFIRM_TOOL.replace(
            "v=\"$(confirm \"Really do it? q9d-q\")\"",
            "local q i\n    q=\"q7z-line-01\"\n    for i in $(seq -w 2 60); do q+=$'\\n'\"q7z-line-$i\"; done\n    v=\"$(confirm \"$q\")\"",
        );
        assert_ne!(
            patched, RECORDING_CONFIRM_TOOL,
            "the sixty-line question never replaced the tool's confirm call"
        );
        patched
    }

    /// The `<a>-<b>` of the newest `lines a-b of 60` marker in `shown`
    /// (whitespace already squeezed out).
    fn last_window(shown: &str) -> Option<(u32, u32)> {
        let at = shown.rfind("of60")?;
        let head = &shown[..at];
        let start = head.rfind("lines")? + "lines".len();
        let (a, b) = head[start..].split_once('-')?;
        Some((a.parse().ok()?, b.parse().ok()?))
    }

    #[test]
    fn a_sixty_line_confirm_at_80x12_counts_its_lines_and_answers_once_paged_to_the_end() {
        let dir = fresh_config_dir("probe-tall-80x12");
        let _guard = TempDirGuard(dir.clone());
        let out = dir.join("confirm-answer");
        let fake = FakeLlm::start(vec![
            Reply::ToolCall {
                name: "fixture_confirm_rec".to_string(),
                arguments: format!("{{\"out\": \"{}\"}}", out.display()),
            },
            Reply::Text("probe tall done q7z".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        write_tool(&dir, "fixture_confirm_rec.sh", &sixty_line_tool());
        let mut pty = spawn_tui(&dir, &[]);

        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(12, 80).unwrap();
        pty.read_for(Duration::from_millis(500));
        let asked_at = pty.raw().len();
        pty.send(b"call the confirm tool\r").unwrap();
        wait_for_squeezed_after(&mut pty, "q7z-line-01", asked_at, "the question's head");
        wait_for_squeezed_after(&mut pty, "of60", asked_at, "a `lines a-b of 60` marker");
        pty.read_for(Duration::from_millis(500));
        let opened = squeezed(&since(&pty, asked_at));
        let (a, b) = last_window(&opened)
            .unwrap_or_else(|| panic!("no `lines a-b of 60` marker:\n{opened}"));
        assert_eq!(
            a, 1,
            "the question did not open at its first line:\n{opened}"
        );
        assert!(
            b < 60,
            "an 80x12 screen claimed to show all 60 lines:\n{opened}"
        );
        assert!(
            !opened.contains("enlargetheterminal"),
            "the modal still tells the user to enlarge the terminal:\n{opened}"
        );

        for key in [b"y", b"a"] {
            pty.read_for(HOTKEY_GAP);
            pty.send(key).unwrap();
            pty.read_for(Duration::from_secs(1));
            assert!(
                !out.exists(),
                "`{}` answered before the end was read (recorded {:?})",
                key[0] as char,
                fs::read_to_string(&out).unwrap_or_default()
            );
        }
        assert_eq!(
            fake.served(),
            1,
            "the turn moved on with the question unread"
        );

        let paged_at = pty.raw().len();
        let mut presses = 0;
        // Ctrl+L after each press: an incremental frame rewrites only the
        // marker's changed cells, so the marker is read off a full repaint.
        let mut repaint_at = paged_at;
        while last_window(&squeezed(&since(&pty, repaint_at))).map(|w| w.1) != Some(60) {
            assert!(
                presses < 70,
                "seventy PgDn presses never reached line 60:\n{}",
                since(&pty, repaint_at)
            );
            pty.send(b"\x1b[6~").unwrap();
            pty.read_for(Duration::from_millis(300));
            repaint_at = pty.raw().len();
            pty.send(b"\x0c").unwrap();
            pty.read_for(Duration::from_millis(400));
            presses += 1;
        }
        let at_end = squeezed(&since(&pty, paged_at));
        assert!(
            at_end.contains("q7z-line-60"),
            "line 60 never painted:\n{at_end}"
        );
        wait_for_squeezed_after(&mut pty, "y=yes", paged_at, "the full hint at the end");
        pty.read_for(HOTKEY_GAP);
        pty.send(b"y").unwrap();
        wait_for_file(&mut pty, &out, "the tool's answer once read");
        wait_for_squeezed(&mut pty, "probe tall done q7z", "the reply after the tool");
        assert_eq!(fs::read_to_string(&out).unwrap().trim(), "1");
        quit_and_check(&mut pty);
    }
}

mod chart_hint_shape {
    //! The chart hint is ONE short line (under ~220 chars)
    //! naming the chart types and key fields, added to the system prompt
    //! exactly once per request: also on the second request of a turn that
    //! ran a tool, and next to a role's own prompt, which it must not
    //! replace.
    use std::fs;

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::tui_harness::*;

    const CONFIG: &str = "ui: tui\ntui_chart_hint: true\n";
    const BUDGET: usize = 220;

    const ECHO_TOOL: &str = "#!/usr/bin/env bash\n\
        # @describe Echo a fixed line.\n\
        # @env LLM_OUTPUT=/dev/stdout The output path\n\
        main() {\n\
        \x20   echo \"probe echo out w4k\" >> \"$LLM_OUTPUT\"\n\
        }\n";

    /// Every message of a request as (role, content text).
    fn role_texts(body: &str) -> Vec<(String, String)> {
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let content = match &m["content"] {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                (m["role"].as_str().unwrap_or("").to_string(), content)
            })
            .collect()
    }

    /// The one hint line of a request: asserts it is present once, only in
    /// the system message, and hands it back.
    fn the_hint(body: &str) -> String {
        let lines: Vec<(String, String)> = role_texts(body)
            .into_iter()
            .flat_map(|(role, text)| {
                text.lines()
                    .filter(|l| l.contains("```chart"))
                    .map(|l| (role.clone(), l.to_string()))
                    .collect::<Vec<_>>()
            })
            .collect();
        assert_eq!(
            lines.len(),
            1,
            "expected one hint line per request:\n{body}"
        );
        assert_eq!(
            lines[0].0, "system",
            "the hint is not in the system prompt:\n{body}"
        );
        lines[0].1.clone()
    }

    #[test]
    fn the_hint_is_one_short_system_line_once_per_request_across_a_tool_turn() {
        let dir = fresh_config_dir("probe-hint-tool-turn");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![
            Reply::ToolCall {
                name: "fixture_echo".to_string(),
                arguments: "{}".to_string(),
            },
            Reply::Text("probe tool turn done w4k".to_string()),
            Reply::Text("probe second turn w4k".to_string()),
        ]);
        write_fake_llm_config_with(&dir, &fake, CONFIG);
        write_tool(&dir, "fixture_echo.sh", ECHO_TOOL);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        fake_exchange(
            &mut pty,
            "call the echo tool w4k",
            "probe tool turn done w4k",
        );
        fake_exchange(&mut pty, "again w4k", "probe second turn w4k");
        quit_and_check(&mut pty);

        let bodies = fake.bodies();
        assert_eq!(bodies.len(), 3, "{bodies:#?}");
        assert!(bodies[1].contains("probe echo out w4k"), "{}", bodies[1]);
        let hints: Vec<String> = bodies.iter().map(|b| the_hint(b)).collect();
        assert!(hints.iter().all(|h| h == &hints[0]), "{hints:#?}");
        let hint = &hints[0];
        assert!(
            hint.chars().count() <= BUDGET,
            "the hint is {} chars, over {BUDGET}: {hint}",
            hint.chars().count()
        );
        for word in [
            "line",
            "scatter",
            "bar",
            "sparkline",
            "series",
            "bars",
            "title",
        ] {
            assert!(
                hint.contains(word),
                "the hint does not name `{word}`: {hint}"
            );
        }
    }

    #[test]
    fn a_roles_prompt_is_kept_and_gets_the_hint_once() {
        let dir = fresh_config_dir("probe-hint-role");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text("probe role reply r9h".to_string())]);
        write_fake_llm_config_with(&dir, &fake, CONFIG);
        let roles = dir.join("roles");
        fs::create_dir_all(&roles).unwrap();
        fs::write(roles.join("charty.md"), "You are the charty role r9h.\n").unwrap();
        let mut pty = spawn_tui_with_args(&dir, &[], &["-r", "charty"]);
        pty.wait_for("charty", PTY_DEADLINE).unwrap();
        pty.read_for(std::time::Duration::from_millis(800));
        fake_exchange(&mut pty, "hello role r9h", "probe role reply r9h");
        quit_and_check(&mut pty);

        let bodies = fake.bodies();
        assert_eq!(bodies.len(), 1, "{bodies:#?}");
        the_hint(&bodies[0]);
        let system: Vec<String> = role_texts(&bodies[0])
            .into_iter()
            .filter(|(role, _)| role == "system")
            .map(|(_, text)| text)
            .collect();
        assert_eq!(system.len(), 1, "expected one system message: {system:#?}");
        assert!(
            system[0].contains("You are the charty role r9h."),
            "the role's own prompt was lost: {system:#?}"
        );
    }
}

mod prompt_look_math_and_placeholders {
    //! The real binary on a pty, read back through a small screen model
    //! built from the paint stream: a user's line leads with a bar and sits
    //! on a full-width tint (a `> ` and no colour under `NO_COLOR`), in the
    //! main view and the transcript view; inline math in a reply is written
    //! out on one line in Unicode while prices stay text; a hand-typed
    //! `[Image #9]` with no pasted image is not coloured.
    use std::time::Duration;

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const BAR: char = '\u{258E}';

    #[derive(Clone, Debug, Default, PartialEq)]
    struct Cell {
        ch: char,
        fg: Option<String>,
        bg: Option<String>,
        dim: bool,
    }

    /// A screen of `rows` x `cols` cells rebuilt from raw paint bytes:
    /// cursor moves (`CSI r;c H`), SGR colours and DIM, a clear
    /// (`CSI 2J`), and printed characters. Anything else is stepped over.
    fn screen(raw: &[u8], rows: usize, cols: usize) -> Vec<Vec<Cell>> {
        let blank = Cell {
            ch: ' ',
            ..Cell::default()
        };
        let mut grid = vec![vec![blank.clone(); cols]; rows];
        let text = String::from_utf8_lossy(raw);
        let chars: Vec<char> = text.chars().collect();
        let (mut r, mut c) = (0usize, 0usize);
        let mut pen = Cell::default();
        let mut i = 0;
        while i < chars.len() {
            let ch = chars[i];
            if ch == '\x1b' {
                match chars.get(i + 1) {
                    Some('[') => {
                        let mut j = i + 2;
                        while j < chars.len() && !('\x40'..='\x7e').contains(&chars[j]) {
                            j += 1;
                        }
                        let params: String = chars[i + 2..j.min(chars.len())].iter().collect();
                        match chars.get(j) {
                            Some('H') => {
                                let mut it = params.split(';');
                                r = it.next().and_then(|p| p.parse().ok()).unwrap_or(1usize) - 1;
                                c = it.next().and_then(|p| p.parse().ok()).unwrap_or(1usize) - 1;
                            }
                            Some('J') if params == "2" => {
                                grid = vec![vec![blank.clone(); cols]; rows];
                            }
                            Some('m') => apply_sgr(&mut pen, &params),
                            _ => {}
                        }
                        i = j + 1;
                    }
                    Some(']') => {
                        let mut j = i + 2;
                        while j < chars.len() && chars[j] != '\x07' && chars[j] != '\x1b' {
                            j += 1;
                        }
                        i = if chars.get(j) == Some(&'\x1b') {
                            j + 2
                        } else {
                            j + 1
                        };
                    }
                    _ => i += 2,
                }
                continue;
            }
            match ch {
                '\r' => c = 0,
                '\n' => r += 1,
                ch if ch < ' ' => {}
                ch => {
                    if r < rows && c < cols {
                        grid[r][c] = Cell { ch, ..pen.clone() };
                    }
                    c += 1;
                }
            }
            i += 1;
        }
        grid
    }

    fn apply_sgr(pen: &mut Cell, params: &str) {
        let p: Vec<u16> = if params.is_empty() {
            vec![0]
        } else {
            params
                .split([';', ':'])
                .map(|x| x.parse().unwrap_or(0))
                .collect()
        };
        let mut i = 0;
        while i < p.len() {
            match p[i] {
                0 => *pen = Cell::default(),
                2 => pen.dim = true,
                22 => pen.dim = false,
                n @ (38 | 48) => {
                    let (len, value) = match p.get(i + 1) {
                        Some(5) => (3, format!("5;{}", p.get(i + 2).copied().unwrap_or(0))),
                        Some(2) => (5, format!("{:?}", p.get(i + 2..i + 5))),
                        _ => (1, String::new()),
                    };
                    if n == 38 {
                        pen.fg = Some(value);
                    } else {
                        pen.bg = Some(value);
                    }
                    i += len;
                    continue;
                }
                39 => pen.fg = None,
                49 => pen.bg = None,
                n @ (30..=37 | 90..=97) => pen.fg = Some(n.to_string()),
                n @ (40..=47 | 100..=107) => pen.bg = Some(n.to_string()),
                _ => {}
            }
            i += 1;
        }
    }

    fn row_text(row: &[Cell]) -> String {
        row.iter().map(|c| c.ch).collect::<String>()
    }

    fn dump(grid: &[Vec<Cell>]) -> String {
        grid.iter().map(|r| row_text(r) + "\n").collect()
    }

    /// The screen after a full repaint at `rows` x `cols` showing every
    /// marker.
    fn frame(pty: &mut Pty, rows: u16, cols: u16, markers: &[&str]) -> Vec<Vec<Cell>> {
        let at = repaint_showing(pty, rows, cols, markers);
        screen(&pty.raw()[at..], rows as usize, cols as usize)
    }

    fn rows_starting(grid: &[Vec<Cell>], lead: &str) -> Vec<usize> {
        grid.iter()
            .enumerate()
            .filter(|(_, r)| row_text(r).starts_with(lead))
            .map(|(y, _)| y)
            .collect()
    }

    const PROMPT: &str = "probe-tint-q4w the line I typed wraps once it is past forty columns";
    const PAGER_HEADER: &str = "Thread: root thread";

    /// Each row of the sent line leads with the bar in a colour, the whole
    /// row (every column) sits on one tint, the text is not dimmed, and the
    /// reply's row is not on that tint. Returns the tint.
    fn assert_prompt_look(grid: &[Vec<Cell>], cols: usize, rows_expected: usize) -> String {
        let shown = dump(grid);
        let first = rows_starting(grid, &format!("{BAR} probe-tint-q4w"));
        assert_eq!(first.len(), 1, "no single bar-led prompt row:\n{shown}");
        let first = first[0];
        let rows: Vec<usize> = (first..grid.len())
            .take_while(|&y| grid[y][0].ch == BAR)
            .collect();
        assert_eq!(rows.len(), rows_expected, "prompt rows:\n{shown}");
        let tint = grid[first][0].bg.clone();
        assert!(tint.is_some(), "the bar row has no background:\n{shown}");
        for &y in &rows {
            assert!(
                grid[y][0].fg.is_some(),
                "row {y}: the bar has no colour:\n{shown}"
            );
            for (x, cell) in grid[y].iter().enumerate().take(cols) {
                assert_eq!(
                    cell.bg, tint,
                    "({x}, {y}) {:?} is off the tint:\n{shown}",
                    cell.ch
                );
            }
            assert!(
                !grid[y][2].dim,
                "row {y}: the prompt text is dimmed:\n{shown}"
            );
        }
        let reply = rows_starting(grid, "probe-reply-q4w");
        assert_eq!(reply.len(), 1, "the reply row:\n{shown}");
        assert_ne!(
            grid[reply[0]][0].bg, tint,
            "the reply sits on the tint:\n{shown}"
        );
        tint.unwrap()
    }

    fn exchange(no_color: bool) -> (Pty, FakeLlm, TempDirGuard) {
        let dir = fresh_config_dir(if no_color {
            "probe-look-nc"
        } else {
            "probe-look"
        });
        let guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text("probe-reply-q4w".to_string())]);
        write_fake_llm_config(&dir, &fake);
        let env: &[(&str, &str)] = if no_color { &[("NO_COLOR", "1")] } else { &[] };
        let mut pty = spawn_tui(&dir, env);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        fake_exchange(&mut pty, PROMPT, "probe-reply-q4w");
        (pty, fake, guard)
    }

    #[test]
    fn a_sent_line_has_a_bar_and_a_full_width_tint_at_80_and_40_and_in_the_transcript_view() {
        let (mut pty, _fake, _guard) = exchange(false);
        let wide = frame(&mut pty, 24, 80, &["probe-reply-q4w"]);
        let tint = assert_prompt_look(&wide, 80, 1);
        let narrow = frame(&mut pty, 20, 40, &["probe-reply-q4w"]);
        assert_eq!(
            assert_prompt_look(&narrow, 40, 2),
            tint,
            "the tint changed with the width"
        );

        pty.read_for(Duration::from_millis(300));
        pty.send(b"\x14").unwrap();
        pty.read_for(Duration::from_millis(800));
        let paged = frame(&mut pty, 24, 80, &["probe-reply-q4w", PAGER_HEADER]);
        assert!(
            dump(&paged).contains(PAGER_HEADER),
            "Ctrl+T did not open the transcript view:\n{}",
            dump(&paged)
        );
        assert_eq!(
            assert_prompt_look(&paged, 80, 1),
            tint,
            "the transcript view draws the line on another tint"
        );
        pty.send(b"q").unwrap();
        pty.read_for(Duration::from_millis(500));
        let back = dump(&frame(&mut pty, 24, 80, &["probe-reply-q4w"]));
        assert!(
            !back.contains(PAGER_HEADER),
            "q left the transcript view up:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    #[test]
    fn under_no_color_a_sent_line_leads_with_an_ascii_gutter_and_no_colour() {
        let (mut pty, _fake, _guard) = exchange(true);
        for (rows, cols, expected) in [(24u16, 80u16, 1usize), (20, 40, 2)] {
            let grid = frame(&mut pty, rows, cols, &["probe-reply-q4w"]);
            let shown = dump(&grid);
            assert!(
                !shown.contains(BAR),
                "the bar is drawn under NO_COLOR:\n{shown}"
            );
            let first = rows_starting(&grid, "> probe-tint-q4w");
            assert_eq!(first.len(), 1, "no `> ` prompt row:\n{shown}");
            for (y, row) in grid.iter().enumerate().skip(first[0]).take(expected) {
                assert!(row_text(row).starts_with("> "), "row {y}:\n{shown}");
                for (x, cell) in row.iter().enumerate() {
                    assert_eq!(
                        (cell.fg.as_deref(), cell.bg.as_deref()),
                        (None, None),
                        "({x}, {y}) is coloured under NO_COLOR:\n{shown}"
                    );
                }
            }
        }
        quit_and_check(&mut pty);
    }

    const MATH_REPLY: &str = "m7q mass $E=mc^2$, half $\\frac{a+b}{2}$, $\\alpha_i \\le \\beta$, \
                              root $\\sqrt{2}$ and $\\foo{x}$ end.\n\n\
                              m7q it costs $5 and $10 at $HOME and `$y^2$` today.";

    #[test]
    fn inline_math_in_a_reply_is_written_out_in_unicode_and_prices_stay_text() {
        let dir = fresh_config_dir("probe-inline-math");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text(MATH_REPLY.to_string())]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        fake_exchange(&mut pty, "show math m7q", "today");
        let grid = frame(&mut pty, 30, 100, &["end.", "today."]);
        let shown = dump(&grid);
        let flat = squeezed(&shown);
        for (want, what) in [
            ("massE=mc\u{b2},", "x^2 as a superscript"),
            ("half(a+b)/2,", "a compound fraction with parentheses"),
            (
                "\u{3b1}\u{1d62}\u{2264}\u{3b2},",
                "Greek, a subscript and \\le",
            ),
            ("root\u{221a}2", "a square root"),
            ("$\\foo{x}$end.", "an unknown command kept as source"),
            (
                "itcosts$5and$10at$HOMEand$y^2$today.",
                "prices, a shell variable and a code span left as text",
            ),
        ] {
            assert!(flat.contains(want), "{what}: {want:?} not shown:\n{shown}");
        }

        pty.read_for(HOTKEY_GAP);
        pty.send(b"\x1bu").unwrap();
        pty.read_for(Duration::from_millis(800));
        let source = squeezed(&dump(&frame(&mut pty, 30, 100, &["today."])));
        assert!(
            source.contains("$E=mc^2$") && source.contains("$\\frac{a+b}{2}$"),
            "Alt+U did not show the source:\n{source}"
        );
        quit_and_check(&mut pty);
    }

    #[test]
    fn a_typed_image_placeholder_with_no_image_stays_plain_in_composer_and_transcript() {
        let dir = fresh_config_dir("probe-fake-image");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text("probe-reply-i3k".to_string())]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.send(b"see zz [Image #9] here").unwrap();
        pty.read_for(Duration::from_millis(800));
        let check = |grid: &[Vec<Cell>], what: &str| {
            let shown = dump(grid);
            let (y, byte) = grid
                .iter()
                .enumerate()
                .find_map(|(y, r)| row_text(r).find("zz [Image #9]").map(|x| (y, x)))
                .unwrap_or_else(|| panic!("{what}: no typed placeholder:\n{shown}"));
            let x = row_text(&grid[y])[..byte].chars().count();
            let typed = &grid[y][x];
            let bracket = &grid[y][x + 3];
            assert_eq!(bracket.ch, '[', "{shown}");
            assert_eq!(
                (bracket.fg.clone(), bracket.bg.clone()),
                (typed.fg.clone(), typed.bg.clone()),
                "{what}: a typed `[Image #9]` with no image is coloured unlike the text before it:\n{shown}"
            );
            y
        };
        check(&frame(&mut pty, 24, 80, &["[Image #9]"]), "composer");
        let at = pty.raw().len();
        pty.send(b"\r").unwrap();
        wait_for_squeezed_after(&mut pty, "probe-reply-i3k", at, "the reply");
        pty.read_for(Duration::from_millis(1200));
        let sent = frame(&mut pty, 24, 80, &["probe-reply-i3k"]);
        let y = check(&sent, "transcript");
        assert_eq!(sent[y][0].ch, BAR, "{}", dump(&sent));
        quit_and_check(&mut pty);
    }

    /// Restored history takes the prompt look too: a session entered with
    /// `.session <name>` draws each saved user line with a coloured bar on
    /// a full-width tint at normal brightness, and its replies off it.
    #[test]
    fn restored_history_draws_saved_user_lines_with_the_bar_and_tint() {
        let dir = fresh_config_dir("probe-look-restored");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text("unused-r2t".to_string())]);
        write_fake_llm_config(&dir, &fake);
        let sessions = dir.join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(
            sessions.join("kept-r2t.yaml"),
            "model: fake:fake-model\nmessages:\n\
             - role: user\n  content: 'asked-0-r2t'\n\
             - role: assistant\n  content: 'replied-0-r2t'\n\
             - role: user\n  content: 'asked-1-r2t'\n\
             - role: assistant\n  content: 'replied-1-r2t'\n",
        )
        .unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.read_for(HOTKEY_GAP);
        let at = pty.raw().len();
        pty.send(b".session kept-r2t\r").unwrap();
        wait_for_squeezed_after(&mut pty, "replied-1-r2t", at, "the restored history");
        pty.read_for(Duration::from_millis(800));
        let grid = frame(&mut pty, 24, 80, &["replied-1-r2t"]);
        let shown = dump(&grid);
        let mut tints = Vec::new();
        for n in 0..2 {
            let rows = rows_starting(&grid, &format!("{BAR} asked-{n}-r2t"));
            assert_eq!(rows.len(), 1, "saved line {n} has no bar:\n{shown}");
            let y = rows[0];
            let tint = grid[y][0].bg.clone();
            assert!(tint.is_some(), "saved line {n} has no tint:\n{shown}");
            assert!(
                grid[y][0].fg.is_some(),
                "saved line {n}: bar uncoloured:\n{shown}"
            );
            assert!(!grid[y][2].dim, "saved line {n} is dimmed:\n{shown}");
            for (x, cell) in grid[y].iter().enumerate() {
                assert_eq!(cell.bg, tint, "({x}, {y}) off the tint:\n{shown}");
            }
            let reply = rows_starting(&grid, &format!("replied-{n}-r2t"));
            assert_eq!(reply.len(), 1, "{shown}");
            assert_ne!(
                grid[reply[0]][0].bg, tint,
                "reply {n} on the tint:\n{shown}"
            );
            tints.push(tint);
        }
        assert_eq!(tints[0], tints[1], "the two saved lines differ:\n{shown}");
        quit_and_check(&mut pty);
    }

    const MATH_EDGES: &str = "k8v sum \\(\\sum_{i=1}^n x_i\\) euler $e^{i\\pi}+1=0$ \
                              pow $x^{q+1}$ lim $n \\to \\infty$ txt $\\text{max}(a,b) \\times 2$ \
                              bold $\\mathbf{v} \\cdot \\mathrm{d}$ ne $a \\neq b \\pm c$ fin.\n\n\
                              k8v path $PATH/bin and \\$x^2\\$ stays.\n\n\
                              $$\n\\frac{xy}{z}\n$$\n\n\
                              k8v done.";

    /// The spec's further inline cases on a real terminal: `\(..\)`
    /// delimiters, a sum with limits, a power with no superscript form
    /// written as `^(..)`, symbols, `\text`/`\mathbf`/`\mathrm` as plain
    /// content; `$PATH` and escaped dollars stay text; display math is
    /// still laid out over several rows.
    #[test]
    fn inline_math_edge_cases_and_display_math_keep_their_spec_shapes() {
        let dir = fresh_config_dir("probe-inline-math-edges");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text(MATH_EDGES.to_string())]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        fake_exchange(&mut pty, "math edges k8v", "done.");
        let grid = frame(&mut pty, 40, 120, &["fin.", "done."]);
        let shown = dump(&grid);
        let flat = squeezed(&shown);
        for (want, what) in [
            (
                "sum\u{2211}\u{1d62}\u{208c}\u{2081}\u{207f}x\u{1d62}euler",
                "\\sum_{i=1}^n x_i in \\(..\\)",
            ),
            ("e^(i\u{3c0})+1=0", "e^{i\\pi} with no superscript pi"),
            ("powx^(q+1)lim", "x^{q+1} readable fallback"),
            ("n\u{2192}\u{221e}", "\\to and \\infty"),
            ("max(a,b)\u{d7}2", "\\text and \\times"),
            ("a\u{2260}b\u{b1}c", "\\neq and \\pm"),
            ("path$PATH/binand", "a shell variable"),
        ] {
            assert!(flat.contains(want), "{what}: {want:?} not shown:\n{shown}");
        }
        assert!(
            flat.contains("boldv\u{22c5}dne") || flat.contains("boldv\u{b7}dne"),
            "\\mathbf, \\cdot and \\mathrm not written out:\n{shown}"
        );
        let escaped = shown
            .lines()
            .find(|l| l.contains("stays."))
            .unwrap_or_else(|| panic!("no escaped-dollar line:\n{shown}"));
        assert!(
            escaped.contains("x^2") && !escaped.contains('\u{b2}'),
            "escaped dollars were read as math: {escaped}"
        );
        assert!(
            !flat.contains("$$") && !flat.contains("xy/z"),
            "display math was not laid out by the multi-row backend:\n{shown}"
        );
        let xy = grid
            .iter()
            .position(|r| row_text(r).trim() == "xy")
            .unwrap_or_else(|| panic!("no numerator row:\n{shown}"));
        assert!(
            grid.iter()
                .skip(xy + 1)
                .take(2)
                .any(|r| row_text(r).trim() == "z"),
            "the denominator is not below the numerator:\n{shown}"
        );
        quit_and_check(&mut pty);
    }

    /// A line typed during a turn is held faded above the composer (no
    /// bar, the theme's faded colour); once the turn ends and it
    /// is sent, it is drawn like any other sent line: a coloured bar on a
    /// full-width tint, its text no longer in the faded colour.
    #[test]
    fn a_queued_line_stays_faded_until_sent_then_takes_the_prompt_look() {
        use super::common::fake_llm::Chunk;
        let dir = fresh_config_dir("probe-look-queued");
        let _guard = TempDirGuard(dir.clone());
        let gate = dir.join("release-first-z6n");
        let fake = FakeLlm::start(vec![
            Reply::Streamed(vec![
                Chunk::Text("first-part-z6n ".to_string()),
                Chunk::WaitFor(gate.clone()),
                Chunk::Text("first-done-z6n".to_string()),
            ]),
            Reply::Text("second-reply-z6n".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let at = pty.raw().len();
        pty.send(b"opening-z6n\r").unwrap();
        wait_for_squeezed_after(&mut pty, "first-part-z6n", at, "the held first reply");
        let at = pty.raw().len();
        pty.send(b"queued-line-z6n\r").unwrap();
        wait_for_squeezed_after(&mut pty, "pending:", at, "the queued line");
        pty.read_for(Duration::from_millis(600));

        let held = frame(&mut pty, 24, 80, &["queued-line-z6n", "pending:"]);
        let shown = dump(&held);
        let y = held
            .iter()
            .position(|r| row_text(r).contains("queued-line-z6n"))
            .unwrap_or_else(|| panic!("the queued line is not shown:\n{shown}"));
        let x = row_text(&held[y]).find("queued-line-z6n").unwrap();
        let x = row_text(&held[y])[..x].chars().count();
        assert!(
            !row_text(&held[y]).contains(BAR),
            "the held line already has the bar:\n{shown}"
        );
        let faded = held[y][x].fg.clone();
        assert!(
            faded.is_some() || held[y][x].dim,
            "the held line is not faded:\n{shown}"
        );
        for (i, cell) in held[y][x..x + "queued-line-z6n".len()].iter().enumerate() {
            assert_eq!(
                (cell.fg.clone(), cell.dim),
                (faded.clone(), held[y][x].dim),
                "held char {i}:\n{shown}"
            );
        }

        let at = pty.raw().len();
        std::fs::write(&gate, b"go").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "second-reply-z6n",
            at,
            "the reply to the queued line",
        );
        pty.read_for(Duration::from_millis(1000));
        let sent = frame(&mut pty, 24, 80, &["second-reply-z6n"]);
        let shown = dump(&sent);
        let mut tints = Vec::new();
        for lead in ["opening-z6n", "queued-line-z6n"] {
            let rows = rows_starting(&sent, &format!("{BAR} {lead}"));
            assert_eq!(rows.len(), 1, "{lead}: no single bar-led row:\n{shown}");
            let y = rows[0];
            assert!(sent[y][0].fg.is_some(), "{lead}: bar uncoloured:\n{shown}");
            let tint = sent[y][0].bg.clone();
            assert!(tint.is_some(), "{lead}: no tint:\n{shown}");
            for (x, cell) in sent[y].iter().enumerate() {
                assert_eq!(cell.bg, tint, "{lead}: ({x}, {y}) off the tint:\n{shown}");
            }
            for (i, cell) in sent[y][2..2 + lead.len()].iter().enumerate() {
                assert!(
                    !cell.dim && (faded.is_none() || cell.fg != faded),
                    "{lead}: char {i} still faded once sent:\n{shown}"
                );
            }
            tints.push(tint);
        }
        assert_eq!(
            tints[0], tints[1],
            "the sent queued line is on another tint:\n{shown}"
        );
        let pending_left = sent.iter().any(|r| row_text(r).contains("pending:"));
        assert!(!pending_left, "the line is still held:\n{shown}");
        quit_and_check(&mut pty);
    }
}

mod first_run_command_prefix {
    //! The first-run wizard on a real terminal asks which command prefix
    //! to use, in the REPL and the full-screen UI paths, and writes the
    //! answer as the active `command_prefix:` value with the template's
    //! comment kept in its column.
    use std::fs;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const TEMPLATE: &str = include_str!("../assets/config-template.yaml");

    /// The sandbox wizard's questions before the command-prefix pick, in
    /// order, for the first (default) provider: the labels in
    /// src/config/mod.rs and src/client/common.rs.
    const QUESTIONS: [&str; 4] = [
        "create a new one?",
        "API Provider (required):",
        "Use OAuth authentication instead?",
        "Default Model (required):",
    ];

    /// Answers the sandbox flavour of the wizard (no vault step) with each
    /// prompt's default until the command-prefix pick, then presses Down
    /// `downs` times and Enter, and returns the written config.yaml.
    fn run_wizard(mut pty: Pty, dir: &Path, downs: usize) -> String {
        let mut from = 0;
        for question in QUESTIONS {
            pty.wait_for_after(question, from, PTY_DEADLINE)
                .unwrap_or_else(|e| panic!("never asked {question:?} ({e}):\n{}", since(&pty, 0)));
            pty.read_for(Duration::from_millis(300));
            from = pty.raw().len();
            pty.send(b"\r").unwrap();
        }
        pty.wait_for_after("Command prefix:", from, PTY_DEADLINE)
            .unwrap_or_else(|e| {
                panic!(
                    "never asked for the command prefix ({e}):\n{}",
                    since(&pty, 0)
                )
            });
        pty.read_for(Duration::from_millis(500));
        let asked = since(&pty, from);
        for label in [". (the default", "/ (/info)", "both"] {
            assert!(
                asked.contains(label),
                "choice {label:?} not offered:\n{asked}"
            );
        }
        assert!(
            !asked.contains("Command prefix: . (the default"),
            "the command prefix was answered before the pick:\n{asked}"
        );
        for _ in 0..downs {
            pty.send(b"\x1b[B").unwrap();
            pty.read_for(Duration::from_millis(300));
        }
        pty.send(b"\r").unwrap();
        let config = dir.join("config.yaml");
        let deadline = Instant::now() + PTY_DEADLINE;
        loop {
            let written = fs::read_to_string(&config).unwrap_or_default();
            if written.lines().any(|l| l.starts_with("command_prefix:")) {
                drop(pty);
                return written;
            }
            assert!(
                Instant::now() < deadline,
                "no config with a `command_prefix:` line written:\n{}",
                since(&pty, 0)
            );
            pty.read_for(Duration::from_millis(200));
        }
    }

    fn assert_prefix_line(written: &str, value: &str) {
        let template = TEMPLATE
            .lines()
            .find(|l| l.starts_with("command_prefix: "))
            .unwrap();
        let column = template.find('#').unwrap();
        let lines: Vec<&str> = written
            .lines()
            .filter(|l| {
                l.trim_start()
                    .trim_start_matches('#')
                    .trim_start()
                    .starts_with("command_prefix:")
            })
            .collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        let line = lines[0];
        assert!(
            line.starts_with(&format!("command_prefix: {value} ")),
            "{line}"
        );
        assert_eq!(line.find('#'), Some(column), "comment column moved: {line}");
        assert_eq!(&line[column..], &template[column..]);
    }

    #[test]
    fn the_repl_first_run_writes_slash_when_slash_is_picked() {
        let dir = fresh_config_dir("probe-prefix-repl");
        let _guard = TempDirGuard(dir.clone());
        let pty = spawn_repl_under(&dir, &[("IS_SANDBOX", "1")], WAIT_WRAPPER, "/dev/tty");
        assert_prefix_line(&run_wizard(pty, &dir, 1), "slash");
    }

    #[test]
    fn the_tui_first_run_writes_both_when_both_is_picked() {
        let dir = fresh_config_dir("probe-prefix-tui");
        let _guard = TempDirGuard(dir.clone());
        let pty = spawn_tui_under(&dir, &[("IS_SANDBOX", "1")], WAIT_WRAPPER, "/dev/tty");
        assert_prefix_line(&run_wizard(pty, &dir, 2), "both");
    }

    #[test]
    fn enter_on_the_prefix_pick_keeps_dot() {
        let dir = fresh_config_dir("probe-prefix-dot");
        let _guard = TempDirGuard(dir.clone());
        let pty = spawn_repl_under(&dir, &[("IS_SANDBOX", "1")], WAIT_WRAPPER, "/dev/tty");
        assert_prefix_line(&run_wizard(pty, &dir, 0), "dot");
    }

    /// With no terminal, a first run asks nothing (no command-prefix
    /// question either) and writes no config, in both wizard flavours.
    #[test]
    fn a_first_run_with_no_terminal_never_asks_for_the_prefix() {
        for (scenario, env) in [
            ("probe-prefix-ttyless", &[][..]),
            ("probe-prefix-ttyless-sbx", &[("IS_SANDBOX", "1")][..]),
        ] {
            let dir = fresh_config_dir(scenario);
            let _guard = TempDirGuard(dir.clone());
            let (ok, out) =
                run_ttyless_with_env(built_binary(), &dir, &[], env, "a tty-less first run");
            assert!(!ok, "{scenario}: the tty-less first run exited 0:\n{out}");
            assert!(!out.contains("Command prefix"), "{scenario}: asked:\n{out}");
            assert!(
                !dir.join("config.yaml").exists(),
                "{scenario}: a config was written:\n{out}"
            );
        }
    }
}

mod popup_leader {
    //! The Alt+O leader as a first-time user meets it: Alt+O arms it and
    //! the status row lists the pop-up letters, a letter opens that
    //! pop-up, Alt+O twice reopens the last one, Esc disarms with nothing
    //! else changed, and Alt+O never types into the composer.
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    /// The leader row at full width, whitespace squeezed out.
    const LEADER_ROW: &str =
        "aagentsssessionsomodelsrrolesgRAGsttoolskskillsmMCPvvaultcclientsemeshAlt+OlastEsc";
    const IDLE_ROW: &str =
        "?=keysAlt+T=tasksAlt+S=threadsAlt+R=runsAlt+X=todoAlt+M=meshAlt+O=manage";
    const EMPTY_COMPOSER: &str = "Typeapromptora.command";
    /// The title of the MCP pop-up that Alt+O `m` opens.
    const MCP_POPUP: &str = "MCPservers";

    fn boot(scenario: &str) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "");
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    /// The squeezed frame at `rows` x `cols` once `shows` holds (or the
    /// deadline lapses).
    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    /// Alt+O at 120 columns lists every letter with its name, `Alt+O
    /// last` and `Esc` in place of the idle chords; Esc puts the idle row
    /// back and opens nothing.
    #[test]
    fn alt_o_lists_the_letters_and_esc_disarms_with_nothing_opened() {
        let (mut pty, _guard) = boot("probe-leader-row");
        let idle = frame(&mut pty, 36, 120, |f| f.contains(IDLE_ROW));
        assert!(idle.contains(IDLE_ROW), "no idle row:\n{idle}");

        key(&mut pty, ALT_O);
        let armed = frame(&mut pty, 36, 120, |f| f.contains(LEADER_ROW));
        assert!(
            armed.contains(LEADER_ROW) && !armed.contains("Alt+T=tasks"),
            "Alt+O did not swap the idle row for the leader row:\n{armed}"
        );

        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| f.contains(IDLE_ROW));
        assert!(
            back.contains(IDLE_ROW) && back.contains(EMPTY_COMPOSER),
            "Esc did not put the idle row and the empty composer back:\n{back}"
        );
        assert!(
            !back.contains(LEADER_ROW) && !back.contains(MCP_POPUP),
            "Esc after Alt+O left the leader armed or opened a pop-up:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// At 80 columns the armed row keeps every letter and both chords
    /// whole; no entry is cut mid-word.
    #[test]
    fn the_leader_row_is_whole_at_80_columns() {
        let (mut pty, _guard) = boot("probe-leader-80");
        let _ = frame(&mut pty, 24, 80, |f| f.contains("Alt+O=manage"));
        key(&mut pty, ALT_O);
        let armed = frame(&mut pty, 24, 80, |f| f.contains("Esccancel"));
        assert!(
            armed.contains("asorgtkmvceAlt+OlastEsccancel") || armed.contains(LEADER_ROW),
            "the leader row at 80 columns lost a letter or a chord:\n{armed}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// Alt+O then `m` opens a pop-up; the status row then shows that
    /// pop-up's own hint, not the idle chords it would swallow. Esc
    /// closes it, and Alt+O Alt+O opens it again.
    #[test]
    fn alt_o_m_opens_a_popup_and_alt_o_twice_reopens_it() {
        let (mut pty, _guard) = boot("probe-leader-m");
        key(&mut pty, ALT_O);
        key(&mut pty, b"m");
        let open = frame(&mut pty, 36, 120, |f| f.contains(MCP_POPUP));
        assert!(
            open.contains(MCP_POPUP),
            "Alt+O m did not open a pop-up:\n{open}"
        );
        assert!(
            open.contains("Escclose") && !open.contains("Alt+T=tasks"),
            "the status row under the pop-up is not its own hint:\n{open}"
        );
        assert!(
            !open.contains(LEADER_ROW),
            "the leader stayed armed after it opened a pop-up:\n{open}"
        );

        key(&mut pty, ESC);
        let closed = frame(&mut pty, 36, 120, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains(MCP_POPUP)
        });
        assert!(
            closed.contains(EMPTY_COMPOSER) && !closed.contains(MCP_POPUP),
            "Esc did not close the pop-up back to the composer:\n{closed}"
        );

        key(&mut pty, ALT_O);
        key(&mut pty, ALT_O);
        let again = frame(&mut pty, 36, 120, |f| f.contains(MCP_POPUP));
        assert!(
            again.contains(MCP_POPUP) && again.contains("Escclose"),
            "Alt+O Alt+O did not reopen the last pop-up:\n{again}"
        );
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }

    /// Inside a pop-up Alt+O does nothing: the pop-up stays open with its
    /// own hint, a letter after it opens no other pop-up, and one Esc is
    /// back at the empty composer.
    #[test]
    fn alt_o_inside_a_popup_does_nothing() {
        let (mut pty, _guard) = boot("probe-leader-inside");
        key(&mut pty, ALT_O);
        key(&mut pty, b"m");
        let _ = frame(&mut pty, 36, 120, |f| f.contains(MCP_POPUP));
        key(&mut pty, ALT_O);
        let after = frame(&mut pty, 36, 120, |f| f.contains(MCP_POPUP));
        assert!(
            after.contains(MCP_POPUP) && after.contains("Escclose") && !after.contains(LEADER_ROW),
            "Alt+O inside a pop-up did more than nothing:\n{after}"
        );
        key(&mut pty, b"o");
        let letter = frame(&mut pty, 36, 120, |f| f.contains(MCP_POPUP));
        assert!(
            letter.contains(MCP_POPUP) && !letter.contains(LEADER_ROW),
            "a letter after Alt+O inside a pop-up closed it or armed the leader:\n{letter}"
        );
        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains(MCP_POPUP)
        });
        assert!(
            back.contains(EMPTY_COMPOSER) && !back.contains(MCP_POPUP),
            "one Esc did not get back to the empty composer:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// A draft survives the leader: Alt+O and Esc, Alt+O and a letter
    /// that names no pop-up, and Alt+O `m` then Esc each leave the draft
    /// as typed, with no `o` or other stray character in it.
    #[test]
    fn alt_o_never_types_into_the_draft() {
        let (mut pty, _guard) = boot("probe-leader-draft");
        pty.send(b"draft h7q").unwrap();
        let typed = frame(&mut pty, 36, 120, |f| f.contains("drafth7q"));
        assert!(
            typed.contains("drafth7q"),
            "the draft is not on screen:\n{typed}"
        );

        key(&mut pty, ALT_O);
        key(&mut pty, ESC);
        let after_esc = frame(&mut pty, 36, 120, |f| f.contains("drafth7q"));
        assert!(
            after_esc.contains("drafth7q")
                && !after_esc.contains("drafth7qo")
                && !after_esc.contains("drafth7q\u{f8}")
                && !after_esc.contains(MCP_POPUP),
            "Alt+O Esc changed the draft or opened a pop-up:\n{after_esc}"
        );

        key(&mut pty, ALT_O);
        key(&mut pty, b"m");
        let _ = frame(&mut pty, 36, 120, |f| f.contains(MCP_POPUP));
        key(&mut pty, ESC);
        let after_popup = frame(&mut pty, 36, 120, |f| {
            f.contains("drafth7q") && !f.contains(MCP_POPUP)
        });
        assert!(
            after_popup.contains("drafth7q")
                && !after_popup.contains("drafth7qo")
                && !after_popup.contains("drafth7qm"),
            "a pop-up opened through the leader changed the draft:\n{after_popup}"
        );

        key(&mut pty, ALT_O);
        key(&mut pty, b"x");
        let after_other = frame(&mut pty, 36, 120, |f| !f.contains("Esccancel"));
        assert!(
            !after_other.contains("Esccancel") && !after_other.contains(MCP_POPUP),
            "a key that names no pop-up left the leader armed or opened one:\n{after_other}"
        );
        assert!(
            !after_other.contains("drafth7qo"),
            "Alt+O reached the draft:\n{after_other}"
        );
        quit_declining_save(&mut pty);
    }

    /// On a cold start, with no pop-up opened yet, Alt+O Alt+O opens
    /// nothing and leaves the app usable; `?` then lists Alt+O.
    #[test]
    fn alt_o_twice_on_a_cold_start_is_harmless_and_key_help_lists_alt_o() {
        let (mut pty, _guard) = boot("probe-leader-cold");
        key(&mut pty, ALT_O);
        key(&mut pty, ALT_O);
        let after = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        assert!(
            after.contains(EMPTY_COMPOSER) && !after.contains("Alt+Olast"),
            "Alt+O Alt+O on a cold start left the leader armed or lost the composer:\n{after}"
        );
        if after.contains(MCP_POPUP) {
            key(&mut pty, ESC);
        }
        key(&mut pty, b"?");
        let mut help = frame(&mut pty, 36, 120, |f| f.contains("Keys"));
        for _ in 0..15 {
            if help.contains("Alt+OOpenapop-up") {
                break;
            }
            key(&mut pty, b"\x1b[6~");
            let at = repaint_in_place(&mut pty);
            help = squeezed(&since(&pty, at));
        }
        assert!(
            help.contains("Alt+OOpenapop-up"),
            "the key help does not list Alt+O:\n{help}"
        );
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }
}

mod rags_popup {
    //! The RAGs pop-up as a first-time user meets it: a bare `/rag` (or
    //! Alt+O g) lists each RAG with its document count and embedding
    //! model, opening on the row that starts a temporary RAG; Enter there
    //! starts it, Enter on a named RAG makes it active and closes the
    //! pop-up; `n` opens the new-RAG form, which refuses names it cannot
    //! build and runs the build questions inside the pop-up for one it can.
    use std::fs;
    use std::path::Path;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const CTRL_S: &[u8] = b"\x13";
    const BACKSPACE: &[u8] = b"\x7f";
    const TEMP_ROW: &str = "+Startatemp";
    const FORM: &str = "NewRAG";
    /// Only the build questions list this model: no seeded RAG uses it.
    const WIZARD_ONLY_MODEL: &str = "dry-embed-c";

    /// Three embedding models; `alpha-r2g` holds two indexed files and
    /// `beta-r2g` none, both on `dry-embed-a`.
    fn seed(dir: &Path) {
        let mut models = String::new();
        for name in ["dry-embed-a", "dry-embed-b", WIZARD_ONLY_MODEL] {
            models.push_str(&format!(
                "\x20     - name: {name}\n\
                 \x20       type: embedding\n\
                 \x20       max_input_tokens: 2048\n\
                 \x20       default_chunk_size: 1000\n\
                 \x20       max_batch_size: 100\n"
            ));
        }
        write_config(
            dir,
            &format!("{models}save_session: false\ncommand_prefix: both\n"),
        );
        let rags = dir.join("rags");
        fs::create_dir_all(&rags).unwrap();
        let file = |id: usize| {
            format!(
                "  {id}:\n    hash: h{id}\n    path: /docs/r2g-{id}.md\n    documents:\n{}",
                format_args!(
                    "      - page_content: text {id}\n        metadata:\n          path: /docs/r2g-{id}.md\n"
                )
            )
        };
        fs::write(
            rags.join("alpha-r2g.yaml"),
            format!(
                "embedding_model: dryrun:dry-embed-a\nchunk_size: 1000\nchunk_overlap: 50\n\
                 top_k: 4\nnext_file_id: 2\ndocument_paths:\n  - /docs\nfiles:\n{}{}",
                file(0),
                file(1)
            ),
        )
        .unwrap();
        fs::write(
            rags.join("beta-r2g.yaml"),
            "embedding_model: dryrun:dry-embed-a\nchunk_size: 1000\nchunk_overlap: 50\n\
             top_k: 4\ndocument_paths: []\nfiles: {}\n",
        )
        .unwrap();
    }

    fn boot(scenario: &str) -> (Pty, TempDirGuard, std::path::PathBuf) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        seed(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard, dir)
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn open_with_bare_slash_rag(pty: &mut Pty) -> String {
        pty.send(b"/rag").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        frame(pty, 36, 120, |f| {
            f.contains(TEMP_ROW) && f.contains("beta-r2g")
        })
    }

    fn rag_files(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir.join("rags"))
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// A bare `/rag` opens the pop-up on the temporary-RAG row; the rows
    /// show each RAG's document count and embedding model, the footer
    /// counts the RAGs, and Enter on the highlighted first row starts a
    /// temporary RAG, whose first question lists the embedding models.
    #[test]
    fn a_bare_slash_rag_lists_rags_and_enter_starts_a_temporary_rag() {
        let (mut pty, _guard, dir) = boot("probe-rags-bare");
        let open = open_with_bare_slash_rag(&mut pty);
        assert!(
            open.contains("alpha-r2g2dryrun:dry-embed-a"),
            "alpha-r2g's row does not show 2 documents and its model:\n{open}"
        );
        assert!(
            open.contains("beta-r2g0dryrun:dry-embed-a"),
            "beta-r2g's row does not show 0 documents and its model:\n{open}"
        );
        assert!(
            open.contains("2RAGs"),
            "the footer does not count 2 RAGs:\n{open}"
        );
        assert!(
            open.contains(".rag\u{b7}Alt+Og"),
            "the title does not name `.rag · Alt+O g`:\n{open}" // debris-exempt: the dot is the title's separator
        );
        let before = pty.raw().len();
        key(&mut pty, b"\r");
        let asked = wait_for_squeezed_after(
            &mut pty,
            WIZARD_ONLY_MODEL,
            before,
            "Enter on the temporary RAG row",
        );
        assert!(
            asked.contains("dry-embed-a") && asked.contains("dry-embed-b"),
            "the temporary RAG did not ask for an embedding model:\n{asked}"
        );
        key(&mut pty, ESC);
        pty.read_for(HOTKEY_GAP);
        assert_eq!(rag_files(&dir), ["alpha-r2g.yaml", "beta-r2g.yaml"]);
        quit_and_check(&mut pty);
    }

    /// Alt+O g opens the same pop-up; Enter on a named RAG closes it and
    /// makes that RAG active, which the reopened pop-up's footer names.
    #[test]
    fn enter_on_a_named_rag_closes_the_popup_with_it_active() {
        let (mut pty, _guard, dir) = boot("probe-rags-pick");
        key(&mut pty, ALT_O);
        key(&mut pty, b"g");
        let mut seen = frame(&mut pty, 36, 120, |f| f.contains(TEMP_ROW));
        for _ in 0..4 {
            if seen.contains("beta-r2g.yaml") {
                break;
            }
            key(&mut pty, DOWN);
            seen = frame(&mut pty, 36, 120, |f| f.contains(TEMP_ROW));
        }
        assert!(
            seen.contains("beta-r2g.yaml"),
            "never reached beta-r2g:\n{seen}"
        );
        key(&mut pty, b"\r");
        let closed = frame(&mut pty, 36, 120, |f| !f.contains(TEMP_ROW));
        assert!(
            !closed.contains(TEMP_ROW),
            "Enter on a named RAG left the pop-up open:\n{closed}"
        );
        pty.read_for(HOTKEY_GAP);
        let again = open_with_bare_slash_rag(&mut pty);
        assert!(
            again.contains("'beta-r2g'active"),
            "the picked RAG is not active in the reopened pop-up:\n{again}"
        );
        key(&mut pty, ESC);
        pty.read_for(HOTKEY_GAP);
        assert_eq!(rag_files(&dir), ["alpha-r2g.yaml", "beta-r2g.yaml"]);
        quit_and_check(&mut pty);
    }

    /// `n` opens the new-RAG form; Ctrl+S with an empty name, an existing
    /// name, `temp`, a path or a name whose first word is `attach` builds
    /// nothing: the form stays, no build question is asked and nothing is
    /// written under `rags/`.
    #[test]
    fn the_new_rag_form_refuses_names_it_cannot_build() {
        let (mut pty, _guard, dir) = boot("probe-rags-bad-names");
        let _ = open_with_bare_slash_rag(&mut pty);
        key(&mut pty, b"n");
        let form = frame(&mut pty, 36, 120, |f| f.contains(FORM));
        assert!(form.contains(FORM), "`n` did not open the form:\n{form}");
        for bad in ["", "alpha-r2g", "temp", "sub/dir-r2g", "attach docs-r2g"] {
            for _ in 0..24 {
                pty.send(BACKSPACE).unwrap();
            }
            pty.read_for(HOTKEY_GAP);
            pty.send(bad.as_bytes()).unwrap();
            pty.read_for(HOTKEY_GAP);
            let at = pty.raw().len();
            key(&mut pty, CTRL_S);
            pty.read_for(HOTKEY_GAP * 3);
            let tail = squeezed(&since(&pty, at));
            let still = frame(&mut pty, 36, 120, |f| f.contains(FORM));
            assert!(
                still.contains(FORM) && !tail.contains(WIZARD_ONLY_MODEL),
                "the name {bad:?} started a build or closed the form:\n{tail}\n{still}"
            );
            assert_eq!(
                rag_files(&dir),
                ["alpha-r2g.yaml", "beta-r2g.yaml"],
                "the name {bad:?} wrote under rags/"
            );
        }
        // Esc leaves the form for the list, a second Esc closes the pop-up.
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| !f.contains(FORM));
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| !f.contains(TEMP_ROW));
        pty.read_for(HOTKEY_GAP);
        quit_and_check(&mut pty);
    }

    /// A new name in the form and Ctrl+S runs the build inside the pop-up:
    /// its first question lists the embedding models over the form, which
    /// is still shown. Esc cancels and writes nothing.
    #[test]
    fn a_new_name_runs_the_build_questions_inside_the_popup() {
        let (mut pty, _guard, dir) = boot("probe-rags-new");
        let _ = open_with_bare_slash_rag(&mut pty);
        key(&mut pty, b"n");
        let _ = frame(&mut pty, 36, 120, |f| f.contains(FORM));
        pty.send(b"gamma-r2g").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, CTRL_S);
        let asked = frame(&mut pty, 36, 120, |f| f.contains(WIZARD_ONLY_MODEL));
        assert!(
            asked.contains(WIZARD_ONLY_MODEL) && asked.contains("\u{250c}New"),
            "Ctrl+S on a new name asked no embedding model in the pop-up:\n{asked}"
        );
        for _ in 0..3 {
            key(&mut pty, ESC);
        }
        let _ = frame(&mut pty, 36, 120, |f| !f.contains(FORM));
        pty.read_for(HOTKEY_GAP);
        assert_eq!(rag_files(&dir), ["alpha-r2g.yaml", "beta-r2g.yaml"]);
        quit_and_check(&mut pty);
    }
}

mod roles_and_skills_new_edit_delete {
    //! The keys the Roles and Skills pop-ups gained, used cold: Roles `n`
    //! takes a name and opens the new role in `$EDITOR` as `.role <name>`
    //! does, `D` asks first ("Keep it" is the default) and then deletes
    //! only the highlighted role, and is refused on a built-in role. Skills
    //! `e` opens a global skill in `$EDITOR`, `n` creates one as
    //! `.skill <name>` does, `D` asks first and deletes only that skill,
    //! and `e`/`D` are refused on a workspace skill. A delete runs while a
    //! reply is still streaming.
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use super::common::fake_llm::{Chunk, FakeLlm, Reply};
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const ROLES: &str = "\u{250c}Roles";
    const SKILLS: &str = "\u{250c}Skills";

    fn frame(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 36, 120, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn roles(dir: &Path) -> PathBuf {
        let roles = dir.join("roles");
        fs::create_dir_all(&roles).unwrap();
        fs::write(roles.join("probe-rev.md"), "You review diffs nd7.\n").unwrap();
        fs::write(roles.join("probe-plain.md"), "You answer tersely nd7.\n").unwrap();
        roles
    }

    fn install(root: &Path, name: &str) -> PathBuf {
        let at = root.join("skills").join(name);
        fs::create_dir_all(&at).unwrap();
        fs::write(
            at.join("SKILL.md"),
            format!("---\ndescription: Probe skill {name}\n---\nBody of {name}.\n"),
        )
        .unwrap();
        at
    }

    fn boot(dir: &Path, editor: Option<&str>) -> Pty {
        let env: Vec<(&str, &str)> = match editor {
            Some(e) => vec![("EDITOR", e), ("VISUAL", e)],
            None => vec![],
        };
        let mut pty = spawn_tui(dir, &env);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        pty
    }

    fn open(pty: &mut Pty, hotkey: &[u8], title: &str, expect: &str) -> String {
        key(pty, ALT_O);
        key(pty, hotkey);
        frame(pty, |f| f.contains(title) && f.contains(expect))
    }

    /// Whether the list row carrying the selection mark is `name`. Skills
    /// rows put a load-state glyph between the mark and the name, and the
    /// active role carries its own mark there. The detail pane's path is
    /// no use here: the temp dir's length varies, so the path wraps.
    fn row_is_highlighted(frame: &str, name: &str) -> bool {
        ["", "\u{25cb}", "\u{25cf}", "\u{2298}"]
            .iter()
            .any(|glyph| frame.contains(&format!("\u{25b8}{glyph}{name}")))
    }

    /// Moves down until the highlighted list row is `name`.
    fn highlight(pty: &mut Pty, title: &str, name: &str) -> String {
        let mut seen = frame(pty, |f| f.contains(title));
        for _ in 0..60 {
            if row_is_highlighted(&seen, name) {
                return seen;
            }
            key(pty, DOWN);
            seen = frame(pty, |f| f.contains(title));
        }
        if row_is_highlighted(&seen, name) {
            return seen;
        }
        panic!("the highlight never reached {name}:\n{seen}");
    }

    fn wait_gone(pty: &mut Pty, path: &Path, what: &str) {
        let deadline = std::time::Instant::now() + PTY_DEADLINE;
        while path.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "{what}: {} is still there:\n{}",
                path.display(),
                pty.transcript()
            );
            pty.read_until(pty.raw().len(), Duration::from_millis(100), |_| {
                !path.exists()
            });
        }
    }

    /// Roles `n` + a name closes the pop-up and runs `.role <name>`: it
    /// asks "Create a new role?", and `y` opens `roles/<name>.md`, a file
    /// that did not exist, in `$EDITOR`.
    #[test]
    fn roles_n_with_a_name_opens_the_new_role_in_the_editor() {
        let dir = fresh_config_dir("probe-nd-role-new");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: both\n");
        let roles = roles(&dir);
        let launched = dir.join("editor-launched");
        let editor = recording_editor(&dir, &launched);
        let mut pty = boot(&dir, Some(&editor));
        let _ = open(&mut pty, b"r", ROLES, "probe-rev");
        key(&mut pty, b"n");
        let form = frame(&mut pty, |f| f.contains("Newrole"));
        assert!(form.contains("Newrole"), "`n` opened no name form:\n{form}");
        pty.send(b"fresh-role-nd7").unwrap();
        pty.read_for(HOTKEY_GAP);
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        // `.role <name>` asks before it creates, and so does its Leave.
        wait_for_squeezed_after(&mut pty, "Create a new role?", at, "the create prompt");
        key(&mut pty, b"y");
        wait_for_file(&mut pty, &launched, "the editor `n` launches");
        let opened = fs::read_to_string(&launched).unwrap();
        let want = roles.join("fresh-role-nd7.md");
        assert!(
            opened.starts_with(want.to_str().unwrap()) && opened.contains("missing"),
            "`n` did not open the new role's file in the editor: {opened}"
        );
        let after = frame(&mut pty, |f| !f.contains(ROLES));
        assert!(!after.contains(ROLES), "the pop-up stayed open:\n{after}");
        assert!(want.exists(), "the role the editor saved is gone");
        quit_and_check(&mut pty);
    }

    /// A name that is already a role is refused in the form with the name
    /// in single quotes, and no editor opens.
    #[test]
    fn roles_n_refuses_a_name_that_exists() {
        let dir = fresh_config_dir("probe-nd-role-dup");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: both\n");
        let _ = roles(&dir);
        let launched = dir.join("editor-launched");
        let editor = recording_editor(&dir, &launched);
        let mut pty = boot(&dir, Some(&editor));
        let _ = open(&mut pty, b"r", ROLES, "probe-rev");
        key(&mut pty, b"n");
        let _ = frame(&mut pty, |f| f.contains("Newrole"));
        pty.send(b"probe-rev").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b"\r");
        let form = frame(&mut pty, |f| f.contains("'probe-rev'alreadyexists"));
        assert!(
            form.contains("'probe-rev'alreadyexists") && form.contains("Newrole"),
            "an existing name was not refused in the form:\n{form}"
        );
        pty.read_for(Duration::from_millis(500));
        assert!(!launched.exists(), "an editor opened for an existing name");
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// Roles `D` asks with "Keep it" first; Enter keeps the role; Down
    /// and Enter delete only `probe-rev.md`, and the list drops it.
    #[test]
    fn roles_d_deletes_only_the_highlighted_role_after_asking() {
        let dir = fresh_config_dir("probe-nd-role-del");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: both\n");
        let roles = roles(&dir);
        let gone = roles.join("probe-rev.md");
        let kept = roles.join("probe-plain.md");
        let mut pty = boot(&dir, None);
        let _ = open(&mut pty, b"r", ROLES, "probe-rev");
        let _ = highlight(&mut pty, ROLES, "probe-rev");
        key(&mut pty, b"D");
        let dialog = frame(&mut pty, |f| f.contains("Deleterole'probe-rev'?"));
        assert!(
            dialog.contains("Deleterole'probe-rev'?") && dialog.contains("\u{25b8}Keepit"),
            "`D` did not ask with Keep it highlighted:\n{dialog}"
        );
        key(&mut pty, b"\r");
        let kept_both = frame(&mut pty, |f| {
            f.contains(ROLES) && !f.contains("Deleterole'probe-rev'?")
        });
        assert!(gone.exists(), "Keep it deleted the role:\n{kept_both}");
        key(&mut pty, b"D");
        let _ = frame(&mut pty, |f| f.contains("Deleterole'probe-rev'?"));
        key(&mut pty, DOWN);
        key(&mut pty, b"\r");
        wait_gone(&mut pty, &gone, "confirming the delete");
        assert!(kept.exists(), "the other role was deleted too");
        let after = frame(&mut pty, |f| {
            f.contains(ROLES) && f.contains("probe-plain") && !f.contains("probe-rev(current")
        });
        assert!(
            !after.contains("probe-rev(currentmodel)") && after.contains("probe-plain"),
            "the list did not reload without the deleted role:\n{after}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// Roles `D` on a built-in role opens no dialog.
    #[test]
    fn roles_d_on_a_built_in_role_is_refused() {
        let dir = fresh_config_dir("probe-nd-role-builtin");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: both\n");
        let _ = roles(&dir);
        let mut pty = boot(&dir, None);
        let _ = open(&mut pty, b"r", ROLES, "probe-rev");
        for _ in 0..10 {
            key(&mut pty, DOWN);
        }
        let on = frame(&mut pty, |f| f.contains(ROLES));
        assert!(
            on.contains("built-in"),
            "the last row is not built-in:\n{on}"
        );
        key(&mut pty, b"D");
        pty.read_for(HOTKEY_GAP);
        let after = frame(&mut pty, |f| f.contains(ROLES));
        assert!(
            !after.contains("Deleterole"),
            "`D` offered to delete a built-in role:\n{after}"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// While a reply streams, Roles `D` still deletes the role (a delete
    /// is a detached job allowed mid-turn), before the reply ends.
    #[test]
    fn roles_d_deletes_while_a_reply_streams() {
        let dir = fresh_config_dir("probe-nd-role-midturn");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![Reply::Streamed(vec![
            Chunk::Text("held part nd7 ".to_string()),
            Chunk::WaitFor(release.clone()),
            Chunk::Text("reply done nd7".to_string()),
        ])]);
        write_fake_llm_config_with(&dir, &fake, "command_prefix: both\n");
        let roles = roles(&dir);
        let gone = roles.join("probe-rev.md");
        let mut pty = boot(&dir, None);
        let sent = pty.raw().len();
        pty.send(b"hello nd7\r").unwrap();
        wait_for_squeezed_after(&mut pty, "held part nd7", sent, "the held stream");
        let _ = open(&mut pty, b"r", ROLES, "probe-rev");
        let _ = highlight(&mut pty, ROLES, "probe-rev");
        key(&mut pty, b"D");
        let _ = frame(&mut pty, |f| f.contains("Deleterole'probe-rev'?"));
        key(&mut pty, DOWN);
        key(&mut pty, b"\r");
        wait_gone(&mut pty, &gone, "a delete mid-turn");
        assert!(
            !squeezed(&since(&pty, sent)).contains("replydonend7"),
            "the delete waited for the reply"
        );
        key(&mut pty, ESC);
        fs::write(&release, b"").unwrap();
        let _ = wait_for_squeezed_after(&mut pty, "reply done nd7", sent, "the reply end");
        pty.read_for(Duration::from_millis(300));
        quit_and_check(&mut pty);
    }

    /// Skills `e` on a global skill opens its SKILL.md in `$EDITOR`.
    #[test]
    fn skills_e_opens_a_global_skill_in_the_editor() {
        let dir = fresh_config_dir("probe-nd-skill-edit");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let at = install(&dir, "glob-ed-nd7");
        let launched = dir.join("editor-launched");
        let editor = recording_editor(&dir, &launched);
        let mut pty = boot(&dir, Some(&editor));
        let _ = open(&mut pty, b"k", SKILLS, "glob-ed-nd7");
        let _ = highlight(&mut pty, SKILLS, "glob-ed-nd7");
        key(&mut pty, b"e");
        wait_for_file(&mut pty, &launched, "the editor `e` launches");
        let opened = fs::read_to_string(&launched).unwrap();
        let want = at.join("SKILL.md");
        assert!(
            opened.starts_with(want.to_str().unwrap()) && opened.contains("existed"),
            "`e` did not open the skill's SKILL.md: {opened}"
        );
        quit_and_check(&mut pty);
    }

    /// Skills `n` + a name opens `skills/<name>/SKILL.md` in `$EDITOR`.
    #[test]
    fn skills_n_with_a_name_creates_the_skill_in_the_editor() {
        let dir = fresh_config_dir("probe-nd-skill-new");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let _ = install(&dir, "glob-any-nd7");
        let launched = dir.join("editor-launched");
        let editor = recording_editor(&dir, &launched);
        let mut pty = boot(&dir, Some(&editor));
        let _ = open(&mut pty, b"k", SKILLS, "glob-any-nd7");
        key(&mut pty, b"n");
        let form = frame(&mut pty, |f| f.contains("Newskill"));
        assert!(
            form.contains("Newskill"),
            "`n` opened no name form:\n{form}"
        );
        pty.send(b"fresh-skill-nd7").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b"\r");
        wait_for_file(&mut pty, &launched, "the editor `n` launches");
        let opened = fs::read_to_string(&launched).unwrap();
        let want = dir.join("skills").join("fresh-skill-nd7").join("SKILL.md");
        assert!(
            opened.starts_with(want.to_str().unwrap()),
            "`n` did not open the new skill's SKILL.md: {opened}"
        );
        assert!(want.exists(), "the new skill's SKILL.md does not exist");
        quit_and_check(&mut pty);
    }

    /// Skills `D` asks first; Keep it spares the skill; Delete removes
    /// only the highlighted skill's directory. `e`/`D` on a workspace
    /// skill are refused.
    #[test]
    fn skills_d_deletes_only_the_highlighted_skill_and_spares_workspace_ones() {
        let dir = fresh_config_dir("probe-nd-skill-del");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let gone = install(&dir, "glob-del-nd7");
        let kept = install(&dir, "glob-keep-nd7");
        let ws = install(&dir.join(".coyote"), "ws-only-nd7");
        let launched = dir.join("editor-launched");
        let editor = recording_editor(&dir, &launched);
        let mut pty = boot(&dir, Some(&editor));
        let _ = open(&mut pty, b"k", SKILLS, "ws-only-nd7");
        let _ = highlight(&mut pty, SKILLS, "ws-only-nd7");
        key(&mut pty, b"e");
        key(&mut pty, b"D");
        pty.read_for(HOTKEY_GAP);
        let refused = frame(&mut pty, |f| f.contains(SKILLS));
        assert!(
            !refused.contains("Deleteskill") && !launched.exists() && ws.exists(),
            "`e`/`D` acted on a workspace skill:\n{refused}"
        );
        let _ = highlight(&mut pty, SKILLS, "glob-del-nd7");
        key(&mut pty, b"D");
        let dialog = frame(&mut pty, |f| f.contains("Deleteskill'glob-del-nd7'?"));
        assert!(
            dialog.contains("\u{25b8}Keepit"),
            "`D` did not ask with Keep it highlighted:\n{dialog}"
        );
        key(&mut pty, b"\r");
        let _ = frame(&mut pty, |f| !f.contains("Deleteskill'glob-del-nd7'?"));
        assert!(gone.exists(), "Keep it deleted the skill");
        key(&mut pty, b"D");
        let _ = frame(&mut pty, |f| f.contains("Deleteskill'glob-del-nd7'?"));
        key(&mut pty, DOWN);
        key(&mut pty, b"\r");
        wait_gone(&mut pty, &gone, "confirming the skill delete");
        assert!(kept.exists(), "the other global skill was deleted");
        assert!(ws.exists(), "the workspace skill was deleted");
        let after = frame(&mut pty, |f| {
            f.contains(SKILLS) && !f.contains("glob-del-nd7global")
        });
        assert!(
            !after.contains("glob-del-nd7global") && after.contains("glob-keep-nd7"),
            "the list did not reload without the deleted skill:\n{after}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }
}

mod mcp_popup_bare_command {
    //! The MCP servers pop-up as a first-time user meets it from a bare
    //! `/mcp`: the configured servers are listed, enabling a server whose
    //! vault secret is missing shows the refusal in the pane with a `v`
    //! action that opens the vault, `c` puts the row's command in the
    //! composer, and `n` opens the add form over the list. The config
    //! pins `command_prefix: slash` so the bare command is `/mcp`.
    use std::fs;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const MCP_POPUP: &str = "MCPservers";
    const EMPTY_COMPOSER: &str = "Typeapromptora";
    const VAULT_POPUP: &str = "Vault";
    const SECRET: &str = "K7_PROBE_SECRET";

    /// Boots the TUI on a config dir whose `mcp.json` holds a plain stdio
    /// server and one per entry of `blocked`, each referencing the vault
    /// secret [`SECRET`], which is never set.
    fn boot(scenario: &str, blocked: &[&str]) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let mut servers = vec![
            "\"alpha-srv\": {\"type\": \"stdio\", \"command\": \"echo\", \"args\": [\"hi\"]}"
                .to_string(),
        ];
        for name in blocked {
            let key = serde_json::to_string(name).unwrap();
            servers.push(format!(
                "{key}: {{\"type\": \"stdio\", \"command\": \"echo\", \"args\": [\"x\"], \
                 \"env\": {{\"PROBE_VAR\": \"{{{{{SECRET}}}}}\"}}}}"
            ));
        }
        fs::write(
            dir.join("mcp.json"),
            format!("{{\"mcpServers\": {{{}}}}}\n", servers.join(", ")),
        )
        .unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    /// Types the bare `/mcp` and submits it; returns the open pop-up.
    fn open_with_bare_mcp(pty: &mut Pty) -> String {
        pty.send(b"/mcp").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        frame(pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && f.contains("alpha-srv")
        })
    }

    /// Moves the highlight down until the detail header names `name`.
    fn highlight(pty: &mut Pty, name: &str) -> String {
        let mut seen = String::new();
        for _ in 0..6 {
            key(pty, DOWN);
            seen = frame(pty, 36, 120, |f| f.contains(MCP_POPUP));
            if seen.contains(&format!("│{}", squeezed(name))) {
                break;
            }
        }
        seen
    }

    /// Bare `/mcp` opens the pop-up with every configured server listed,
    /// the blocked one marked as missing its secret, and a hint row that
    /// is whole at 120 and at 80 columns.
    #[test]
    fn bare_mcp_opens_the_popup_with_the_configured_servers() {
        let (mut pty, _guard) = boot("probe-mcp-bare", &["vault-srv"]);
        let open = open_with_bare_mcp(&mut pty);
        assert!(
            open.contains(MCP_POPUP) && open.contains("alpha-srv") && open.contains("vault-srv"),
            "bare /mcp did not open the pop-up with both servers:\n{open}"
        );
        assert!(
            open.contains("missingsecret"),
            "the blocked server is not marked as missing a secret:\n{open}"
        );
        assert!(
            open.contains("2configured"),
            "the footer does not count the configured servers:\n{open}"
        );
        let hint = "↑↓move/filterEnteropencto composer?keysEscclose".replace(' ', ""); // debris-exempt: the arrows are the keys
        assert!(open.contains(&hint), "hint row cut at 120:\n{open}");
        let narrow = frame(&mut pty, 24, 80, |f| f.contains(MCP_POPUP));
        assert!(narrow.contains(&hint), "hint row cut at 80:\n{narrow}");
        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        assert!(
            back.contains(EMPTY_COMPOSER) && !back.contains(MCP_POPUP),
            "Esc did not close the pop-up:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// `e` on a server whose vault secret is missing shows the refusal in
    /// the pane, naming the server and secret, with a `v` action; `v`
    /// replaces the pop-up with the vault, loading or loaded.
    #[test]
    fn enabling_a_server_missing_a_secret_shows_the_refusal_and_v_opens_the_vault() {
        let (mut pty, _guard) = boot("probe-mcp-refused", &["vault-srv"]);
        let _ = open_with_bare_mcp(&mut pty);
        let on_row = highlight(&mut pty, "vault-srv");
        assert!(
            on_row.contains("│vault-srv"),
            "never highlighted vault-srv:\n{on_row}"
        );
        key(&mut pty, b"e");
        let refused = frame(&mut pty, 36, 120, |f| f.contains("✗") && f.contains(SECRET));
        assert!(
            refused.contains("✗") && refused.contains("'vault-srv'") && refused.contains(SECRET),
            "the refusal is not in the pane naming the server and secret:\n{refused}"
        );
        assert!(
            refused.contains("│vadd"),
            "the refusal has no `v` action:\n{refused}"
        );
        key(&mut pty, b"v");
        let filtered = format!("/{SECRET}");
        let vault = frame(&mut pty, 36, 120, |f| {
            !f.contains(MCP_POPUP) && f.contains(VAULT_POPUP) && f.contains(&filtered)
        });
        assert!(
            !vault.contains(MCP_POPUP) && vault.contains(&filtered),
            "`v` did not replace the MCP pop-up with the vault filtered to the secret:\n{vault}"
        );
        // The first Esc clears the filter, the second closes the vault.
        key(&mut pty, ESC);
        let cleared = frame(&mut pty, 36, 120, |f| {
            f.contains(VAULT_POPUP) && !f.contains(&filtered)
        });
        assert!(
            cleared.contains(VAULT_POPUP) && !cleared.contains(&filtered),
            "the first Esc did not clear the vault's filter:\n{cleared}"
        );
        key(&mut pty, ESC);
        let closed = frame(&mut pty, 36, 120, |f| !f.contains(VAULT_POPUP));
        assert!(
            !closed.contains(VAULT_POPUP),
            "the second Esc did not close the vault:\n{closed}"
        );
        quit_and_check(&mut pty);
    }

    /// A server name with a space and a single quote reaches the REPL arm
    /// whole: the refusal names that server, not an unconfigured one.
    #[test]
    fn enabling_a_server_whose_name_has_a_space_and_a_quote_reaches_that_server() {
        let name = "it's a srv";
        let (mut pty, _guard) = boot("probe-mcp-quoted", &[name]);
        let _ = open_with_bare_mcp(&mut pty);
        let on_row = highlight(&mut pty, name);
        assert!(
            on_row.contains("│it'sasrv"),
            "never highlighted {name:?}:\n{on_row}"
        );
        key(&mut pty, b"e");
        let refused = frame(&mut pty, 36, 120, |f| f.contains("✗"));
        assert!(
            refused.contains("'it'sasrv'") && refused.contains(SECRET),
            "the refusal does not name {name:?} and its secret:\n{refused}"
        );
        assert!(
            !refused.contains("notconfigured"),
            "the name reached the REPL arm mangled:\n{refused}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// `n` opens the add form over the list, which stays in sight around
    /// it, and Esc pops back to the list; `c` closes the pop-up and puts
    /// the row's `.mcp` command in the composer.
    #[test]
    fn n_pushes_the_add_form_and_c_fills_the_composer() {
        const ADD_FORM: &str = "AddanMCPserver";
        let (mut pty, _guard) = boot("probe-mcp-n-c", &[]);
        let _ = open_with_bare_mcp(&mut pty);
        key(&mut pty, b"n");
        let shows_add = |f: &str| f.contains(ADD_FORM) && f.contains(MCP_POPUP);
        let add = frame(&mut pty, 36, 120, shows_add);
        assert!(
            shows_add(&add),
            "`n` did not open the add form over the list:\n{add}"
        );
        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && !f.contains(ADD_FORM)
        });
        assert!(
            back.contains(MCP_POPUP) && !back.contains(ADD_FORM) && back.contains("alpha-srv"),
            "Esc did not pop back to the list:\n{back}"
        );
        key(&mut pty, b"c");
        let composed = frame(&mut pty, 36, 120, |f| !f.contains(MCP_POPUP));
        assert!(
            !composed.contains(MCP_POPUP)
                && composed.contains("mcp")
                && composed.contains("alpha-srv"),
            "`c` did not close the pop-up with the command in the composer:\n{composed}"
        );
        // The first Ctrl+C closes the palette band the `/` line raised.
        let mut cleared = String::new();
        for _ in 0..3 {
            key(&mut pty, CTRL_C);
            cleared = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
            if cleared.contains(EMPTY_COMPOSER) {
                break;
            }
        }
        assert!(
            cleared.contains(EMPTY_COMPOSER),
            "Ctrl+C did not clear the composed line:\n{composed}\n---\n{cleared}"
        );
        quit_and_check(&mut pty);
    }
}

mod mcp_popup_live_server {
    //! The MCP servers pop-up against a server that really starts: a tiny
    //! stdio MCP server (a Python script written into the scenario dir)
    //! that answers `initialize` and `tools/list` with two tools. `e`
    //! enables it from the list, the row then shows it running with its
    //! tool count, the detail pane lists its tools, `d` disables it again,
    //! and `?` shows the pop-up's keys. Both tests need `python3` on PATH.
    use std::fs;
    use std::process::Command;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const MCP_POPUP: &str = "MCPservers";
    const RIGHT: &[u8] = b"\x1b[C";

    const STUB: &str = r#"import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    if "id" not in msg:
        continue
    method = msg.get("method")
    if method == "initialize":
        version = msg.get("params", {}).get("protocolVersion", "2024-11-05")
        result = {"protocolVersion": version, "capabilities": {"tools": {}},
                  "serverInfo": {"name": "probe-stub", "version": "1.0.0"}}
    elif method == "tools/list":
        schema = {"type": "object", "properties": {}}
        result = {"tools": [
            {"name": "probe_tool_one", "description": "First probe tool", "inputSchema": schema},
            {"name": "probe_tool_two", "description": "Second probe tool", "inputSchema": schema}]}
    elif method == "ping":
        result = {}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": msg["id"],
                          "error": {"code": -32601, "message": "no such method"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": msg["id"], "result": result}), flush=True)
"#;

    fn boot(scenario: &str) -> (Pty, TempDirGuard) {
        let python = Command::new("python3").arg("-c").arg("pass").status();
        assert!(
            python.is_ok_and(|s| s.success()),
            "python3 must be on PATH: the live MCP server stub is a Python script"
        );
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let stub = dir.join("stub_mcp.py");
        fs::write(&stub, STUB).unwrap();
        let server = serde_json::json!({
            "mcpServers": {
                "live-srv": {"type": "stdio", "command": "python3", "args": [stub.to_string_lossy()]}
            }
        });
        fs::write(dir.join("mcp.json"), server.to_string()).unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn open(pty: &mut Pty) -> String {
        pty.send(b"/mcp").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        frame(pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && f.contains("live-srv")
        })
    }

    /// `e` starts the server: the row moves under `Enabled here`, shows it
    /// running with its two tools, and the footer counts one running.
    /// The detail pane lists the tools once expanded; `d` turns it off.
    #[test]
    fn enabling_a_live_server_shows_it_running_with_its_tools_and_d_turns_it_off() {
        let (mut pty, _guard) = boot("probe-mcp-live");
        let first = open(&mut pty);
        assert!(
            first.contains("Notenabled") && first.contains("1configured"),
            "a configured, not enabled server is not listed as such:\n{first}"
        );
        key(&mut pty, b"e");
        let running = frame(&mut pty, 36, 120, |f| {
            f.contains("live-srv") && f.contains("1running") && f.contains("Enabledhere")
        });
        assert!(
            running.contains("1running") && running.contains("Enabledhere"),
            "`e` did not leave the server running under `Enabled here`:\n{running}"
        );
        let tools = frame(&mut pty, 36, 120, |f| f.contains("Tools(2)"));
        assert!(
            tools.contains("Tools(2)"),
            "the detail pane does not count the server's two tools:\n{tools}"
        );
        key(&mut pty, RIGHT);
        key(&mut pty, b"\r");
        let expanded = frame(&mut pty, 36, 120, |f| f.contains("probe_tool_one"));
        assert!(
            expanded.contains("probe_tool_one") && expanded.contains("probe_tool_two"),
            "expanding Tools does not list the server's tools:\n{expanded}"
        );
        // Back to the list, then turn the server off.
        key(&mut pty, b"\x1b[D");
        key(&mut pty, b"\x1b[D");
        key(&mut pty, b"d");
        let off = frame(&mut pty, 36, 120, |f| f.contains("0running"));
        assert!(
            off.contains("0running") && off.contains("Notenabled"),
            "`d` did not turn the server off:\n{off}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// `?` inside the pop-up opens the key help, which has a section for
    /// the MCP servers pop-up naming its actions; Esc returns to the list
    /// rather than closing it.
    #[test]
    fn question_mark_inside_the_popup_lists_its_keys() {
        let (mut pty, _guard) = boot("probe-mcp-help");
        let _ = open(&mut pty);
        key(&mut pty, b"?");
        let section = "MCPserverspop-up";
        // The section can straddle a page break, so the pages are read together.
        let mut help = frame(&mut pty, 36, 120, |f| f.contains("Keys"));
        let mut pages = help.clone();
        for _ in 0..30 {
            if pages.contains(section) && pages.contains("Addthevaultsecret") {
                break;
            }
            key(&mut pty, b"\x1b[6~");
            help = frame(&mut pty, 36, 120, |f| f.contains("Keys"));
            pages.push_str(&help);
        }
        assert!(
            pages.contains(section)
                && pages.contains("Enableordisabletheserver")
                && pages.contains("Addthevaultsecret"),
            "the key help has no MCP servers pop-up section with its actions:\n{pages}"
        );
        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| f.contains(MCP_POPUP));
        assert!(
            back.contains(MCP_POPUP) && back.contains("live-srv"),
            "Esc from key help did not return to the pop-up:\n{back}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }
}

mod mcp_add_form {
    //! The MCP add form (`n` in the MCP pop-up) as a first-time user meets
    //! it: Tab walks the fields, Left/Right picks the transport, Ctrl+S
    //! saves. Bad name, header and env values are refused under their own
    //! field with nothing written; a saved server is written to mcp.json,
    //! the result dialog says to restart, and the MCP list the form returns
    //! to lists it; a typed `{{NAME}}` is marked as missing from the vault;
    //! a missing env secret is asked inside the pop-up and stored.
    use std::fs;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const MCP_POPUP: &str = "MCPservers";
    const ADD_FORM: &str = "AddanMCPserver";
    const TAB: &[u8] = b"\t";
    const RIGHT: &[u8] = b"\x1b[C";
    const CTRL_S: &[u8] = b"\x13";
    const ALT_O: &[u8] = b"\x1bo";

    /// Boots the TUI on a config dir whose `mcp.json` holds one plain
    /// stdio server, `alpha-srv`, and an empty vault.
    fn boot(scenario: &str) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        secure_vault_password_file(&dir);
        fs::write(
            dir.join("mcp.json"),
            "{\"mcpServers\": {\"alpha-srv\": {\"type\": \"stdio\", \"command\": \"echo\", \"args\": [\"hi\"]}}}\n",
        )
        .unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    /// Alt+O m, then `n`: returns the empty add form.
    fn open_form(pty: &mut Pty) -> String {
        key(pty, ALT_O);
        key(pty, b"m");
        let list = frame(pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && f.contains("alpha-srv")
        });
        assert!(
            list.contains("alpha-srv"),
            "Alt+O m did not list alpha-srv:\n{list}"
        );
        key(pty, b"n");
        let form = frame(pty, 36, 120, |f| f.contains(ADD_FORM));
        assert!(
            form.contains(ADD_FORM),
            "`n` did not open the add form:\n{form}"
        );
        form
    }

    fn typed(pty: &mut Pty, text: &str) {
        pty.send(text.as_bytes()).unwrap();
        pty.read_for(HOTKEY_GAP);
    }

    fn tabs(pty: &mut Pty, n: usize) {
        for _ in 0..n {
            key(pty, TAB);
        }
    }

    /// Fills a stdio form: name, then Transport, Save to, Command; then
    /// `env` entries under Environment (Arguments and Working dir left
    /// blank). Leaves the focus on the field after the last entry.
    fn fill_stdio(pty: &mut Pty, name: &str, command: &str, env: &[&str]) {
        typed(pty, name);
        tabs(pty, 3);
        typed(pty, command);
        if !env.is_empty() {
            tabs(pty, 3);
            for entry in env {
                typed(pty, entry);
                key(pty, TAB);
            }
        }
    }

    fn mcp_json(guard: &TempDirGuard) -> String {
        fs::read_to_string(guard.0.join("mcp.json")).unwrap()
    }

    /// Save writes the server to mcp.json, the result shows the restart
    /// reminder, and the reopened MCP list shows it as 'restart needed'.
    #[test]
    fn a_saved_stdio_server_is_written_and_listed_in_the_mcp_popup() {
        let (mut pty, guard) = boot("probe-mcp-add-save");
        let _ = open_form(&mut pty);
        fill_stdio(&mut pty, "probe-new", "echo", &["LOG_LEVEL=info"]);
        key(&mut pty, CTRL_S);
        let done = frame(&mut pty, 36, 120, |f| {
            f.contains("Restartcoyote") && f.contains("Enterok")
        });
        assert!(
            done.contains("'probe-new'") && done.contains("Restartcoyotetoloadit"),
            "the result dialog does not name 'probe-new' with the restart reminder:\n{done}"
        );
        assert!(
            done.contains("Untilthenitislistedas'restartneeded'"),
            "the result dialog does not say how the list shows 'probe-new':\n{done}"
        );
        let written: serde_json::Value = serde_json::from_str(&mcp_json(&guard)).unwrap();
        let server = &written["mcpServers"]["probe-new"];
        assert_eq!(server["command"], "echo", "mcp.json: {written}");
        assert_eq!(server["env"]["LOG_LEVEL"], "info", "mcp.json: {written}");
        assert!(
            written["mcpServers"]["alpha-srv"].is_object(),
            "the existing server was lost: {written}"
        );
        key(&mut pty, b"\r");
        let list = frame(&mut pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && f.contains("probe-newstdiorestartneeded")
        });
        assert!(
            list.contains(MCP_POPUP) && list.contains("probe-newstdiorestartneeded"),
            "Enter on the result did not list 'probe-new' as 'restart needed':\n{list}"
        );
        // Closing and opening the pop-up again reloads it.
        key(&mut pty, ESC);
        key(&mut pty, ALT_O);
        key(&mut pty, b"m");
        let again = frame(&mut pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && f.contains("probe-new")
        });
        assert!(
            again.contains("probe-new"),
            "a reopened MCP pop-up does not list 'probe-new':\n{again}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// Invalid name, header and env values show under their own field,
    /// and nothing is written.
    #[test]
    fn bad_name_env_and_header_are_refused_under_their_own_fields() {
        let (mut pty, guard) = boot("probe-mcp-add-invalid");
        let before = mcp_json(&guard);
        let _ = open_form(&mut pty);
        fill_stdio(&mut pty, "bad name", "echo", &["NOEQUALS"]);
        key(&mut pty, CTRL_S);
        let refused = frame(&mut pty, 36, 120, |f| f.matches('✗').count() >= 2);
        let name_row = refused.find("Name*").expect("no Name row");
        let env_row = refused.find("Environment").expect("no Environment row");
        let name_err = refused[name_row..].find('✗').map(|at| at + name_row);
        assert!(
            name_err.is_some_and(|at| at < refused.find("Transport").unwrap_or(usize::MAX)),
            "the bad name is not refused under Name:\n{refused}"
        );
        assert!(
            refused[env_row..].contains("✗") && refused[env_row..].contains("NOEQUALS"),
            "the bad env value is not refused under Environment:\n{refused}"
        );
        assert_eq!(mcp_json(&guard), before, "a refused save wrote mcp.json");
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| f.contains(MCP_POPUP));

        // http: a header without `Name: Value`.
        key(&mut pty, b"n");
        let _ = frame(&mut pty, 36, 120, |f| f.contains(ADD_FORM));
        typed(&mut pty, "probe-http");
        key(&mut pty, TAB);
        key(&mut pty, RIGHT);
        let http = frame(&mut pty, 36, 120, |f| f.contains("URL*"));
        assert!(
            http.contains("URL*") && http.contains("Headers") && !http.contains("Command*"),
            "Right on Transport did not swap in the http fields:\n{http}"
        );
        tabs(&mut pty, 2);
        typed(&mut pty, "https://mcp.example.com/x");
        key(&mut pty, TAB);
        typed(&mut pty, "NoColon");
        key(&mut pty, TAB);
        key(&mut pty, CTRL_S);
        let refused = frame(&mut pty, 36, 120, |f| f.contains('✗'));
        let headers = refused.find("Headers").expect("no Headers row");
        assert!(
            refused[headers..].contains("✗") && refused[headers..].contains("'NoColon'"),
            "the bad header is not refused under Headers:\n{refused}"
        );
        assert!(
            !refused[..headers].contains('✗'),
            "a field above Headers was refused too:\n{refused}"
        );
        assert_eq!(mcp_json(&guard), before, "a refused save wrote mcp.json");
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// A `{{NAME}}` reference typed into the form is marked as not in the
    /// vault as soon as it is typed.
    #[test]
    fn a_typed_secret_reference_is_marked_as_not_in_the_vault() {
        let (mut pty, _guard) = boot("probe-mcp-add-marker");
        let _ = open_form(&mut pty);
        fill_stdio(
            &mut pty,
            "probe-mark",
            "echo",
            &["TOKEN={{PROBE_MARK_SECRET}}"],
        );
        let form = frame(&mut pty, 36, 120, |f| f.contains("notinvault"));
        assert!(
            form.contains("notinvault"),
            "the typed {{{{PROBE_MARK_SECRET}}}} is not marked as missing from the vault:\n{form}"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// A missing env secret is asked inside the pop-up on save, stored in
    /// the vault, and named in the result; nothing is printed outside the
    /// pop-up.
    #[test]
    fn a_missing_env_secret_is_asked_in_the_popup_and_stored() {
        let (mut pty, guard) = boot("probe-mcp-add-secret");
        let _ = open_form(&mut pty);
        fill_stdio(
            &mut pty,
            "probe-sec",
            "echo",
            &["TOKEN={{PROBE_ADD_SECRET}}"],
        );
        key(&mut pty, CTRL_S);
        let asked = frame(&mut pty, 36, 120, |f| {
            f.contains("PROBE_ADD_SECRET") && f.contains("Yes")
        });
        assert!(
            asked.contains(ADD_FORM)
                && asked.contains("'PROBE_ADD_SECRET'")
                && asked.contains("Yes"),
            "the missing secret was not asked inside the form:\n{asked}"
        );
        key(&mut pty, b"\r");
        let _ = frame(&mut pty, 36, 120, |f| f.contains("secretvalue"));
        typed(&mut pty, "probe-value-123");
        let masked = frame(&mut pty, 36, 120, |f| f.contains("secretvalue"));
        assert!(
            !masked.contains("probe-value-123"),
            "the secret value is shown in clear:\n{masked}"
        );
        key(&mut pty, b"\r");
        let done = frame(&mut pty, 36, 120, |f| f.contains("Enterok"));
        assert!(
            done.contains("'probe-sec'") && done.contains("'PROBE_ADD_SECRET'"),
            "the result does not name the server and the stored secret:\n{done}"
        );
        let written = mcp_json(&guard);
        assert!(
            written.contains("{{PROBE_ADD_SECRET}}"),
            "mcp.json: {written}"
        );
        assert!(
            !written.contains("probe-value-123"),
            "the secret leaked into mcp.json"
        );
        assert!(
            !pty.transcript().contains("Value references vault secret"),
            "the add printed the vault notice outside the pop-up"
        );
        key(&mut pty, b"\r");
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }
}

mod mcp_add_form_edge_cases {
    //! The MCP add form beyond its first save: a secret already in the
    //! vault is marked as in the vault, a name that exists asks before it
    //! overwrites, an empty form is refused field by field, Esc keeps the
    //! file as it was, the form fits an 80x24 terminal, and a save works
    //! while a reply is still streaming.
    use std::fs;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const MCP_POPUP: &str = "MCPservers";
    const ADD_FORM: &str = "AddanMCPserver";
    const TAB: &[u8] = b"\t";
    const CTRL_S: &[u8] = b"\x13";
    const ALT_O: &[u8] = b"\x1bo";
    const ALPHA: &str = "{\"mcpServers\": {\"alpha-srv\": {\"type\": \"stdio\", \"command\": \"echo\", \"args\": [\"hi\"]}}}\n";

    fn start(dir: &std::path::Path, rows: u16, cols: u16) -> Pty {
        secure_vault_password_file(dir);
        fs::write(dir.join("mcp.json"), ALPHA).unwrap();
        let mut pty = spawn_tui(dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(rows, cols).unwrap();
        pty.read_for(HOTKEY_GAP);
        pty
    }

    fn boot(scenario: &str, rows: u16, cols: u16) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let pty = start(&dir, rows, cols);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn open_form(pty: &mut Pty, rows: u16, cols: u16) -> String {
        key(pty, ALT_O);
        key(pty, b"m");
        let _ = frame(pty, rows, cols, |f| f.contains("alpha-srv"));
        key(pty, b"n");
        let form = frame(pty, rows, cols, |f| f.contains(ADD_FORM));
        assert!(
            form.contains(ADD_FORM),
            "`n` did not open the add form:\n{form}"
        );
        form
    }

    fn typed(pty: &mut Pty, text: &str) {
        pty.send(text.as_bytes()).unwrap();
        pty.read_for(HOTKEY_GAP);
    }

    fn tabs(pty: &mut Pty, n: usize) {
        for _ in 0..n {
            key(pty, TAB);
        }
    }

    /// Name, then Command (three Tabs on), then optional env entries
    /// (three Tabs on from Command).
    fn fill_stdio(pty: &mut Pty, name: &str, command: &str, env: &[&str]) {
        typed(pty, name);
        tabs(pty, 3);
        typed(pty, command);
        if !env.is_empty() {
            tabs(pty, 3);
            for entry in env {
                typed(pty, entry);
                key(pty, TAB);
            }
        }
    }

    fn mcp_json(guard: &TempDirGuard) -> String {
        fs::read_to_string(guard.0.join("mcp.json")).unwrap()
    }

    /// After a save stores `{{PROBE_HAVE}}`, the next add marks the same
    /// reference as in the vault, not missing.
    #[test]
    fn a_stored_secret_reference_is_marked_in_the_vault() {
        let (mut pty, _guard) = boot("probe-mcp-add-invault", 36, 120);
        let _ = open_form(&mut pty, 36, 120);
        fill_stdio(&mut pty, "probe-one", "echo", &["TOKEN={{PROBE_HAVE}}"]);
        key(&mut pty, CTRL_S);
        let _ = frame(&mut pty, 36, 120, |f| {
            f.contains("'PROBE_HAVE'") && f.contains("Yes")
        });
        key(&mut pty, b"\r");
        let _ = frame(&mut pty, 36, 120, |f| f.contains("secretvalue"));
        typed(&mut pty, "probe-have-value");
        key(&mut pty, b"\r");
        let _ = frame(&mut pty, 36, 120, |f| f.contains("Enterok"));
        key(&mut pty, b"\r");
        let _ = frame(&mut pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && !f.contains("Enterok")
        });

        key(&mut pty, b"n");
        let _ = frame(&mut pty, 36, 120, |f| f.contains(ADD_FORM));
        fill_stdio(&mut pty, "probe-two", "echo", &["TOKEN={{PROBE_HAVE}}"]);
        let form = frame(&mut pty, 36, 120, |f| f.contains("invault"));
        assert!(
            form.contains("✓invault") && !form.contains("notinvault"),
            "a reference to the stored 'PROBE_HAVE' is not marked as in the vault:\n{form}"
        );
        assert!(
            !pty.transcript().contains("✓ Secret 'PROBE_HAVE'"),
            "the add printed the command-line secret line outside the pop-up"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// Declining the missing-secret question writes nothing, keeps the
    /// pop-up open, and a later save of the same form asks again.
    #[test]
    fn declining_a_missing_secret_writes_nothing() {
        let (mut pty, guard) = boot("probe-mcp-add-decline", 36, 120);
        let _ = open_form(&mut pty, 36, 120);
        fill_stdio(&mut pty, "probe-dec", "echo", &["TOKEN={{PROBE_DECLINE}}"]);
        key(&mut pty, CTRL_S);
        let asked = frame(&mut pty, 36, 120, |f| {
            f.contains("'PROBE_DECLINE'") && f.contains("Yes")
        });
        assert!(asked.contains(ADD_FORM), "not asked in the form:\n{asked}");
        // Move to No and answer.
        key(&mut pty, b"\x1b[B");
        key(&mut pty, b"\r");
        let after = frame(&mut pty, 36, 120, |f| {
            f.contains("'PROBE_DECLINE'") && !f.contains("Yes")
        });
        assert!(
            !after.contains("Serveradded") && !after.contains("Enterok"),
            "declining the secret still reported the server as added:\n{after}"
        );
        assert!(
            after.contains(ADD_FORM) || after.contains(MCP_POPUP),
            "declining the secret left the pop-up:\n{after}"
        );
        assert_eq!(
            mcp_json(&guard),
            ALPHA,
            "declining the secret wrote mcp.json"
        );
        // The form is still there with its values: a second save asks again.
        key(&mut pty, CTRL_S);
        let again = frame(&mut pty, 36, 120, |f| {
            f.contains("'PROBE_DECLINE'") && f.contains("Yes")
        });
        assert!(
            again.contains("'PROBE_DECLINE'") && again.contains("Yes"),
            "a second save did not ask for the secret again:\n{again}"
        );
        assert!(
            !pty.transcript().contains("Value references vault secret"),
            "the add printed the vault notice outside the pop-up"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_declining_save(&mut pty);
    }

    /// Saving under a name mcp.json already holds asks inside the pop-up;
    /// the default answer keeps the existing server unchanged.
    #[test]
    fn a_clashing_name_asks_before_it_overwrites() {
        let (mut pty, guard) = boot("probe-mcp-add-clash", 36, 120);
        let _ = open_form(&mut pty, 36, 120);
        fill_stdio(&mut pty, "alpha-srv", "cat", &[]);
        key(&mut pty, CTRL_S);
        let asked = frame(&mut pty, 36, 120, |f| f.contains("alreadyexists"));
        assert!(
            asked.contains("'alpha-srv'alreadyexists") && asked.contains("Overwrite?"),
            "saving an existing name did not ask inside the pop-up:\n{asked}"
        );
        assert_eq!(
            mcp_json(&guard),
            ALPHA,
            "mcp.json changed before the answer"
        );
        // The default answer is no.
        key(&mut pty, b"\r");
        let after = frame(&mut pty, 36, 120, |f| !f.contains("Overwrite?"));
        assert!(
            !after.contains("Serveradded"),
            "declining the overwrite still reported the server as added:\n{after}"
        );
        assert_eq!(
            mcp_json(&guard),
            ALPHA,
            "declining the overwrite wrote mcp.json"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_declining_save(&mut pty);
    }

    /// Ctrl+S on an empty form refuses it under Name; a name without a
    /// command is refused under Command. Nothing is written.
    #[test]
    fn empty_required_fields_are_refused_under_their_own_field() {
        let (mut pty, guard) = boot("probe-mcp-add-empty", 36, 120);
        let _ = open_form(&mut pty, 36, 120);
        key(&mut pty, CTRL_S);
        let refused = frame(&mut pty, 36, 120, |f| f.contains('✗'));
        let name = refused.find("Name*").expect("no Name row");
        let transport = refused.find("Transport").expect("no Transport row");
        assert!(
            refused[name..transport].contains('✗'),
            "an empty name is not refused under Name:\n{refused}"
        );
        typed(&mut pty, "probe-nocmd");
        key(&mut pty, CTRL_S);
        let refused = frame(&mut pty, 36, 120, |f| {
            f.find("Command*").is_some_and(|at| f[at..].contains('✗'))
        });
        let command = refused.find("Command*").expect("no Command row");
        assert!(
            refused[command..].contains('✗') && !refused[..command].contains('✗'),
            "a missing command is not refused under Command alone:\n{refused}"
        );
        assert_eq!(mcp_json(&guard), ALPHA, "a refused save wrote mcp.json");
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// Esc on a filled form goes back to the MCP list and writes nothing.
    #[test]
    fn esc_on_a_filled_form_writes_nothing_and_returns_to_the_list() {
        let (mut pty, guard) = boot("probe-mcp-add-esc", 36, 120);
        let _ = open_form(&mut pty, 36, 120);
        fill_stdio(&mut pty, "probe-esc", "echo", &["A=b"]);
        key(&mut pty, ESC);
        let list = frame(&mut pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && !f.contains(ADD_FORM)
        });
        assert!(
            list.contains(MCP_POPUP) && !list.contains(ADD_FORM) && !list.contains("probe-esc"),
            "Esc did not return to the MCP list without the server:\n{list}"
        );
        assert_eq!(mcp_json(&guard), ALPHA, "Esc wrote mcp.json");
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// At 80x24 the form opens with its whole hint row and still saves.
    #[test]
    fn the_form_fits_and_saves_at_80x24() {
        let (mut pty, guard) = boot("probe-mcp-add-80", 24, 80);
        let form = open_form(&mut pty, 24, 80);
        assert!(
            form.contains("Ctrl+Ssave") && form.contains("Esccancel"),
            "the 80x24 form hint row is cut:\n{form}"
        );
        fill_stdio(&mut pty, "probe-narrow", "echo", &[]);
        key(&mut pty, CTRL_S);
        let done = frame(&mut pty, 24, 80, |f| f.contains("Enterok"));
        assert!(
            done.contains("'probe-narrow'") && done.contains("Restartcoyote"),
            "the 80x24 save shows no result:\n{done}"
        );
        assert!(mcp_json(&guard).contains("probe-narrow"));
        key(&mut pty, b"\r");
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// The add only edits mcp.json, so it saves while a reply streams.
    #[test]
    fn a_save_mid_turn_writes_the_server() {
        use super::common::fake_llm::{Chunk, FakeLlm, Reply};
        let dir = fresh_config_dir("probe-mcp-add-midturn");
        let guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![
            Reply::Streamed(vec![
                Chunk::Text("part one ma9 ".to_string()),
                Chunk::WaitFor(release.clone()),
                Chunk::Text("reply done ma9".to_string()),
            ]),
            Reply::Text("spare ma9".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        let mut pty = start(&dir, 36, 120);
        let turn_at = pty.raw().len();
        pty.send(b"hello ma9\r").unwrap();
        wait_for_squeezed_after(&mut pty, "partonema9", turn_at, "the held stream");
        let _ = open_form(&mut pty, 36, 120);
        fill_stdio(&mut pty, "probe-mid", "echo", &[]);
        key(&mut pty, CTRL_S);
        let done = frame(&mut pty, 36, 120, |f| {
            f.contains("Enterok") || f.contains("Waitfor")
        });
        assert!(
            done.contains("'probe-mid'") && done.contains("Restartcoyote"),
            "a save mid-turn did not add the server:\n{done}"
        );
        assert!(
            mcp_json(&guard).contains("probe-mid"),
            "mcp.json lacks probe-mid"
        );
        key(&mut pty, b"\r");
        key(&mut pty, ESC);
        fs::write(&release, b"").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains("replydonema9"));
        quit_declining_save(&mut pty);
    }
}

mod mcp_popup_quoted_names_and_filter {
    //! The MCP servers pop-up with quoted names, the filter and a narrow
    //! terminal: a `c` line for a name with a space and a quote reaches
    //! that server when submitted, `a` on a remote server whose vault
    //! secret is missing reaches that server, `/` narrows the list, and
    //! the missing-secret refusal keeps its `v` action at 80x24.
    use std::fs;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const MCP_POPUP: &str = "MCPservers";
    const SECRET: &str = "K9_MISSING_SECRET";

    /// Boots the TUI on a config dir whose `mcp.json` holds `servers`,
    /// each a `(name, json body)` pair; `SECRET` is never set.
    fn boot(scenario: &str, servers: &[(&str, serde_json::Value)]) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: slash\n");
        let map: serde_json::Map<String, serde_json::Value> = servers
            .iter()
            .map(|(n, v)| (n.to_string(), v.clone()))
            .collect();
        let doc = serde_json::json!({ "mcpServers": map });
        fs::write(dir.join("mcp.json"), doc.to_string()).unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn plain() -> serde_json::Value {
        serde_json::json!({"type": "stdio", "command": "echo", "args": ["hi"]})
    }

    fn blocked_stdio() -> serde_json::Value {
        serde_json::json!({"type": "stdio", "command": "echo", "args": ["x"],
            "env": {"PROBE_VAR": format!("{{{{{SECRET}}}}}")}})
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn open(pty: &mut Pty, first: &str) -> String {
        pty.send(b"/mcp").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        let first = squeezed(first);
        frame(pty, 36, 120, |f| {
            f.contains(MCP_POPUP) && f.contains(&first)
        })
    }

    fn highlight(pty: &mut Pty, name: &str) -> String {
        let want = format!("│{}", squeezed(name));
        let mut seen = frame(pty, 36, 120, |f| f.contains(MCP_POPUP));
        for _ in 0..6 {
            if seen.contains(&want) {
                break;
            }
            key(pty, DOWN);
            seen = frame(pty, 36, 120, |f| f.contains(MCP_POPUP));
        }
        assert!(seen.contains(&want), "never highlighted {name:?}:\n{seen}");
        seen
    }

    /// `c` on a row whose name has a space and a quote puts a line in the
    /// composer that, once submitted as typed, reaches that same server.
    #[test]
    fn c_on_a_quoted_name_puts_a_line_that_reaches_that_server() {
        let name = "it's a srv";
        let (mut pty, _guard) = boot(
            "probe-mcp-delta-c",
            &[("alpha-srv", plain()), (name, blocked_stdio())],
        );
        let _ = open(&mut pty, "alpha-srv");
        let _ = highlight(&mut pty, name);
        key(&mut pty, b"c");
        let composed = frame(&mut pty, 36, 120, |f| !f.contains(MCP_POPUP));
        assert!(
            !composed.contains(MCP_POPUP) && composed.contains("it'sasrv"),
            "`c` did not put a line naming {name:?} in the composer:\n{composed}"
        );
        // Close any palette band the `/` line raised, then submit.
        key(&mut pty, ESC);
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b"\r");
        let ran = frame(&mut pty, 36, 120, |f| {
            f.contains(SECRET) || f.contains("not")
        });
        assert!(
            ran.contains("'it'sasrv'") && ran.contains(SECRET),
            "submitting the `c` line did not reach {name:?}:\n{composed}\n---\n{ran}"
        );
        quit_and_check(&mut pty);
    }

    /// `a` on a remote server runs the sign-in against that server even
    /// when its name has a space and a quote: the failure names it rather
    /// than an unknown server. The URL is a closed local port, so nothing
    /// leaves the machine.
    #[test]
    fn a_on_a_remote_server_with_a_quoted_name_reaches_that_server() {
        let name = "it's a db";
        let remote = serde_json::json!({"type": "http", "url": "http://127.0.0.1:1/mcp"});
        let (mut pty, _guard) = boot(
            "probe-mcp-delta-a",
            &[("alpha-srv", plain()), (name, remote)],
        );
        let _ = open(&mut pty, "alpha-srv");
        let row = highlight(&mut pty, name);
        assert!(
            row.contains("│asignin"),
            "no `a` sign-in action on a remote server:\n{row}"
        );
        key(&mut pty, b"a");
        let refused = frame(&mut pty, 36, 120, |f| {
            f.contains("✗") || !f.contains(MCP_POPUP)
        });
        assert!(
            refused.contains(MCP_POPUP)
                && refused.contains("✗")
                && refused.contains("127.0.0.1:1")
                && !refused.contains("notfound")
                && !refused.contains("notconfigured"),
            "the name reached `.mcp auth` mangled:\n{refused}"
        );
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// `/` (offered on the hint row) narrows the list to matching names.
    #[test]
    fn slash_filters_the_server_list() {
        let (mut pty, _guard) = boot(
            "probe-mcp-delta-filter",
            &[("alpha-srv", plain()), ("zulu-tool", plain())],
        );
        let first = open(&mut pty, "alpha-srv");
        assert!(
            first.contains("zulu-tool"),
            "both rows not listed:\n{first}"
        );
        key(&mut pty, b"/");
        pty.send(b"zulu").unwrap();
        let narrowed = frame(&mut pty, 36, 120, |f| !f.contains("alpha-srv"));
        assert!(
            narrowed.contains(MCP_POPUP)
                && narrowed.contains("zulu-tool")
                && !narrowed.contains("alpha-srv"),
            "`/zulu` did not narrow the list to zulu-tool:\n{narrowed}"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        quit_and_check(&mut pty);
    }

    /// At 80x24 (one pane at a time) the missing-secret refusal brings up
    /// the server's pane with its `v` action, the hint row stays whole,
    /// and `v` from there opens the vault.
    #[test]
    fn the_refusal_keeps_its_v_action_at_80x24() {
        let (mut pty, _guard) = boot(
            "probe-mcp-delta-80",
            &[("alpha-srv", plain()), ("vault-srv", blocked_stdio())],
        );
        pty.resize(24, 80).unwrap();
        pty.read_for(HOTKEY_GAP);
        pty.send(b"/mcp").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b"\r");
        let _ = frame(&mut pty, 24, 80, |f| {
            f.contains(MCP_POPUP) && f.contains("alpha-srv")
        });
        key(&mut pty, DOWN);
        let on_row = frame(&mut pty, 24, 80, |f| f.contains("▸○vault-srv"));
        assert!(
            on_row.contains("▸○vault-srv"),
            "never highlighted vault-srv:\n{on_row}"
        );
        key(&mut pty, b"e");
        let narrow = frame(&mut pty, 24, 80, |f| f.contains("✗") && f.contains("│vadd"));
        assert!(
            narrow.contains("✗") && narrow.contains(SECRET) && narrow.contains("│vadd"),
            "the refusal or its `v` action is gone at 80x24:\n{narrow}"
        );
        let hint = "↑↓move/filterEnteropencto composer?keysEscclose".replace(' ', ""); // debris-exempt: the arrows are the keys
        assert!(narrow.contains(&hint), "hint row cut at 80x24:\n{narrow}");
        key(&mut pty, b"v");
        let filtered = format!("/{SECRET}");
        let vault = frame(&mut pty, 24, 80, |f| {
            !f.contains(MCP_POPUP) && f.contains("Vault") && f.contains(&filtered)
        });
        assert!(
            !vault.contains(MCP_POPUP) && vault.contains(&filtered),
            "`v` from the pane did not open the vault filtered to the secret:\n{vault}"
        );
        // The first Esc clears the filter, the second closes the vault.
        key(&mut pty, ESC);
        let cleared = frame(&mut pty, 24, 80, |f| {
            f.contains("Vault") && !f.contains(&filtered)
        });
        assert!(
            cleared.contains("Vault") && !cleared.contains(&filtered),
            "the first Esc did not clear the vault's filter:\n{cleared}"
        );
        key(&mut pty, ESC);
        let closed = frame(&mut pty, 24, 80, |f| !f.contains("Vault"));
        assert!(
            !closed.contains("Vault"),
            "the second Esc did not close the vault:\n{closed}"
        );
        quit_and_check(&mut pty);
    }
}

mod models_popup {
    //! The Models pop-up as a first-time user meets it: a bare `.model`
    //! (or Alt+O o) opens a table of the chat models with a "Can" column,
    //! `/` filters it in the order the `.model ` completion offers, Enter
    //! switches to the chosen model, and `.model <id>` still switches at
    //! once without a pop-up.
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const EMPTY_COMPOSER: &str = "Typeapromptora.command";
    /// The pop-up's hint row, whitespace squeezed out.
    const HINT: &str = "\u{2191}\u{2193}move/filterEnteruse";
    const TITLE: &str = "\u{250c}Models";
    /// Chat models in config order, then an embedding model the table
    /// must leave out.
    const MODELS: &str = "\x20     - name: gamma-xl-p7m\n\
         \x20       max_input_tokens: 100000\n\
         \x20       reasoning_levels: [low, high]\n\
         \x20     - name: alpha-max-p7m\n\
         \x20       max_input_tokens: 100000\n\
         \x20     - name: max-alpha-p7m\n\
         \x20       max_input_tokens: 100000\n\
         \x20       supports_vision: true\n\
         \x20     - name: max-embed-p7m\n\
         \x20       type: embedding\n\
         \x20       max_input_tokens: 2048\n\
         \x20       default_chunk_size: 1000\n\
         \x20       max_batch_size: 100\n";
    const CHAT_IDS: [&str; 4] = [
        "dryrun:dry-model",
        "dryrun:gamma-xl-p7m",
        "dryrun:alpha-max-p7m",
        "dryrun:max-alpha-p7m",
    ];

    fn boot(scenario: &str, rows: u16, cols: u16) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_config(&dir, &format!("{MODELS}save_session: false\n"));
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(rows, cols).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    /// The ids of `ids` in the order a frame draws them.
    fn order_in(frame: &str, ids: &[&str]) -> Vec<String> {
        let mut hits: Vec<(usize, String)> = ids
            .iter()
            .filter_map(|id| frame.find(&squeezed(id)).map(|at| (at, id.to_string())))
            .collect();
        hits.sort();
        hits.into_iter().map(|(_, id)| id).collect()
    }

    /// A bare `.model` opens the pop-up over a cleared composer: every
    /// chat model, a "Can" header, no embedding model. Esc goes back to
    /// the composer with the model unchanged.
    #[test]
    fn a_bare_dot_model_opens_the_table_of_chat_models() {
        let (mut pty, _guard) = boot("probe-models-bare", 36, 120);
        pty.send(b".model\r").unwrap();
        let open = frame(&mut pty, 36, 120, |f| {
            f.contains(TITLE) && f.contains("max-alpha-p7m")
        });
        assert!(
            open.contains(TITLE),
            "a bare `.model` opened no Models pop-up:\n{open}"
        );
        for id in CHAT_IDS {
            let name = id.split(':').nth(1).unwrap();
            assert!(open.contains(name), "the table lacks {id}:\n{open}");
        }
        assert!(
            !open.contains("max-embed-p7m"),
            "the table lists an embedding model:\n{open}"
        );
        assert!(open.contains("Can"), "no Can column header:\n{open}");
        assert!(open.contains(HINT), "the hint row is not whole:\n{open}");
        assert!(
            !open.contains("Unknowncommand") && !open.contains("Usage:"),
            "the bare line also reached the REPL:\n{open}"
        );

        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains(TITLE)
        });
        assert!(
            back.contains(EMPTY_COMPOSER) && !back.contains(TITLE),
            "Esc did not close the pop-up back to the empty composer:\n{back}"
        );
        assert!(
            back.contains("dryrun:dry-model.nosession"),
            "closing the pop-up changed the model:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// Alt+O o opens the same pop-up; at 80x24 its hint row is whole.
    #[test]
    fn alt_o_o_opens_it_and_80_columns_keep_the_hint_row_whole() {
        let (mut pty, _guard) = boot("probe-models-alt-o", 24, 80);
        key(&mut pty, ALT_O);
        key(&mut pty, b"o");
        let open = frame(&mut pty, 24, 80, |f| {
            f.contains(TITLE) && f.contains("dry-model")
        });
        assert!(
            open.contains(TITLE),
            "Alt+O o opened no Models pop-up:\n{open}"
        );
        assert!(
            open.contains("\u{2191}\u{2193}move/filterEnteruse") && open.contains("Escclose"),
            "the hint row at 80 columns is cut:\n{open}"
        );
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 24, 80, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }

    /// `/` and a query narrow the table to the models the `.model `
    /// completion offers for the same query, in the same order.
    #[test]
    fn the_filter_matches_the_completion_order() {
        let (mut pty, _guard) = boot("probe-models-filter", 36, 120);
        pty.send(b".model max").unwrap();
        let palette = frame(&mut pty, 36, 120, |f| f.contains("max-alpha-p7m"));
        // `dryrun:dry-model` cannot match `max`; leave it out so the footer
        // that names it is not read as a row.
        let matching = &CHAT_IDS[1..];
        let completion = order_in(&palette, matching);
        assert!(
            completion.len() == 3,
            "the `.model max` completion does not offer the three matches:\n{palette}"
        );
        // Esc closes the palette; Ctrl+C then clears the draft.
        key(&mut pty, ESC);
        clear_any_draft(&mut pty);
        let _ = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));

        pty.send(b".model\r").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        key(&mut pty, b"/");
        pty.send(b"max").unwrap();
        let filtered = frame(&mut pty, 36, 120, |f| {
            f.contains("/max") && f.contains("3of4")
        });
        assert!(
            filtered.contains("3of4"),
            "`max` does not narrow the table to its three matches:\n{filtered}"
        );
        let popup = order_in(&filtered, matching);
        assert_eq!(
            popup, completion,
            "the pop-up filter order differs from the completion:\npopup:\n{filtered}\ncompletion:\n{palette}"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        quit_declining_save(&mut pty);
    }

    /// Enter on a filtered row closes the pop-up and switches to that
    /// model, as `.model <id>` would.
    #[test]
    fn enter_switches_to_the_chosen_model() {
        let (mut pty, _guard) = boot("probe-models-enter", 36, 120);
        pty.send(b".model\r").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        key(&mut pty, b"/");
        pty.send(b"gamma").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| {
            f.contains("gamma-xl-p7m") && !f.contains("alpha-max-p7m")
        });
        // The first Enter hands the keys back from the filter to the list.
        key(&mut pty, b"\r");
        key(&mut pty, b"\r");
        let after = frame(&mut pty, 36, 120, |f| {
            !f.contains(TITLE) && f.contains("dryrun:gamma-xl-p7m.nosession")
        });
        assert!(
            !after.contains(TITLE) && after.contains("dryrun:gamma-xl-p7m.nosession"),
            "Enter did not close the pop-up and switch the footer's model:\n{after}"
        );
        quit_declining_save(&mut pty);
    }

    /// A query that matches nothing leaves an empty table; Enter on it
    /// switches nothing and the pop-up still closes.
    #[test]
    fn enter_on_an_empty_filter_switches_nothing() {
        let (mut pty, _guard) = boot("probe-models-empty", 36, 120);
        pty.send(b".model\r").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        key(&mut pty, b"/");
        pty.send(b"zzqqj").unwrap();
        let empty = frame(&mut pty, 36, 120, |f| f.contains("/zzqqj"));
        for id in CHAT_IDS {
            let name = id.split(':').nth(1).unwrap();
            assert!(
                !empty.contains(&format!("dryrun:{name}"))
                    || empty.contains(&format!("current{id}")),
                "a model row survived a query matching nothing:\n{empty}"
            );
        }
        key(&mut pty, b"\r");
        key(&mut pty, b"\r");
        let still = frame(&mut pty, 36, 120, |f| f.contains("dryrun:dry-model"));
        assert!(
            still.contains("dryrun:dry-model.nosession"),
            "Enter on an empty table changed the model:\n{still}"
        );
        for _ in 0..3 {
            let at = repaint_in_place(&mut pty);
            if !squeezed(&since(&pty, at)).contains(TITLE) {
                break;
            }
            key(&mut pty, ESC);
        }
        let back = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        assert!(
            back.contains(EMPTY_COMPOSER) && !back.contains(TITLE),
            "Esc did not get back to the composer:\n{back}"
        );
        let transcript = quit_and_check(&mut pty);
        assert!(!transcript.contains("panicked"), "{transcript}");
    }

    /// `?` inside the pop-up lists the keys it binds.
    #[test]
    fn question_mark_lists_the_popup_keys() {
        let (mut pty, _guard) = boot("probe-models-help", 36, 120);
        pty.send(b".model\r").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        key(&mut pty, b"?");
        let help = frame(&mut pty, 36, 120, |f| f.contains("Keys"));
        for (label, what) in [("Enter", "Enter"), ("/", "the filter key")] {
            assert!(help.contains(label), "the key help lacks {what}:\n{help}");
        }
        assert!(
            help.to_lowercase().contains("model"),
            "the key help says nothing about the model choice:\n{help}"
        );
        for _ in 0..3 {
            key(&mut pty, ESC);
        }
        let _ = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }

    /// `.model <id>` with an argument still switches at once, with no
    /// pop-up.
    #[test]
    fn dot_model_with_an_id_switches_without_a_popup() {
        let (mut pty, _guard) = boot("probe-models-arg", 36, 120);
        pty.send(b".model dryrun:alpha-max-p7m\r").unwrap();
        let after = frame(&mut pty, 36, 120, |f| {
            f.contains("dryrun:alpha-max-p7m.nosession")
        });
        assert!(
            after.contains("dryrun:alpha-max-p7m.nosession") && !after.contains(TITLE),
            "`.model <id>` did not switch at once without a pop-up:\n{after}"
        );
        quit_and_check(&mut pty);
    }

    /// With `command_prefix: both`, a bare `/model` (the slash spelling)
    /// opens the same pop-up.
    #[test]
    fn a_bare_slash_model_opens_the_popup() {
        let dir = fresh_config_dir("probe-models-slash");
        let _guard = TempDirGuard(dir.clone());
        write_config(
            &dir,
            &format!("{MODELS}save_session: false\ncommand_prefix: both\n"),
        );
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        pty.send(b"/model\r").unwrap();
        let open = frame(&mut pty, 36, 120, |f| {
            f.contains(TITLE) && f.contains("max-alpha-p7m")
        });
        assert!(
            open.contains(TITLE) && open.contains("gamma-xl-p7m"),
            "a bare `/model` opened no Models pop-up:\n{open}"
        );
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }

    /// The "Can" column carries the `/model` glyphs: the vision model
    /// shows the eye, a model with reasoning levels lists them.
    #[test]
    fn the_can_column_shows_the_model_glyphs() {
        let (mut pty, _guard) = boot("probe-models-glyphs", 36, 120);
        pty.send(b".model\r").unwrap();
        let open = frame(&mut pty, 36, 120, |f| {
            f.contains(TITLE) && f.contains("max-alpha-p7m")
        });
        let row = open
            .split("max-alpha-p7m")
            .nth(1)
            .map(|rest| rest.chars().take(40).collect::<String>())
            .unwrap_or_default();
        assert!(
            row.contains('\u{1f441}'),
            "the vision model's row has no eye glyph:\n{open}"
        );
        let gamma = open
            .split("gamma-xl-p7m")
            .nth(1)
            .map(|rest| rest.chars().take(60).collect::<String>())
            .unwrap_or_default();
        assert!(
            gamma.contains("low") && gamma.contains("high"),
            "the reasoning model's row lacks its levels:\n{open}"
        );
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }

    /// `c` on a row closes the pop-up and leaves `.model <id>` in the
    /// composer without running it.
    #[test]
    fn c_puts_the_model_line_in_the_composer() {
        let (mut pty, _guard) = boot("probe-models-c", 36, 120);
        pty.send(b".model\r").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        key(&mut pty, b"/");
        pty.send(b"alpha-max").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains("1of4"));
        key(&mut pty, b"\r");
        key(&mut pty, b"c");
        let after = frame(&mut pty, 36, 120, |f| {
            !f.contains(TITLE) && f.contains(".modeldryrun:alpha-max-p7m")
        });
        assert!(
            !after.contains(TITLE) && after.contains(".modeldryrun:alpha-max-p7m"),
            "`c` did not put `.model dryrun:alpha-max-p7m` in the composer:\n{after}"
        );
        assert!(
            after.contains("dryrun:dry-model.nosession"),
            "`c` ran the switch instead of only filling the composer:\n{after}"
        );
        // Esc closes the completion palette the draft opened; the draft is
        // then cleared on the way out.
        key(&mut pty, ESC);
        quit_declining_save(&mut pty);
    }

    /// Enter while a reply streams does not switch the model under the
    /// running turn: the action says "Wait for the reply to finish".
    #[test]
    fn enter_mid_turn_leaves_the_running_turn_on_its_model() {
        use super::common::fake_llm::{Chunk, FakeLlm, Reply};
        let dir = fresh_config_dir("probe-models-midturn");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![
            Reply::Streamed(vec![
                Chunk::Text("part one mm7 ".to_string()),
                Chunk::WaitFor(release.clone()),
                Chunk::Text("reply done mm7".to_string()),
            ]),
            Reply::Text("spare mm7".to_string()),
        ]);
        write_fake_llm_config(&dir, &fake);
        let path = dir.join("config.yaml");
        let config = std::fs::read_to_string(&path).unwrap().replace(
            "      - name: fake-model\n",
            "      - name: fake-other\n        max_input_tokens: 100000\n      - name: fake-model\n",
        );
        std::fs::write(&path, config).unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);

        let turn_at = pty.raw().len();
        pty.send(b"hello mm7\r").unwrap();
        wait_for_squeezed_after(&mut pty, "partonemm7", turn_at, "the held stream");
        key(&mut pty, ALT_O);
        key(&mut pty, b"o");
        let open = frame(&mut pty, 36, 120, |f| {
            f.contains(TITLE) && f.contains("fake-other")
        });
        assert!(
            open.contains(TITLE),
            "Alt+O o mid-turn opened no pop-up:\n{open}"
        );
        key(&mut pty, b"/");
        pty.send(b"other").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains("/other"));
        key(&mut pty, b"\r");
        key(&mut pty, b"\r");
        let during = frame(&mut pty, 36, 120, |f| f.contains("Waitforthereplytofinish"));
        assert!(
            !during.contains("fake:fake-other.nosession"),
            "the model switched under the running turn:\n{during}"
        );
        assert!(
            during.contains("Waitforthereplytofinish") && during.contains(TITLE),
            "Enter mid-turn did not stay in the pop-up with the wait reason:\n{during}"
        );
        std::fs::write(&release, b"").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains("yourturn"));
        for _ in 0..2 {
            let at = repaint_in_place(&mut pty);
            if !squeezed(&since(&pty, at)).contains(TITLE) {
                break;
            }
            key(&mut pty, ESC);
        }
        wait_for_squeezed_after(&mut pty, "replydonemm7", turn_at, "the reply");
        let end = frame(&mut pty, 36, 120, |f| f.contains("nosession"));
        assert!(
            end.contains("fake:fake-model.nosession"),
            "the blocked switch still changed the model:\n{end}"
        );
        let transcript = quit_declining_save(&mut pty);
        assert!(!transcript.contains("panicked"), "{transcript}");
    }
}

mod chart_hint_never_stored {
    //! The chart hint rides on each request only: a session saved after a
    //! hinted turn holds no hint, and resuming it in a fresh process sends
    //! the hint once, in a single system message, so it never doubles.
    use std::fs;
    use std::time::Duration;

    use super::common::fake_llm::{FakeLlm, Reply};
    use super::common::tui_harness::*;

    const CONFIG: &str = "ui: tui\ntui_chart_hint: true\n";

    fn role_texts(body: &str) -> Vec<(String, String)> {
        let json: serde_json::Value = serde_json::from_str(body).unwrap();
        json["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                let content = match &m["content"] {
                    serde_json::Value::String(s) => s.clone(),
                    other => other.to_string(),
                };
                (m["role"].as_str().unwrap_or("").to_string(), content)
            })
            .collect()
    }

    fn hint_count(body: &str) -> usize {
        body.matches("```chart").count()
    }

    #[test]
    fn a_saved_session_holds_no_hint_and_a_resumed_one_sends_it_once() {
        let dir = fresh_config_dir("probe-hint-stored");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![
            Reply::Text("first reply h7s".to_string()),
            Reply::Text("second reply h7s".to_string()),
            Reply::Text("resumed reply h7s".to_string()),
        ]);
        write_fake_llm_config_with(&dir, &fake, CONFIG);

        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let at = pty.raw().len();
        pty.send(b".session kept-h7s\r").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "entered session kept-h7s",
            at,
            "the enter divider",
        );
        fake_exchange(&mut pty, "first line h7s", "first reply h7s");
        fake_exchange(&mut pty, "second line h7s", "second reply h7s");
        pty.send(b".save session\r").unwrap();
        pty.read_for(Duration::from_millis(1500));
        quit_declining_save(&mut pty);

        let saved: Vec<_> = walk(&dir)
            .into_iter()
            .filter(|p| p.display().to_string().contains("kept-h7s"))
            .collect();
        assert!(!saved.is_empty(), "no saved file for session kept-h7s");
        for path in &saved {
            let text = fs::read_to_string(path).unwrap_or_default();
            assert!(
                text.contains("second line h7s"),
                "{} does not hold the conversation:\n{text}",
                path.display()
            );
            assert_eq!(
                hint_count(&text),
                0,
                "the chart hint was stored in {}:\n{text}",
                path.display()
            );
        }

        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        let at = pty.raw().len();
        pty.send(b".session kept-h7s\r").unwrap();
        wait_for_squeezed_after(&mut pty, "second reply h7s", at, "the restored history");
        fake_exchange(&mut pty, "resumed line h7s", "resumed reply h7s");
        quit_declining_save(&mut pty);

        let bodies = fake.bodies();
        assert_eq!(bodies.len(), 3, "{bodies:#?}");
        for (n, body) in bodies.iter().enumerate() {
            assert_eq!(hint_count(body), 1, "request {n} hint count:\n{body}");
            let systems: Vec<_> = role_texts(body)
                .into_iter()
                .filter(|(role, _)| role == "system")
                .collect();
            assert_eq!(
                systems.len(),
                1,
                "request {n} system messages: {systems:#?}"
            );
            assert!(
                systems[0].1.contains("```chart"),
                "request {n}: {systems:#?}"
            );
        }
        let last = &bodies[2];
        for text in ["first line h7s", "second reply h7s", "resumed line h7s"] {
            assert!(
                last.contains(text),
                "the resumed request lacks {text:?}:\n{last}"
            );
        }
    }
}

mod tools_popup {
    //! The Tools pop-up as a first-time user meets it: a bare `/tool` (or
    //! Alt+O t) opens every tool with its on/off box, grouped by source,
    //! with a note on tools that are on through an alias. Space toggles the
    //! highlighted tool and the row stays flipped when the pop-up is opened
    //! again; Space on a tool that is on only through an alias shows the
    //! refusal in the pane and changes nothing. The footer names the layer
    //! a toggle writes to.
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const TITLE: &str = "\u{250c}Tools";
    const EMPTY_COMPOSER: &str = "Typeapromptora";
    const TOOL: &str = "#!/usr/bin/env bash\n\
         \n\
         # @describe A probe tool that does nothing.\n\
         \n\
         # @env LLM_OUTPUT=/dev/stdout The output path\n\
         \n\
         main() {\n\
         \x20   echo ok >> \"$LLM_OUTPUT\"\n\
         }\n";

    /// Four bash tools: `probe_a` and `probe_b` are on through the alias
    /// `probeset`, `probe_c` is on by name and `probe_d` is off.
    fn boot(scenario: &str, rows: u16, cols: u16) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_config(
            &dir,
            "save_session: false\n\
             function_calling_support: true\n\
             command_prefix: both\n\
             mapping_tools:\n\
             \x20 probeset: 'probe_a,probe_b'\n\
             enabled_tools: probeset,probe_c\n",
        );
        for name in ["probe_a", "probe_b", "probe_c", "probe_d"] {
            write_tool(&dir, &format!("{name}.sh"), TOOL);
        }
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(rows, cols).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn open_with_bare_tool(pty: &mut Pty, rows: u16, cols: u16) -> String {
        pty.send(b"/tool").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        let _ = frame(pty, rows, cols, |f| {
            f.contains(TITLE) && f.contains("Built-in")
        });
        narrow_to_probe(pty, rows, cols)
    }

    /// The shipped tools outnumber the screen; `/probe` narrows the list
    /// to the fixture tools and the alias, and Enter hands the keys back
    /// to the list.
    fn narrow_to_probe(pty: &mut Pty, rows: u16, cols: u16) -> String {
        key(pty, b"/");
        pty.send(b"probe").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        frame(pty, rows, cols, |f| {
            f.contains(TITLE) && f.contains("probe_d")
        })
    }

    /// Esc clears the filter, a second Esc closes the pop-up.
    fn close(pty: &mut Pty) {
        key(pty, ESC);
        key(pty, ESC);
        let _ = frame(pty, 36, 120, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains(TITLE)
        });
    }

    /// The list row of `name` with its box, squeezed: `[x]name` or `[ ]name`.
    fn row_state(frame: &str, name: &str) -> Option<bool> {
        let on = frame.contains(&format!("[x]{name}"));
        let off = frame.contains(&format!("[]{name}"));
        match (on, off) {
            (true, false) => Some(true),
            (false, true) => Some(false),
            _ => None,
        }
    }

    /// Moves the highlight down until the detail pane heads with `name`.
    fn highlight(pty: &mut Pty, rows: u16, cols: u16, name: &str) -> String {
        let mut seen = frame(pty, rows, cols, |f| f.contains(TITLE));
        for _ in 0..12 {
            if seen.contains(&format!("\u{2502}{name}")) {
                return seen;
            }
            key(pty, DOWN);
            seen = frame(pty, rows, cols, |f| f.contains(TITLE));
        }
        panic!("the highlight never reached {name}:\n{seen}");
    }

    /// A bare `/tool` opens the pop-up over a cleared composer with every
    /// tool, its box, the source groups and the via-alias note; nothing
    /// reaches the REPL. Esc goes back to the empty composer.
    #[test]
    fn a_bare_slash_tool_opens_every_tool_grouped_with_the_alias_note() {
        let (mut pty, _guard) = boot("probe-tools-bare", 36, 120);
        let open = open_with_bare_tool(&mut pty, 36, 120);
        assert!(
            open.contains(TITLE),
            "a bare `/tool` opened no pop-up:\n{open}"
        );
        assert_eq!(row_state(&open, "probe_a"), Some(true), "{open}");
        assert_eq!(row_state(&open, "probe_b"), Some(true), "{open}");
        assert_eq!(row_state(&open, "probe_c"), Some(true), "{open}");
        assert_eq!(row_state(&open, "probe_d"), Some(false), "{open}");
        assert!(
            open.contains("probeset"),
            "the alias has no row of its own:\n{open}"
        );
        assert!(
            open.contains("Aliases") && open.contains("Built-in"),
            "the rows are not grouped by source:\n{open}"
        );
        assert!(
            open.contains("viaaliasprobeset") || open.contains("viaalias'probeset'"),
            "the tools on through the alias carry no via-alias note:\n{open}"
        );
        assert!(
            open.contains("global"),
            "the pop-up does not name the layer a toggle writes to:\n{open}"
        );
        assert!(
            !open.contains("Unknowncommand") && !open.contains("Usage:"),
            "the bare line also reached the REPL:\n{open}"
        );

        key(&mut pty, ESC);
        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains(TITLE)
        });
        assert!(
            back.contains(EMPTY_COMPOSER) && !back.contains(TITLE),
            "Esc did not close the pop-up back to the empty composer:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// Alt+O t opens the same pop-up; at 80x24 its hint row is whole.
    #[test]
    fn alt_o_t_opens_it_and_80_columns_keep_the_hint_row_whole() {
        let (mut pty, _guard) = boot("probe-tools-alt-o", 24, 80);
        key(&mut pty, ALT_O);
        key(&mut pty, b"t");
        let open = frame(&mut pty, 24, 80, |f| {
            f.contains(TITLE) && f.contains("Built-in")
        });
        assert!(
            open.contains(TITLE),
            "Alt+O t opened no Tools pop-up:\n{open}"
        );
        assert!(
            open.contains("Escclose"),
            "the hint row at 80 columns is cut:\n{open}"
        );
        key(&mut pty, b"?");
        let help = frame(&mut pty, 24, 80, |f| f.contains("\u{250c}Keys"));
        assert!(
            help.contains("\u{250c}Keys"),
            "`?` in the pop-up opened no key help:\n{help}"
        );
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 24, 80, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }

    /// Space on an off tool turns it on and the row shows it; closing and
    /// opening the pop-up again keeps it on; Space again turns it off.
    #[test]
    fn space_flips_a_plain_tool_and_the_row_stays_flipped_after_reopening() {
        let (mut pty, _guard) = boot("probe-tools-toggle", 36, 120);
        let _ = open_with_bare_tool(&mut pty, 36, 120);
        let _ = highlight(&mut pty, 36, 120, "probe_d");
        key(&mut pty, b" ");
        let on = frame(&mut pty, 36, 120, |f| row_state(f, "probe_d") == Some(true));
        assert_eq!(
            row_state(&on, "probe_d"),
            Some(true),
            "Space did not turn 'probe_d' on:\n{on}"
        );
        assert_eq!(row_state(&on, "probe_c"), Some(true), "{on}");

        close(&mut pty);
        // The toggle reaches the next request: `.info tools` now names it.
        pty.send(b".info tools\r").unwrap();
        let info = frame(&mut pty, 36, 120, |f| {
            !f.contains(TITLE) && f.contains("probe_d")
        });
        assert!(
            info.contains("probe_d") && info.contains("probe_c"),
            "`.info tools` does not list the tool turned on in the pop-up:\n{info}"
        );
        let reopened = open_with_bare_tool(&mut pty, 36, 120);
        assert_eq!(
            row_state(&reopened, "probe_d"),
            Some(true),
            "'probe_d' is off again after reopening:\n{reopened}"
        );

        let _ = highlight(&mut pty, 36, 120, "probe_d");
        key(&mut pty, b" ");
        let off = frame(&mut pty, 36, 120, |f| {
            row_state(f, "probe_d") == Some(false)
        });
        assert_eq!(
            row_state(&off, "probe_d"),
            Some(false),
            "a second Space did not turn 'probe_d' off:\n{off}"
        );
        close(&mut pty);
        quit_and_check(&mut pty);
    }

    /// Space on a tool that is on only through the alias shows the
    /// refusal in the pane, names the alias, and leaves the row on.
    #[test]
    fn space_on_a_tool_on_through_the_alias_shows_the_refusal_in_the_pane() {
        let (mut pty, _guard) = boot("probe-tools-alias", 36, 120);
        let _ = open_with_bare_tool(&mut pty, 36, 120);
        let _ = highlight(&mut pty, 36, 120, "probe_a");
        key(&mut pty, b" ");
        let refused = frame(&mut pty, 36, 120, |f| f.contains("Disablethealias"));
        assert!(
            refused.contains(TITLE)
                && refused.contains("Tool'probe_a'isenabledviaan")
                && refused.contains("Disablethealias"),
            "the alias refusal is not shown in the pane:\n{refused}"
        );
        assert_eq!(
            row_state(&refused, "probe_a"),
            Some(true),
            "the refused toggle changed the row:\n{refused}"
        );
        close(&mut pty);
        quit_and_check(&mut pty);
    }

    /// With a session open the footer names the session as the layer.
    #[test]
    fn with_a_session_open_the_popup_names_the_session_layer() {
        let (mut pty, _guard) = boot("probe-tools-layer", 36, 120);
        pty.send(b".session probe-s1\r").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains("probe-s1"));
        let open = open_with_bare_tool(&mut pty, 36, 120);
        assert!(
            open.contains("session'probe-s1'"),
            "the pop-up does not name the session layer:\n{open}"
        );
        close(&mut pty);
        quit_declining_save(&mut pty);
    }

    /// `/tool` with arguments is the REPL command, not the pop-up: it
    /// turns the tool on and says so, and the pop-up opened after it shows
    /// the row on.
    #[test]
    fn slash_tool_with_arguments_runs_the_command_and_the_popup_shows_it() {
        let (mut pty, _guard) = boot("probe-tools-args", 36, 120);
        let at = pty.raw().len();
        pty.send(b"/tool enable probe_d\r").unwrap();
        let said = wait_for_squeezed_after(
            &mut pty,
            "tool'probe_d'",
            at,
            "the report of `/tool enable probe_d`",
        );
        let said = squeezed(&said);
        assert!(
            said.contains("Enabledtool'probe_d'") && !said.contains(TITLE),
            "`/tool enable probe_d` did not run as the command:\n{said}"
        );
        let open = open_with_bare_tool(&mut pty, 36, 120);
        assert_eq!(
            row_state(&open, "probe_d"),
            Some(true),
            "the pop-up does not show the tool the command turned on:\n{open}"
        );
        close(&mut pty);
        quit_and_check(&mut pty);
    }

    /// While the model is still replying, Space on a tool shows why it
    /// cannot run and changes nothing; once the reply ends, Space in the
    /// same open pop-up flips the row.
    #[test]
    fn space_during_a_reply_is_refused_with_the_reason_and_works_after_it() {
        use super::common::fake_llm::{Chunk, FakeLlm, Reply};
        let dir = fresh_config_dir("probe-tools-mid-turn");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![Reply::Streamed(vec![
            Chunk::Text("part one tq7 ".to_string()),
            Chunk::WaitFor(release.clone()),
            Chunk::Text("reply done tq7".to_string()),
        ])]);
        write_fake_llm_config_with(
            &dir,
            &fake,
            "command_prefix: both\n\
             mapping_tools:\n\
             \x20 probeset: 'probe_a,probe_b'\n\
             enabled_tools: probeset,probe_c\n",
        );
        for name in ["probe_a", "probe_b", "probe_c", "probe_d"] {
            write_tool(&dir, &format!("{name}.sh"), TOOL);
        }
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);

        let turn_at = pty.raw().len();
        pty.send(b"hold prompt tq7\r").unwrap();
        wait_for_squeezed_after(&mut pty, "part one tq7", turn_at, "the held stream");

        key(&mut pty, ALT_O);
        key(&mut pty, b"t");
        let _ = frame(&mut pty, 36, 120, |f| {
            f.contains(TITLE) && f.contains("Built-in")
        });
        let _ = narrow_to_probe(&mut pty, 36, 120);
        let _ = highlight(&mut pty, 36, 120, "probe_d");
        key(&mut pty, b" ");
        let blocked = frame(&mut pty, 36, 120, |f| f.contains("Waitforthereplytofinish"));
        assert!(
            blocked.contains(TITLE) && blocked.contains("Waitforthereplytofinish"),
            "Space during the reply shows no reason:\n{blocked}"
        );
        assert_eq!(
            row_state(&blocked, "probe_d"),
            Some(false),
            "Space during the reply changed the row:\n{blocked}"
        );

        std::fs::write(&release, b"").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| {
            !f.contains("Waitforthereplytofinish")
        });
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b" ");
        let on = frame(&mut pty, 36, 120, |f| row_state(f, "probe_d") == Some(true));
        assert_eq!(
            row_state(&on, "probe_d"),
            Some(true),
            "Space after the reply ended did not turn 'probe_d' on:\n{on}"
        );
        close(&mut pty);
        quit_and_check(&mut pty);
    }
}

mod skills_popup {
    //! The Skills pop-up as a first-time user meets it from a bare
    //! `.skill`: installed skills with workspace ones first, each with its
    //! description and what loading it grants; Enter or Space loads and
    //! unloads with the pop-up staying open, which `.skill loaded` confirms
    //! from outside the pop-up; a skill the context does not allow shows
    //! why; and while a reply runs, loading waits for it.
    use std::fs;
    use std::path::Path;

    use super::common::fake_llm::{Chunk, FakeLlm, Reply};
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const TITLE: &str = "\u{250c}Skills";
    const EMPTY_COMPOSER: &str = "Typeapromptora.command";
    const ALT_O: &[u8] = b"\x1bo";

    /// Installs `name` under `root/skills/<name>/SKILL.md`.
    fn install(root: &Path, name: &str, description: &str, tools: &str) {
        let at = root.join("skills").join(name);
        fs::create_dir_all(&at).unwrap();
        let tools = if tools.is_empty() {
            String::new()
        } else {
            format!("enabled_tools: {tools}\n")
        };
        fs::write(
            at.join("SKILL.md"),
            format!("---\ndescription: {description}\n{tools}---\nBody of {name}.\n"),
        )
        .unwrap();
    }

    fn boot_in(dir: &Path) -> Pty {
        let mut pty = spawn_tui(dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        pty
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn open_with_bare_skill(pty: &mut Pty, expect: &str) -> String {
        pty.send(b".skill").unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        let expect = squeezed(expect);
        frame(pty, 36, 120, |f| f.contains(TITLE) && f.contains(&expect))
    }

    fn close(pty: &mut Pty) {
        key(pty, ESC);
        let back = frame(pty, 36, 120, |f| !f.contains(TITLE));
        assert!(
            !back.contains(TITLE),
            "Esc did not close the pop-up:\n{back}"
        );
    }

    /// Runs `.skill loaded` and returns what it printed.
    fn loaded(pty: &mut Pty, expect: &str) -> String {
        let from = pty.raw().len();
        pty.send(b".skill loaded\r").unwrap();
        wait_for_squeezed_after(pty, expect, from, "`.skill loaded`")
    }

    /// Bare `.skill` opens the pop-up (it does not scaffold a skill):
    /// the workspace skill sorts before the global one even though its
    /// name sorts after, each row says where it comes from, the highlighted
    /// skill's description and granted tools are in the detail pane, and
    /// the hint row is whole at 120 and at 80 columns.
    #[test]
    fn bare_skill_lists_workspace_first_with_description_and_grants() {
        let dir = fresh_config_dir("probe-skills-list");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        install(&dir, "aa-glob-q4", "Global probe skill q4", "fs_read");
        install(
            &dir.join(".coyote"),
            "zz-work-q4",
            "Workspace probe skill q4",
            "fs_ls",
        );
        let mut pty = boot_in(&dir);
        // After boot: startup installs the built-in skills.
        let files_before = walk(&dir);
        let open = open_with_bare_skill(&mut pty, "aa-glob-q4");
        assert!(
            open.contains("zz-work-q4") && open.contains("aa-glob-q4"),
            "bare .skill did not list both skills:\n{open}"
        );
        let ws = open.find("zz-work-q4workspace").expect(&open);
        let gl = open.find("aa-glob-q4global").expect(&open);
        assert!(ws < gl, "the workspace skill is not listed first:\n{open}");
        assert!(
            open.contains("Workspaceprobeskillq4") && open.contains("fs_ls"),
            "the first row's description and grants are not shown:\n{open}"
        );
        key(&mut pty, DOWN);
        let second = frame(&mut pty, 36, 120, |f| f.contains("fs_read"));
        assert!(
            second.contains("Globalprobeskillq4") && second.contains("fs_read"),
            "the global skill's description and grants are not shown:\n{second}"
        );
        let hint = squeezed("Enter load/unload  ? keys  Esc close");
        assert!(second.contains(&hint), "hint row cut at 120:\n{second}");
        // Folded at 80 columns, Enter opens the detail and Space toggles.
        let hint = squeezed("Space load/unload  ? keys  Esc close");
        let narrow = frame(&mut pty, 24, 80, |f| f.contains(TITLE));
        assert!(narrow.contains(&hint), "hint row cut at 80:\n{narrow}");
        let _ = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        close(&mut pty);
        assert!(
            new_files_named(&dir, &files_before, "SKILL.md").is_empty(),
            "bare .skill scaffolded a skill file"
        );
        quit_and_check(&mut pty);
    }

    /// Enter loads the highlighted skill and the pop-up stays open showing
    /// it loaded; `.skill loaded` lists it; Enter in a reopened pop-up
    /// unloads it and `.skill loaded` then lists none.
    #[test]
    fn enter_loads_then_unloads_round_trip() {
        let dir = fresh_config_dir("probe-skills-roundtrip");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        install(&dir.join(".coyote"), "rt-skill-q4", "Round trip q4", "");
        let mut pty = boot_in(&dir);
        let _ = open_with_bare_skill(&mut pty, "rt-skill-q4");
        key(&mut pty, b"\r");
        let on = frame(&mut pty, 36, 120, |f| f.contains("1loaded"));
        assert!(
            on.contains(TITLE) && on.contains("1loaded"),
            "Enter did not load the skill with the pop-up open:\n{on}"
        );
        close(&mut pty);
        let listed = loaded(&mut pty, "Loaded skills: \u{2022} rt-skill-q4");
        assert!(
            squeezed(&listed).contains("Loadedskills:\u{2022}rt-skill-q4"),
            "`.skill loaded` does not list the loaded skill:\n{listed}"
        );
        let _ = open_with_bare_skill(&mut pty, "rt-skill-q4");
        key(&mut pty, b"\r");
        let off = frame(&mut pty, 36, 120, |f| f.contains("0loaded"));
        assert!(
            off.contains(TITLE) && off.contains("0loaded"),
            "Enter did not unload the skill with the pop-up open:\n{off}"
        );
        close(&mut pty);
        let _ = loaded(&mut pty, "No skills loaded.");
        quit_and_check(&mut pty);
    }

    /// Space loads the highlighted skill like Enter.
    #[test]
    fn space_loads_the_skill() {
        let dir = fresh_config_dir("probe-skills-space");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        install(&dir.join(".coyote"), "sp-skill-q4", "Space q4", "");
        let mut pty = boot_in(&dir);
        let _ = open_with_bare_skill(&mut pty, "sp-skill-q4");
        key(&mut pty, b" ");
        let on = frame(&mut pty, 36, 120, |f| f.contains("1loaded"));
        assert!(
            on.contains("1loaded"),
            "Space did not load the skill:\n{on}"
        );
        close(&mut pty);
        let listed = loaded(&mut pty, "Loaded skills: \u{2022} sp-skill-q4");
        assert!(squeezed(&listed).contains("Loadedskills:"), "{listed}");
        quit_and_check(&mut pty);
    }

    /// A skill outside `enabled_skills` is shown with the reason it cannot
    /// load, on its row and on the Enter action, and Enter on it loads
    /// nothing.
    #[test]
    fn a_skill_the_context_does_not_allow_shows_why_and_does_not_load() {
        let dir = fresh_config_dir("probe-skills-disallowed");
        let _guard = TempDirGuard(dir.clone());
        write_config(&dir, "save_session: false\nenabled_skills: ok-skill-q4\n");
        install(&dir.join(".coyote"), "no-skill-q4", "Blocked q4", "");
        install(&dir.join(".coyote"), "ok-skill-q4", "Allowed q4", "");
        let mut pty = boot_in(&dir);
        let open = open_with_bare_skill(&mut pty, "ok-skill-q4");
        let row = open
            .split('│')
            .find(|cell| cell.contains("no-skill-q4workspace"))
            .unwrap_or_default()
            .to_string();
        assert!(
            row.contains("notenabled") && !row.contains("Blockedq4"),
            "the disallowed row does not give its reason:\n{open}"
        );
        let mut on_row = open.clone();
        for _ in 0..3 {
            if on_row.contains("▸⊘no-skill-q4") {
                break;
            }
            key(&mut pty, DOWN);
            on_row = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        }
        assert!(
            on_row.contains("▸⊘no-skill-q4"),
            "never highlighted it:\n{on_row}"
        );
        assert!(
            on_row.contains("load:notenabled"),
            "the Enter action does not carry the reason:\n{on_row}"
        );
        key(&mut pty, b"\r");
        let after = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        assert!(
            after.contains("0loaded"),
            "Enter loaded a disallowed skill:\n{after}"
        );
        close(&mut pty);
        let _ = loaded(&mut pty, "No skills loaded.");
        quit_and_check(&mut pty);
    }

    /// While a reply runs, the pop-up (opened with Alt+O k) shows the load
    /// action waiting for the reply and Enter loads nothing; once the
    /// reply ends the same pop-up loads the skill.
    #[test]
    fn loading_waits_for_a_running_reply() {
        let dir = fresh_config_dir("probe-skills-turn");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![Reply::Streamed(vec![
            Chunk::Text("held part sk4 ".to_string()),
            Chunk::WaitFor(release.clone()),
            Chunk::Text("reply done sk4".to_string()),
        ])]);
        write_fake_llm_config(&dir, &fake);
        install(&dir.join(".coyote"), "tn-skill-q4", "Turn q4", "");
        let mut pty = boot_in(&dir);
        let sent = pty.raw().len();
        pty.send(b"hello sk4\r").unwrap();
        wait_for_squeezed_after(&mut pty, "held part sk4", sent, "the held stream");
        key(&mut pty, ALT_O);
        key(&mut pty, b"k");
        let open = frame(&mut pty, 36, 120, |f| {
            f.contains(TITLE) && f.contains("tn-skill-q4")
        });
        assert!(
            open.contains(TITLE),
            "Alt+O k did not open the pop-up:\n{open}"
        );
        assert!(
            open.contains("Waitforthereplytofinish"),
            "the load action does not wait for the reply:\n{open}"
        );
        key(&mut pty, b"\r");
        let still = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        assert!(
            still.contains("0loaded"),
            "Enter loaded mid-reply:\n{still}"
        );
        fs::write(&release, b"").unwrap();
        // The open pop-up covers the transcript, so the reply's end shows
        // only as the pop-up lifting its block.
        let mut idle = String::new();
        for _ in 0..20 {
            idle = frame(&mut pty, 36, 120, |f| {
                f.contains(TITLE) && !f.contains("Waitforthereplytofinish")
            });
            if !idle.contains("Waitforthereplytofinish") {
                break;
            }
        }
        assert!(
            idle.contains(TITLE) && !idle.contains("Waitforthereplytofinish"),
            "the open pop-up still blocks loading after the reply:\n{idle}"
        );
        key(&mut pty, b"\r");
        let on = frame(&mut pty, 36, 120, |f| f.contains("1loaded"));
        assert!(
            on.contains("1loaded"),
            "Enter did not load after the reply:\n{on}"
        );
        close(&mut pty);
        let listed = loaded(&mut pty, "Loaded skills: \u{2022} tn-skill-q4");
        assert!(squeezed(&listed).contains("Loadedskills:"), "{listed}");
        quit_and_check(&mut pty);
    }

    /// With `skills_enabled: false` every skill is greyed with the reason,
    /// and neither Enter nor Space loads anything.
    #[test]
    fn skills_switched_off_greys_every_skill_and_loads_nothing() {
        let dir = fresh_config_dir("probe-skills-switched-off");
        let _guard = TempDirGuard(dir.clone());
        write_config(&dir, "save_session: false\nskills_enabled: false\n");
        install(&dir.join(".coyote"), "off-skill-q4", "Off q4", "");
        let mut pty = boot_in(&dir);
        let open = open_with_bare_skill(&mut pty, "off-skill-q4");
        assert!(
            open.contains("⊘off-skill-q4workspaceskillsaredisabled"),
            "the switched-off skill does not say why it cannot load:\n{open}"
        );
        key(&mut pty, b"\r");
        key(&mut pty, b" ");
        let after = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        assert!(
            after.contains("0loaded") && !after.contains("1loaded"),
            "a switched-off skill loaded:\n{after}"
        );
        close(&mut pty);
        let _ = loaded(&mut pty, "No skills loaded.");
        quit_and_check(&mut pty);
    }

    /// `.skill` with an argument still runs as a command and does not
    /// open the pop-up.
    #[test]
    fn skill_with_an_argument_still_submits() {
        let dir = fresh_config_dir("probe-skills-arg");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        install(&dir.join(".coyote"), "arg-skill-q4", "Arg q4", "");
        let mut pty = boot_in(&dir);
        let out = loaded(&mut pty, "No skills loaded.");
        assert!(!squeezed(&out).contains(TITLE), "pop-up opened:\n{out}");
        quit_and_check(&mut pty);
    }

    /// `?` lists the pop-up's keys in a Skills section: Enter and Space,
    /// and the edit, new and delete keys.
    #[test]
    fn question_mark_lists_every_skills_key() {
        let dir = fresh_config_dir("probe-skills-keys");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        install(&dir.join(".coyote"), "ky-skill-q4", "Keys q4", "");
        let mut pty = boot_in(&dir);
        let _ = open_with_bare_skill(&mut pty, "ky-skill-q4");
        key(&mut pty, b"?");
        let mut pages = frame(&mut pty, 36, 120, |f| f.contains("Keys"));
        for _ in 0..30 {
            key(&mut pty, b"\x1b[6~");
            pages.push_str(&frame(&mut pty, 36, 120, |f| f.contains("Keys")));
        }
        let at = pages
            .find("Skillspop-up")
            .unwrap_or_else(|| panic!("the key help has no Skills pop-up section:\n{pages}"));
        let section = pages[at..].split("Vaultpop-up").next().unwrap_or_default();
        assert!(
            section.contains("Space") && section.contains("Enter"),
            "`?` does not list Enter and Space:\n{section}"
        );
        for row in ["Edittheskill", "Makeanewskill", "Deletetheskill"] {
            assert!(
                section.contains(row),
                "`?` does not list {row} in the Skills section:\n{section}"
            );
        }
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        assert!(back.contains(EMPTY_COMPOSER), "{back}");
        quit_and_check(&mut pty);
    }
}

mod roles_popup {
    //! The Roles pop-up as a first-time user meets it: a bare `.role` (or
    //! `/role`, or Alt+O r) opens your roles, then the built-in ones, with
    //! the model each one sets and the start of its prompt. Enter applies
    //! the highlighted role as if `.role <name>` were typed; `c` puts that
    //! line in the composer instead. Inside a session Enter is refused with
    //! the reason in the pane, and `x` leaves the session (`.exit session`);
    //! outside a session `x` does nothing.
    use std::fs;

    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const TITLE: &str = "\u{250c}Roles";
    const EMPTY_COMPOSER: &str = "Typeapromptora";

    /// Two roles of your own: `probe-rev` sets a model, `probe-plain` does not.
    fn boot(scenario: &str, rows: u16, cols: u16) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "command_prefix: both\n");
        let roles = dir.join("roles");
        fs::create_dir_all(&roles).unwrap();
        fs::write(
            roles.join("probe-rev.md"),
            "---\nmodel: dryrun:dry-model\ntemperature: 0.2\n---\nYou review diffs rq5 first.\n",
        )
        .unwrap();
        fs::write(roles.join("probe-plain.md"), "You answer tersely rq5.\n").unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(rows, cols).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn frame(pty: &mut Pty, rows: u16, cols: u16, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, rows, cols, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn open_with(pty: &mut Pty, line: &[u8]) -> String {
        pty.send(line).unwrap();
        pty.read_for(HOTKEY_GAP);
        key(pty, b"\r");
        frame(pty, 36, 120, |f| {
            f.contains(TITLE) && f.contains("probe-rev")
        })
    }

    /// Moves down until the pane shows `probe-rev`'s file path.
    fn highlight_rev(pty: &mut Pty) -> String {
        let mut seen = frame(pty, 36, 120, |f| f.contains(TITLE));
        for _ in 0..8 {
            if seen.contains("probe-rev.md") {
                return seen;
            }
            key(pty, DOWN);
            seen = frame(pty, 36, 120, |f| f.contains(TITLE));
        }
        panic!("the highlight never reached probe-rev:\n{seen}");
    }

    /// A bare `.role` opens the pop-up: your roles under `Yours`, before
    /// the built-ins, each with its model (or `(current model)`) and the
    /// start of its prompt; nothing reaches the REPL; Esc closes it.
    #[test]
    fn a_bare_role_lists_yours_then_built_in_with_model_and_prompt() {
        let (mut pty, _guard) = boot("probe-roles-bare", 36, 120);
        let open = open_with(&mut pty, b".role");
        let yours = open.find("Yours");
        let built_in = open.find("Built-in");
        let rev = open.find("probe-rev");
        assert!(
            yours.is_some() && built_in.is_some() && rev.is_some(),
            "the pop-up has no Yours/Built-in groups or no own role:\n{open}"
        );
        assert!(
            yours < rev && rev < built_in,
            "your roles are not listed before the built-in ones:\n{open}"
        );
        assert!(
            open.contains("probe-plain"),
            "the second own role is missing:\n{open}"
        );
        assert!(
            open.contains("dryrun:dry-model"),
            "the model a role sets is not shown:\n{open}"
        );
        assert!(
            open.contains("(currentmodel)"),
            "a role that sets no model does not read `(current model)`:\n{open}"
        );
        assert!(
            open.contains("Youreviewdiffs") && open.contains("Youanswerterse"),
            "the start of each prompt is not shown:\n{open}"
        );
        assert!(
            !open.contains("Usage:") && !open.contains("Unknowncommand"),
            "the bare line also reached the REPL:\n{open}"
        );
        assert!(
            open.contains("Escclose"),
            "the hint row at 120 columns is cut:\n{open}"
        );
        key(&mut pty, ESC);
        let back = frame(&mut pty, 36, 120, |f| {
            f.contains(EMPTY_COMPOSER) && !f.contains(TITLE)
        });
        assert!(
            back.contains(EMPTY_COMPOSER) && !back.contains(TITLE),
            "Esc did not close the pop-up:\n{back}"
        );
        quit_and_check(&mut pty);
    }

    /// Alt+O r opens it at 80x24 with a whole hint row; `?` shows key help
    /// whose Roles section lists the `n` (new role) and `D` (delete) rows.
    #[test]
    fn alt_o_r_opens_it_at_80_columns_and_key_help_lists_n_and_d() {
        let (mut pty, _guard) = boot("probe-roles-alt-o", 24, 80);
        key(&mut pty, ALT_O);
        key(&mut pty, b"r");
        let open = frame(&mut pty, 24, 80, |f| {
            f.contains(TITLE) && f.contains("Escclose")
        });
        assert!(
            open.contains(TITLE),
            "Alt+O r opened no Roles pop-up:\n{open}"
        );
        assert!(
            open.contains("Escclose"),
            "the hint row at 80 columns is cut:\n{open}"
        );
        key(&mut pty, b"?");
        let mut pages = frame(&mut pty, 24, 80, |f| f.contains("\u{250c}Keys"));
        assert!(
            pages.contains("\u{250c}Keys"),
            "`?` opened no key help:\n{pages}"
        );
        let next_heading = "\u{2502}RAGspop-up";
        for _ in 0..60 {
            if pages.contains(next_heading) {
                break;
            }
            key(&mut pty, b"\x1b[6~");
            let at = repaint_in_place(&mut pty);
            pages.push_str(&squeezed(&since(&pty, at)));
        }
        let at = pages
            .find("Rolespop-up")
            .unwrap_or_else(|| panic!("the key help has no Roles pop-up section:\n{pages}"));
        let section = pages[at..].split(next_heading).next().unwrap_or_default();
        for row in ["Makeanewrole", "Deletetherole"] {
            assert!(
                section.contains(row),
                "`?` does not list {row} in the Roles section:\n{section}"
            );
        }
        key(&mut pty, ESC);
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 24, 80, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }

    /// Enter on a role closes the pop-up and applies it as `.role <name>`:
    /// the `entered role` divider and the role in the composer label.
    #[test]
    fn enter_applies_the_highlighted_role() {
        let (mut pty, _guard) = boot("probe-roles-enter", 36, 120);
        let _ = open_with(&mut pty, b"/role");
        let _ = highlight_rev(&mut pty);
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(&mut pty, "entered role probe-rev", at, "the enter divider");
        let after = frame(&mut pty, 36, 120, |f| {
            !f.contains(TITLE) && f.contains("yourturn")
        });
        assert!(
            !after.contains(TITLE),
            "Enter left the pop-up open:\n{after}"
        );
        quit_and_check(&mut pty);
    }

    /// `c` closes the pop-up with `.role probe-rev` in the composer and
    /// nothing applied yet; sending that line then enters the role.
    #[test]
    fn c_puts_the_role_line_in_the_composer() {
        let (mut pty, _guard) = boot("probe-roles-c", 36, 120);
        let _ = open_with(&mut pty, b".role");
        let _ = highlight_rev(&mut pty);
        let at = pty.raw().len();
        key(&mut pty, b"c");
        let composed = frame(&mut pty, 36, 120, |f| {
            !f.contains(TITLE) && f.contains(".roleprobe-rev")
        });
        assert!(
            !composed.contains(TITLE) && composed.contains(".roleprobe-rev"),
            "`c` did not close the pop-up with `.role probe-rev` in the composer:\n{composed}"
        );
        assert!(
            !squeezed(&since(&pty, at)).contains("enteredrole"),
            "`c` applied the role instead of only composing it:\n{composed}"
        );
        // The palette band the line raised takes the first Enter, if open.
        let sent = pty.raw().len();
        key(&mut pty, b"\r");
        pty.read_for(HOTKEY_GAP);
        if !squeezed(&since(&pty, sent)).contains("enteredroleprobe-rev") {
            key(&mut pty, b"\r");
        }
        wait_for_squeezed_after(
            &mut pty,
            "entered role probe-rev",
            sent,
            "the enter divider",
        );
        quit_and_check(&mut pty);
    }

    /// Inside a session the pane gives the reason Enter is refused; Enter
    /// applies nothing; `x` closes the pop-up and leaves the session.
    #[test]
    fn in_a_session_enter_is_refused_with_the_reason_and_x_leaves_the_session() {
        use super::common::fake_llm::{FakeLlm, Reply};
        // An empty session still takes `.role` (the REPL refuses it only
        // once the session holds messages), and a dry-run turn stores none,
        // so a fake model answers one real exchange first.
        let dir = fresh_config_dir("probe-roles-session");
        let _guard = TempDirGuard(dir.clone());
        let fake = FakeLlm::start(vec![Reply::Text("session reply rq5".to_string())]);
        write_fake_llm_config_with(&dir, &fake, "command_prefix: both\n");
        let roles = dir.join("roles");
        fs::create_dir_all(&roles).unwrap();
        fs::write(
            roles.join("probe-rev.md"),
            "---\nmodel: fake:fake-model\n---\nYou review diffs rq5 first.\n",
        )
        .unwrap();
        fs::write(roles.join("probe-plain.md"), "You answer tersely rq5.\n").unwrap();
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);

        pty.send(b".session probe-s1\r").unwrap();
        let _ = frame(&mut pty, 36, 120, |f| f.contains("probe-s1"));
        fake_exchange(&mut pty, "hello rq5 session", "session reply rq5");
        let open = open_with(&mut pty, b".role");
        assert!(
            open.contains("insession'probe-s1'") && open.contains("insideasession"),
            "the pane does not give the in-session reason naming the session:\n{open}"
        );
        assert!(
            open.contains(".exitsession"),
            "the pane does not offer x (.exit session):\n{open}"
        );
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        pty.read_for(HOTKEY_GAP);
        let refused = frame(&mut pty, 36, 120, |f| {
            f.contains("yourturn") || f.contains(TITLE)
        });
        assert!(
            !squeezed(&since(&pty, at)).contains("enteredrole"),
            "Enter in a session applied a role:\n{refused}"
        );
        if !refused.contains(TITLE) {
            let _ = open_with(&mut pty, b".role");
        }
        let left_at = pty.raw().len();
        key(&mut pty, b"x");
        wait_for_squeezed_after(&mut pty, "left session", left_at, "the leave divider");
        let after = frame(&mut pty, 36, 120, |f| {
            !f.contains(TITLE) && f.contains("nosession")
        });
        assert!(
            !after.contains(TITLE) && after.contains("nosession"),
            "`x` did not close the pop-up and leave the session:\n{after}"
        );
        quit_declining_save(&mut pty);
    }

    /// Outside a session `x` is not offered and does nothing.
    #[test]
    fn outside_a_session_x_does_nothing() {
        let (mut pty, _guard) = boot("probe-roles-x-idle", 36, 120);
        let open = open_with(&mut pty, b".role");
        assert!(
            !open.contains(".exitsession"),
            "x is offered with no session:\n{open}"
        );
        let at = pty.raw().len();
        key(&mut pty, b"x");
        pty.read_for(HOTKEY_GAP);
        let still = frame(&mut pty, 36, 120, |f| f.contains(TITLE));
        let tail = squeezed(&since(&pty, at));
        assert!(
            still.contains(TITLE),
            "`x` closed the pop-up with no session:\n{still}"
        );
        assert!(
            !tail.contains("leftsession") && !tail.contains("Error"),
            "`x` with no session ran something:\n{tail}"
        );
        key(&mut pty, ESC);
        let _ = frame(&mut pty, 36, 120, |f| f.contains(EMPTY_COMPOSER));
        quit_and_check(&mut pty);
    }
}

mod command_hints_and_notifications {
    //! The dim tip under `.info todo` that names the key for the todo
    //! pop-up, the `tui_command_hints` setting that hides it, and the
    //! TUI's own `.notifications` command, driven as a user would.
    use std::fs;
    use std::time::Duration;

    use super::common::fake_llm::{Chunk, FakeLlm, Reply};
    use super::common::pty::{Pty, strip_ansi};
    use super::common::tui_harness::*;

    const LISTING: &str = "No todos in the running list.";
    const TIP: &str = "Tip: Alt+X opens the todo pop-up.";

    fn count_in(frame: &str, needle: &str) -> usize {
        squeezed(frame).matches(&squeezed(needle)).count()
    }

    /// A full repaint at 100 rows once `listings` copies of the empty
    /// listing are on screen.
    fn frame_with_listings(pty: &mut Pty, listings: usize) -> String {
        let at = repaint_until(pty, 100, 100, |frame| count_in(frame, LISTING) == listings);
        let frame = since(pty, at);
        assert_eq!(count_in(&frame, LISTING), listings, "{frame}");
        frame
    }

    fn run_line(pty: &mut Pty, line: &str, marker: &str) {
        let at = pty.raw().len();
        pty.send(format!("{line}\r").as_bytes()).unwrap();
        wait_for_squeezed_after(pty, marker, at, line);
        pty.read_for(Duration::from_millis(300));
    }

    /// `.info todo` on an empty list prints the listing, then the tip on
    /// the next row, and opens nothing. `.set tui_command_hints false`
    /// hides the tip on the next run; `true` brings it back.
    #[test]
    fn info_todo_ends_with_the_tip_and_the_setting_toggles_it() {
        let dir = fresh_config_dir("probe-hint-toggle");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "auto_continue: true\n");
        let mut pty = spawn_tui(&dir, &[("NO_COLOR", "1")]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(100, 100).unwrap();
        pty.read_for(HOTKEY_GAP);

        run_line(&mut pty, ".info todo", TIP);
        let frame = frame_with_listings(&mut pty, 1);
        assert!(
            squeezed(&frame).contains(&squeezed(&format!("{LISTING}{TIP}"))),
            "the tip is not the row right under the listing:\n{frame}"
        );
        assert!(
            !squeezed(&frame).contains("\u{250c}Todo"),
            "`.info todo` opened the todo pop-up:\n{frame}"
        );
        assert!(
            painted_dim(pty.raw(), 0, TIP.as_bytes()),
            "under NO_COLOR the tip is not drawn DIM"
        );

        let typed_at = pty.raw().len();
        pty.send(b".set tui_command_h").unwrap();
        wait_for_squeezed_after(
            &mut pty,
            "tui_command_hints",
            typed_at,
            "the `.set` completion for tui_command_hints",
        );
        // The first Ctrl+C closes the palette band, the second clears the draft.
        clear_any_draft(&mut pty);
        clear_any_draft(&mut pty);
        pty.send(b".set tui_command_hints false\r").unwrap();
        pty.read_for(Duration::from_millis(500));
        run_line(&mut pty, ".info todo", "");
        let frame = frame_with_listings(&mut pty, 2);
        assert_eq!(
            count_in(&frame, TIP),
            1,
            "with tui_command_hints off the second `.info todo` still drew the tip:\n{frame}"
        );

        pty.send(b".set tui_command_hints true\r").unwrap();
        pty.read_for(Duration::from_millis(500));
        run_line(&mut pty, ".info todo", "");
        let frame = frame_with_listings(&mut pty, 3);
        assert_eq!(
            count_in(&frame, TIP),
            2,
            "turning tui_command_hints back on did not bring the tip back:\n{frame}"
        );
        quit_and_check(&mut pty);
    }

    /// A cold config leaves auto-continuation off, so `.info todo` fails;
    /// the error shows and no tip follows it.
    #[test]
    fn a_failing_info_todo_shows_no_tip() {
        let dir = fresh_config_dir("probe-hint-error");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(100, 100).unwrap();
        pty.read_for(HOTKEY_GAP);
        run_line(&mut pty, ".info todo", "Auto-continuation is disabled");
        let at = repaint_until(&mut pty, 100, 100, |f| {
            squeezed(f).contains("Auto-continuationisdisabled")
        });
        let frame = since(&pty, at);
        assert!(
            !squeezed(&frame).contains("Alt+Xopens"),
            "a failed `.info todo` drew the tip:\n{frame}"
        );
        quit_and_check(&mut pty);
    }

    /// The plain REPL prints `.info todo` without the tip, lists and sets
    /// `tui_command_hints`, and refuses `.notifications` as unknown.
    #[test]
    fn the_repl_prints_no_tip_and_does_not_know_dot_notifications() {
        let dir = fresh_config_dir("probe-hint-repl");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, "auto_continue: true\n");
        let mut pty = spawn_repl_under(&dir, &[], WAIT_WRAPPER, "/dev/tty");
        let at = wait_for_repl_prompt(&mut pty, "dry-model)>", 0);
        pty.send(b".info todo\r").unwrap();
        pty.wait_for_after(LISTING, at, REPL_PROMPT_DEADLINE)
            .expect("the REPL did not print the empty todo listing");
        let listed = find(pty.raw(), LISTING.as_bytes(), at).unwrap();
        let at = wait_for_repl_prompt(&mut pty, "dry-model)>", listed);
        let out = strip_ansi(&String::from_utf8_lossy(&pty.raw()[listed..]));
        assert!(!out.contains("Tip:"), "the REPL printed a tip:\n{out}");
        assert!(!out.contains("Alt+X"), "the REPL named a TUI key:\n{out}");

        pty.send(b".set tui_command_hints false\r").unwrap();
        let at = wait_for_repl_prompt(&mut pty, "dry-model)>", at);
        pty.send(b".info\r").unwrap();
        pty.wait_for_after(INFO_LAST_ROW, at, REPL_PROMPT_DEADLINE)
            .expect("`.info` never finished");
        let out = strip_ansi(&String::from_utf8_lossy(&pty.raw()[at..]));
        let row = out
            .lines()
            .find(|line| line.trim_start().starts_with("tui_command_hints"))
            .unwrap_or_else(|| panic!("`.info` has no tui_command_hints row:\n{out}"));
        assert!(
            row.split_whitespace().last() == Some("false"),
            "`.set tui_command_hints false` did not take: {row:?}"
        );
        let done = find(pty.raw(), INFO_LAST_ROW.as_bytes(), at).unwrap();
        let at = wait_for_repl_prompt(&mut pty, "dry-model)>", done);

        pty.send(b".notifications\r").unwrap();
        pty.wait_for_after("Unknown command", at, REPL_PROMPT_DEADLINE)
            .expect("the REPL did not refuse .notifications as an unknown command");
        assert!(
            find(pty.raw(), ENTER_ALT, 0).is_none(),
            "the REPL entered the alternate screen"
        );
        let refused = find(pty.raw(), b"Unknown command", at).unwrap();
        wait_for_repl_prompt(&mut pty, "dry-model)>", refused);
        pty.send(b".exit\r").unwrap();
        let transcript = pty
            .wait_for("tty-probe-done", REPL_PROMPT_DEADLINE)
            .unwrap();
        assert_eq!(exit_code(&transcript), 0, "{transcript}");
    }

    /// During a turn: `.info todo` runs at once with its tip, and
    /// `.notifications` opens the list without joining the queue. The
    /// next request the model gets carries neither the tip nor the key.
    #[test]
    fn mid_turn_info_todo_gets_the_tip_and_dot_notifications_opens_the_list() {
        let dir = fresh_config_dir("probe-hint-mid-turn");
        let _guard = TempDirGuard(dir.clone());
        let release = dir.join("release");
        let fake = FakeLlm::start(vec![
            Reply::Streamed(vec![
                Chunk::Text("part one hn1 ".to_string()),
                Chunk::WaitFor(release.clone()),
                Chunk::Text("reply one hn1".to_string()),
            ]),
            Reply::Text("reply two hn1".to_string()),
        ]);
        write_fake_llm_config_with(&dir, &fake, "auto_continue: true\n");
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(100, 100).unwrap();
        let turn_at = pty.raw().len();
        pty.send(b"first prompt hn1\r").unwrap();
        wait_for_squeezed_after(&mut pty, "part one hn1", turn_at, "the held stream");
        pty.read_for(Duration::from_millis(300));

        run_line(&mut pty, ".info todo", TIP);

        let at = pty.raw().len();
        pty.send(b".notifications\r").unwrap();
        wait_for_squeezed_after(&mut pty, "No notifications", at, "the notifications list");
        let shown = since(&pty, at);
        assert!(
            !squeezed(&shown).contains("pending:"),
            "`.notifications` joined the queue:\n{shown}"
        );
        pty.send(ESC).unwrap();
        pty.read_for(Duration::from_millis(300));

        fs::write(&release, b"").unwrap();
        let at = pty.raw().len();
        wait_for_squeezed_after(&mut pty, "reply one hn1", turn_at, "the first reply");
        pty.read_for(Duration::from_millis(300));
        pty.send(b"second prompt hn1\r").unwrap();
        wait_for_squeezed_after(&mut pty, "reply two hn1", at, "the second reply");
        pty.read_for(Duration::from_millis(300));

        let bodies = fake.bodies();
        assert_eq!(bodies.len(), 2, "{bodies:?}");
        for body in &bodies {
            for leak in ["Tip:", "Alt+X", "todo pop-up", "notifications"] {
                assert!(!body.contains(leak), "the model got {leak:?}:\n{body}");
            }
        }
        quit_and_check(&mut pty);
    }

    /// Idle, `.notifications` opens the list as Alt+A does and Esc goes
    /// back to the empty composer.
    #[test]
    fn dot_notifications_opens_the_list_between_turns() {
        let dir = fresh_config_dir("probe-notifications-idle");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.read_for(HOTKEY_GAP);
        run_line(&mut pty, ".notifications", "No notifications");
        let frame = since(&pty, 0);
        assert!(squeezed(&frame).contains("Notifications"), "{frame}");
        pty.send(ESC).unwrap();
        pty.read_for(Duration::from_millis(300));
        quit_and_check(&mut pty);
    }
}

mod runs_screen_beside_the_popups {
    //! The runs screen and the area pop-ups in one binary, as a user
    //! meets them: Alt+R and `.runs` open the runs screen, Alt+O and a
    //! bare area command still open their pop-ups before and after it,
    //! the key help lists both, and the plain REPL knows `.runs`,
    //! `.mcp add` and `.client remove` side by side.
    use std::path::PathBuf;
    use std::process::Command;
    use std::time::{Duration, Instant};

    use super::common::pty::{Pty, strip_ansi};
    use super::common::runs::daemon_info_pid;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const ALT_R: &[u8] = b"\x1br";
    /// The runs screen's frame title and its groups column, squeezed.
    const RUNS_TITLE: &str = "\u{250c}Runs";
    const RUNS_GROUPS: &str = "GROUPS";
    const MCP_POPUP: &str = "MCPservers";
    const EMPTY_COMPOSER: &str = "Typeapromptora";
    const IDLE_ROW: &str =
        "?=keysAlt+T=tasksAlt+S=threadsAlt+R=runsAlt+X=todoAlt+M=meshAlt+O=manage";

    /// Opening the runs screen starts the runs daemon under the config
    /// dir's cache, and the daemon outlives the TUI by design. Dropped
    /// before the dir's guard, this stops the daemon `daemon.json` names.
    struct StopRunsDaemon(PathBuf);

    impl Drop for StopRunsDaemon {
        fn drop(&mut self) {
            let Some(pid) = daemon_info_pid(&self.0.join("cache").join("runs")) else {
                return;
            };
            let pid = pid.to_string();
            let alive = |pid: &str| {
                Command::new("kill")
                    .args(["-0", pid])
                    .status()
                    .is_ok_and(|s| s.success())
            };
            let _ = Command::new("kill").args(["-TERM", &pid]).status();
            let deadline = Instant::now() + Duration::from_secs(5);
            while alive(&pid) && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
            }
            if alive(&pid) {
                let _ = Command::new("kill").args(["-KILL", &pid]).status();
            }
        }
    }

    fn boot(scenario: &str, extra: &str) -> (Pty, TempDirGuard, StopRunsDaemon) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_dry_run_config_with(&dir, extra);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard, StopRunsDaemon(dir))
    }

    fn frame(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 36, 120, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    fn runs_open(f: &str) -> bool {
        f.contains(RUNS_TITLE) && f.contains(RUNS_GROUPS)
    }

    fn back_idle(pty: &mut Pty, what: &str) {
        let back = frame(pty, |f| {
            f.contains(IDLE_ROW) && !f.contains(RUNS_TITLE) && !f.contains(MCP_POPUP)
        });
        assert!(
            back.contains(IDLE_ROW) && back.contains(EMPTY_COMPOSER),
            "{what} did not go back to the idle row and the empty composer:\n{back}"
        );
        assert!(
            !back.contains(RUNS_TITLE) && !back.contains(MCP_POPUP),
            "{what} left an overlay open:\n{back}"
        );
    }

    /// Alt+R opens the runs screen and Esc closes it; Alt+O `m` then
    /// opens the MCP pop-up as before, and after that pop-up closes
    /// Alt+R opens the runs screen again.
    #[test]
    fn alt_r_and_the_alt_o_leader_both_work_one_after_the_other() {
        let (mut pty, _guard, _daemon) = boot("probe-runs-leader", "");
        let _ = frame(&mut pty, |f| f.contains(IDLE_ROW));

        key(&mut pty, ALT_R);
        let runs = frame(&mut pty, runs_open);
        assert!(
            runs_open(&runs),
            "Alt+R did not open the runs screen:\n{runs}"
        );
        assert!(!runs.contains(MCP_POPUP), "Alt+R opened a pop-up:\n{runs}");
        key(&mut pty, ESC);
        back_idle(&mut pty, "Esc on the runs screen");

        key(&mut pty, ALT_O);
        key(&mut pty, b"m");
        let popup = frame(&mut pty, |f| f.contains(MCP_POPUP));
        assert!(
            popup.contains(MCP_POPUP) && !popup.contains(RUNS_TITLE),
            "Alt+O m after the runs screen did not open the MCP pop-up:\n{popup}"
        );
        key(&mut pty, ESC);
        back_idle(&mut pty, "Esc on the MCP pop-up");

        key(&mut pty, ALT_R);
        let again = frame(&mut pty, runs_open);
        assert!(
            runs_open(&again),
            "Alt+R after a pop-up did not open the runs screen:\n{again}"
        );
        key(&mut pty, b"q");
        back_idle(&mut pty, "q on the runs screen");
        quit_and_check(&mut pty);
    }

    /// A bare `/runs` opens the runs screen and a bare `/mcp` opens the
    /// MCP pop-up, neither reaching the transcript as a sent line.
    #[test]
    fn bare_runs_and_bare_mcp_each_open_their_own_overlay() {
        let (mut pty, _guard, _daemon) = boot("probe-runs-bare", "command_prefix: slash\n");
        let _ = frame(&mut pty, |f| f.contains(IDLE_ROW));

        pty.send(b"/runs\r").unwrap();
        let runs = frame(&mut pty, runs_open);
        assert!(
            runs_open(&runs),
            "`/runs` did not open the runs screen:\n{runs}"
        );
        assert!(
            !runs.contains(MCP_POPUP),
            "`/runs` opened a pop-up:\n{runs}"
        );
        key(&mut pty, ESC);
        back_idle(&mut pty, "Esc on the runs screen opened by `/runs`");

        pty.send(b"/mcp\r").unwrap();
        let popup = frame(&mut pty, |f| f.contains(MCP_POPUP));
        assert!(
            popup.contains(MCP_POPUP) && !popup.contains(RUNS_TITLE),
            "`/mcp` did not open the MCP pop-up:\n{popup}"
        );
        key(&mut pty, ESC);
        back_idle(&mut pty, "Esc on the MCP pop-up opened by `/mcp`");
        quit_and_check(&mut pty);
    }

    /// `?` on the empty composer opens the key help, whose pages hold
    /// the runs screen's section and the pop-up sections together.
    #[test]
    fn the_key_help_lists_the_runs_screen_and_the_popups() {
        let (mut pty, _guard, _daemon) = boot("probe-runs-help", "");
        let _ = frame(&mut pty, |f| f.contains(IDLE_ROW));
        key(&mut pty, b"?");
        let mut help = frame(&mut pty, |f| f.contains("Keys"));
        let mut pages = help.clone();
        let wanted = [
            "Runsscreen",
            "Closetherunsscreen",
            "AfterAlt+O",
            "OpentheMCPserverspop-up",
            "MCPserverspop-up",
        ];
        for _ in 0..60 {
            if wanted.iter().all(|w| pages.contains(w)) {
                break;
            }
            key(&mut pty, b"\x1b[6~");
            help = frame(&mut pty, |f| f.contains("Keys"));
            pages.push_str(&help);
        }
        for w in wanted {
            assert!(pages.contains(w), "the key help has no {w:?}:\n{pages}");
        }
        key(&mut pty, ESC);
        back_idle(&mut pty, "Esc on the key help");
        quit_and_check(&mut pty);
    }

    /// After a pop-up has opened and closed, the runs screen still takes
    /// its own keys: Alt+R then `n` opens the New run box, keys typed
    /// there land in the box rather than opening a pop-up, and Esc backs
    /// out to the idle row.
    #[test]
    fn the_new_run_box_opens_after_a_popup_and_keeps_its_keys() {
        let (mut pty, _guard, _daemon) = boot("probe-runs-newrun", "");
        let _ = frame(&mut pty, |f| f.contains(IDLE_ROW));

        key(&mut pty, ALT_O);
        key(&mut pty, b"m");
        let popup = frame(&mut pty, |f| f.contains(MCP_POPUP));
        assert!(
            popup.contains(MCP_POPUP),
            "Alt+O m did not open the MCP pop-up:\n{popup}"
        );
        key(&mut pty, ESC);
        back_idle(&mut pty, "Esc on the MCP pop-up");

        key(&mut pty, ALT_R);
        let runs = frame(&mut pty, runs_open);
        assert!(
            runs_open(&runs),
            "Alt+R did not open the runs screen:\n{runs}"
        );
        key(&mut pty, b"n");
        let boxed = frame(&mut pty, |f| f.contains("Newrun"));
        assert!(
            boxed.contains("Newrun"),
            "`n` on the runs screen did not open the New run box:\n{boxed}"
        );
        pty.send(b"mqv").unwrap();
        let typed = frame(&mut pty, |f| f.contains("mqv"));
        assert!(
            typed.contains("mqv") && !typed.contains(MCP_POPUP),
            "keys typed in the New run box did not land in it:\n{typed}"
        );
        for _ in 0..3 {
            key(&mut pty, ESC);
            pty.read_for(Duration::from_millis(300));
        }
        back_idle(&mut pty, "Esc out of the New run box");
        quit_and_check(&mut pty);
    }

    /// The plain REPL's `.help` lists `.runs` beside `.mcp add` and
    /// `.client remove`, and a bare `.runs` lists the runs commands
    /// rather than refusing the line.
    #[test]
    fn the_repl_knows_dot_runs_and_the_popup_commands() {
        let dir = fresh_config_dir("probe-runs-repl");
        let _guard = TempDirGuard(dir.clone());
        write_dry_run_config(&dir);
        let mut pty = spawn_repl_under(&dir, &[], WAIT_WRAPPER, "/dev/tty");
        let at = wait_for_repl_prompt(&mut pty, "dry-model)>", 0);
        pty.send(b".help\r").unwrap();
        pty.wait_for_after(".client remove", at, REPL_PROMPT_DEADLINE)
            .expect("`.help` never listed .client remove");
        let listed = find(pty.raw(), b".client remove", at).unwrap();
        let at = wait_for_repl_prompt(&mut pty, "dry-model)>", listed);
        let help = strip_ansi(&String::from_utf8_lossy(pty.raw()));
        for command in [".runs", ".mcp add", ".client remove"] {
            assert!(
                help.lines().any(|l| l.trim_start().starts_with(command)),
                "`.help` does not list {command}:\n{help}"
            );
        }

        pty.send(b".runs\r").unwrap();
        pty.wait_for_after("follow", at, REPL_PROMPT_DEADLINE)
            .expect("`.runs` never named the follow command");
        let named = find(pty.raw(), b"follow", at).unwrap();
        let done = wait_for_repl_prompt(&mut pty, "dry-model)>", named);
        let out = strip_ansi(&String::from_utf8_lossy(&pty.raw()[at..done]));
        assert!(
            !out.contains("Unknown command"),
            "the REPL refused `.runs`:\n{out}"
        );
        assert!(
            out.contains("follow") && out.contains("show"),
            "`.runs` did not list the runs commands:\n{out}"
        );
        pty.send(b".exit\r").unwrap();
        let transcript = pty
            .wait_for("tty-probe-done", REPL_PROMPT_DEADLINE)
            .unwrap();
        assert_eq!(exit_code(&transcript), 0, "{transcript}");
    }
}

mod popup_commands_under_slash {
    //! Under `command_prefix: slash`, a pop-up action that leaves with a
    //! command line runs it as a command: starting an agent from the
    //! Agents pop-up and picking a model from the Models pop-up each make
    //! the setting active, echo the command as the user types it, and
    //! send nothing to the model.
    use std::fs;
    use std::path::Path;

    use super::common::fake_llm::FakeLlm;
    use super::common::pty::Pty;
    use super::common::tui_harness::*;

    const ALT_O: &[u8] = b"\x1bo";
    const AGENT: &str = "zq-plan";
    const MODEL: &str = "zeta-model-s4q";

    /// The fake-LLM config under the slash prefix, with a second model
    /// and an agent that has no variables and no saved sessions.
    fn boot(scenario: &str, fake: &FakeLlm) -> (Pty, TempDirGuard) {
        let dir = fresh_config_dir(scenario);
        let guard = TempDirGuard(dir.clone());
        write_fake_llm_config_with(&dir, fake, "command_prefix: slash\n");
        replace_in_config(
            &dir,
            "\x20     - name: fake-model\n",
            &format!(
                "\x20     - name: {MODEL}\n\
                 \x20       max_input_tokens: 100000\n\
                 \x20     - name: fake-model\n"
            ),
        );
        write_agent(&dir);
        let mut pty = spawn_tui(&dir, &[]);
        pty.wait_for("no session", PTY_DEADLINE).unwrap();
        pty.resize(36, 120).unwrap();
        pty.read_for(HOTKEY_GAP);
        (pty, guard)
    }

    fn write_agent(dir: &Path) {
        let agent_dir = dir.join("agents").join(AGENT);
        fs::create_dir_all(&agent_dir).unwrap();
        fs::write(
            agent_dir.join("config.yaml"),
            format!("name: {AGENT}\ninstructions: You design.\n"),
        )
        .unwrap();
    }

    fn frame(pty: &mut Pty, shows: impl Fn(&str) -> bool) -> String {
        let at = repaint_until(pty, 36, 120, |f| shows(&squeezed(f)));
        squeezed(&since(pty, at))
    }

    /// Alt+O a, a filter on the agent and Enter leaves with
    /// `/agent <name>`: the footer names the agent, the transcript echoes
    /// the slash command, and the model got no request.
    #[test]
    fn starting_an_agent_from_its_popup_runs_the_agent_command() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, _guard) = boot("probe-slash-popup-agent", &fake);
        key(&mut pty, ALT_O);
        key(&mut pty, b"a");
        frame(&mut pty, |f| f.contains("\u{250c}Agents"));
        key(&mut pty, b"/");
        pty.send(AGENT.as_bytes()).unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b"\r");
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        let echoed = wait_for_squeezed_after(
            &mut pty,
            &format!("/agent{AGENT}"),
            at,
            "the agent command's echo",
        );
        let active = format!("{AGENT}.fake:fake-model");
        let footer = frame(&mut pty, |f| {
            !f.contains("\u{250c}Agents") && f.contains(&active)
        });
        assert!(
            footer.contains(&active),
            "the footer does not name the started agent:\n{echoed}\n---\n{footer}"
        );
        pty.read_for(HOTKEY_GAP);
        assert_eq!(
            fake.served(),
            0,
            "starting the agent sent a request to the model"
        );
        quit_declining_save(&mut pty);
    }

    /// Alt+O o, a filter on the second model and Enter leaves with
    /// `/model <id>`: the footer shows the picked model, and the model got
    /// no request.
    #[test]
    fn picking_a_model_from_its_popup_runs_the_model_command() {
        let fake = FakeLlm::start(Vec::new());
        let (mut pty, _guard) = boot("probe-slash-popup-model", &fake);
        key(&mut pty, ALT_O);
        key(&mut pty, b"o");
        frame(&mut pty, |f| f.contains(MODEL));
        key(&mut pty, b"/");
        pty.send(MODEL.as_bytes()).unwrap();
        pty.read_for(HOTKEY_GAP);
        key(&mut pty, b"\r");
        let at = pty.raw().len();
        key(&mut pty, b"\r");
        wait_for_squeezed_after(
            &mut pty,
            &format!("/modelfake:{MODEL}"),
            at,
            "the model command's echo",
        );
        let active = format!("fake:{MODEL}.nosession");
        let footer = frame(&mut pty, |f| f.contains(&active));
        assert!(
            footer.contains(&active),
            "the footer does not show the picked model:\n{footer}"
        );
        pty.read_for(HOTKEY_GAP);
        assert_eq!(
            fake.served(),
            0,
            "picking the model sent a request to the model"
        );
        quit_and_check(&mut pty);
    }
}
