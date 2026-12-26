use super::*;
use crate::config::mesh_block;
use crate::config::mesh_config::{MeshRnsd, is_mailbox_server_address};
use crate::mesh::setup::{self as mesh_setup, NextStep, ServiceSeen, SettingChange, SetupAnswers};
use crate::sandbox::SANDBOX_ENV_FLAG;

const SANDBOX_REFUSAL: &str = "Setting up the mesh is not supported inside a sandbox; \
     set it up on the host, then re-create the sandbox";

const DISPLAY_NAME_QUESTION: &str = "What name should other sessions see for this installation?";
const PERSON_NAME_QUESTION: &str = "Your own name, shown with it (optional):";
const TYPE_A_NEW_NAME: &str = "Type a new one";
const NO_NAME: &str = "None";

const SERVICE_QUESTION: &str = "Which mesh service on this machine should Coyote use?";
const DEFAULT_SERVICE: &str = "The default one";
const NAMED_SERVICE: &str = "One with its own name";
const TCP_SERVICE: &str = "One listening on a local TCP port";
const INSTANCE_QUESTION: &str = "The name the mesh service runs under:";
const BLANK_INSTANCE: &str = "The name cannot be blank.";
const PORT_QUESTION: &str = "The local TCP port the mesh service listens on:";
const BAD_PORT: &str = "That is not a port; use 1-65535.";

const JOIN_QUESTION: &str = "Join the mesh whenever Coyote starts?";

const BRIEF_QUESTION: &str =
    "What should your envoy tell trusted people who ask about this session?";
const BRIEF_OPTIONS: [(MeshBrief, &str); 3] = [
    (
        MeshBrief::Auto,
        "auto: your envoy answers from the session digest, your note and the todo list",
    ),
    (
        MeshBrief::Manual,
        "manual: only your note and the todo list",
    ),
    (MeshBrief::Off, "off: nothing about this session"),
];

const MAILBOX_QUESTION: &str = "Add a mailbox server, where messages wait while you are away?";
const ADD_MAILBOX: &str = "Add one by its address";
const MAILBOX_ADDRESS_QUESTION: &str = "The mailbox server's address:";
const BAD_MAILBOX_ADDRESS: &str =
    "That is not a mailbox server address; use the 32 hex characters of the server's full address.";

const WIDER_NETWORK_QUESTION: &str = "Reach sessions beyond this network?";
const ONLY_THIS_NETWORK: &str = "No, only this network";
const THROUGH_A_PUBLIC_ENTRY: &str = "Yes, through a public entry";

const CONFIRM_QUESTION: &str = "Write these settings to config.yaml?";
const WROTE: &str = "Wrote the mesh settings to config.yaml; the old file is config.yaml.bak.";
const ALREADY_MATCH: &str = "The mesh settings already match; config.yaml was not changed.";
const NOT_SET: &str = "not set";

/// `.mesh setup`: asks for the mesh settings, shows what changes, and writes the `mesh:`
/// block of config.yaml once the human agrees.
pub(super) async fn setup(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], "", "setup")?;
    if env::var_os(SANDBOX_ENV_FLAG).is_some() {
        bail!(SANDBOX_REFUSAL);
    }
    let path = paths::config_file();
    if !path.exists() {
        bail!(
            "There is no config file at {}; run `coyote` once to create one",
            path.display()
        );
    }
    let original =
        fs::read_to_string(&path).with_context(|| format!("Failed to read {}", path.display()))?;
    let current = mesh_block::current(&original)?;
    let now = mesh_setup::effective(&current)?;

    let answers = match ask_answers(ctx.prompter.as_ref(), &now)? {
        Asked::Answered(answers) => answers,
        // The first question has printed the usage instead.
        Asked::NoTerminal => return Ok(()),
        Asked::Cancelled => {
            out_text(NOTHING_CHANGED);
            return Ok(());
        }
    };
    let service = service_seen(ctx, &answers.rnsd).await;
    let plan = mesh_setup::plan(
        &current,
        &answers,
        ctx.app.mesh.get().is_some(),
        service,
        cfg!(windows),
    )?;
    if plan.changes.is_empty() {
        out_text(ALREADY_MATCH);
        print_next_steps(&plan.next_steps);
        return Ok(());
    }
    // Printed byte for byte: the rows hold config keys and the user's own names, which a
    // hint rewrite could take for commands.
    let preview = render_changes(&plan.changes);
    out_path_text(&preview);
    if !confirm_preview(ctx.prompter.as_ref(), &preview, CONFIRM_QUESTION)? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    mesh_block::apply(ctx, &path, &original, &plan.block)?;
    out_text(WROTE);
    print_next_steps(&plan.next_steps);
    Ok(())
}

enum Asked {
    Answered(SetupAnswers),
    NoTerminal,
    Cancelled,
}

/// Why a question gave no answer: with no terminal the first one prints the usage and
/// asks nothing, otherwise the human closed it with Esc.
fn unanswered() -> Asked {
    if can_ask() {
        Asked::Cancelled
    } else {
        Asked::NoTerminal
    }
}

/// The answers in question order, until a question goes unanswered.
fn ask_answers(prompter: &dyn Prompter, now: &MeshConfig) -> Result<Asked> {
    let Some(display_name) =
        ask_name(prompter, DISPLAY_NAME_QUESTION, now.display_name.as_deref())?
    else {
        return Ok(unanswered());
    };
    let Some(person_name) = ask_name(prompter, PERSON_NAME_QUESTION, now.person_name.as_deref())?
    else {
        return Ok(unanswered());
    };
    let Some(rnsd) = ask_service(prompter, &now.rnsd)? else {
        return Ok(unanswered());
    };
    let Some(join_at_startup) = ask_join(prompter, now.enabled)? else {
        return Ok(unanswered());
    };
    let Some(brief) = ask_brief(prompter, now.brief)? else {
        return Ok(unanswered());
    };
    let Some(mailbox_server) = ask_mailbox(prompter, &now.propagation_nodes)? else {
        return Ok(unanswered());
    };
    let Some(reach_wider_network) = ask_wider_network(prompter)? else {
        return Ok(unanswered());
    };
    Ok(Asked::Answered(SetupAnswers {
        display_name,
        person_name,
        rnsd,
        mailbox_server,
        join_at_startup,
        brief,
        reach_wider_network,
    }))
}

/// The position of the option picked from `options`, `None` on Esc.
fn pick_position(
    prompter: &dyn Prompter,
    question: &str,
    options: Vec<String>,
    now: Option<&str>,
) -> Result<Option<usize>> {
    let pick = Pick {
        group: "",
        verb: "setup",
        question,
        options: options.clone(),
        help: now.map(now_help),
    };
    Ok(pick_one(prompter, pick)?.and_then(|choice| options.iter().position(|o| *o == choice)))
}

/// The text typed for `question`, trimmed, `None` on Esc.
fn type_trimmed(prompter: &dyn Prompter, question: &str, now: &str) -> Result<Option<String>> {
    let typed = Typed {
        group: "",
        verb: "setup",
        question,
        help: Some(now_help(now)),
    };
    Ok(type_one(prompter, typed)?.map(|text| text.trim().to_string()))
}

fn now_help(now: &str) -> String {
    format!("Now: {now}")
}

/// A name kept, replaced or removed: the outer `None` is Esc, the inner one no name.
fn ask_name(
    prompter: &dyn Prompter,
    question: &str,
    now: Option<&str>,
) -> Result<Option<Option<String>>> {
    let Some(value) = now else {
        return Ok(type_trimmed(prompter, question, NOT_SET)?.map(non_blank));
    };
    let options = vec![
        format!("Keep \"{value}\""),
        TYPE_A_NEW_NAME.to_string(),
        NO_NAME.to_string(),
    ];
    Ok(
        match pick_position(prompter, question, options, Some(value))? {
            None => None,
            Some(0) => Some(Some(value.to_string())),
            Some(1) => type_trimmed(prompter, question, value)?.map(non_blank),
            Some(_) => Some(None),
        },
    )
}

fn non_blank(text: String) -> Option<String> {
    (!text.is_empty()).then_some(text)
}

#[derive(Clone, Copy)]
enum ServiceChoice {
    Keep,
    Default,
    Named,
    Tcp,
}

fn ask_service(prompter: &dyn Prompter, now: &MeshRnsd) -> Result<Option<MeshRnsd>> {
    let configured = *now != MeshRnsd::default();
    let shown = service_text(now);
    let mut choices = Vec::new();
    if configured {
        choices.push((ServiceChoice::Keep, format!("Keep \"{shown}\"")));
    }
    choices.extend(
        [
            (ServiceChoice::Default, DEFAULT_SERVICE),
            (ServiceChoice::Named, NAMED_SERVICE),
            (ServiceChoice::Tcp, TCP_SERVICE),
        ]
        .map(|(choice, text)| (choice, text.to_string())),
    );
    let options = choices.iter().map(|(_, text)| text.clone()).collect();
    let Some(position) = pick_position(prompter, SERVICE_QUESTION, options, Some(&shown))? else {
        return Ok(None);
    };
    match choices[position].0 {
        ServiceChoice::Keep => Ok(Some(now.clone())),
        ServiceChoice::Default => Ok(Some(MeshRnsd::default())),
        ServiceChoice::Named => ask_instance(prompter, &shown),
        ServiceChoice::Tcp => ask_port(prompter, &shown),
    }
}

fn service_text(rnsd: &MeshRnsd) -> String {
    let name = rnsd
        .instance
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    match (name, rnsd.port) {
        (Some(name), Some(port)) => format!("{name} on port {port}"),
        (None, Some(port)) => format!("port {port}"),
        (Some(name), None) => name.to_string(),
        (None, None) => DEFAULT_SERVICE.to_string(),
    }
}

fn ask_instance(prompter: &dyn Prompter, now: &str) -> Result<Option<MeshRnsd>> {
    let mut question = INSTANCE_QUESTION.to_string();
    loop {
        let Some(name) = type_trimmed(prompter, &question, now)? else {
            return Ok(None);
        };
        if !name.is_empty() {
            return Ok(Some(MeshRnsd {
                instance: Some(name),
                port: None,
            }));
        }
        question = crate::prompt::reask(BLANK_INSTANCE, INSTANCE_QUESTION);
    }
}

fn ask_port(prompter: &dyn Prompter, now: &str) -> Result<Option<MeshRnsd>> {
    let mut question = PORT_QUESTION.to_string();
    loop {
        let Some(text) = type_trimmed(prompter, &question, now)? else {
            return Ok(None);
        };
        if let Some(port) = text.parse::<u16>().ok().filter(|port| *port != 0) {
            return Ok(Some(MeshRnsd {
                instance: None,
                port: Some(port),
            }));
        }
        question = crate::prompt::reask(BAD_PORT, PORT_QUESTION);
    }
}

fn ask_join(prompter: &dyn Prompter, now: bool) -> Result<Option<bool>> {
    let choices = [now, !now];
    let options = choices.map(|yes| if yes { "Yes" } else { "No" }.to_string());
    let shown = options[0].to_ascii_lowercase();
    Ok(
        pick_position(prompter, JOIN_QUESTION, options.to_vec(), Some(&shown))?
            .map(|position| choices[position]),
    )
}

fn ask_brief(prompter: &dyn Prompter, now: MeshBrief) -> Result<Option<MeshBrief>> {
    let mut choices = BRIEF_OPTIONS;
    choices.sort_by_key(|(brief, _)| *brief != now);
    let options = choices.iter().map(|(_, text)| text.to_string()).collect();
    Ok(
        pick_position(prompter, BRIEF_QUESTION, options, Some(&now.to_string()))?
            .map(|position| choices[position].0),
    )
}

/// The mailbox server to add: the outer `None` is Esc, the inner one keeps the list.
fn ask_mailbox(prompter: &dyn Prompter, now: &[String]) -> Result<Option<Option<String>>> {
    let shown = if now.is_empty() {
        "none".to_string()
    } else {
        now.join(", ")
    };
    let options = vec![
        format!("Keep the list as it is ({})", now.len()),
        ADD_MAILBOX.to_string(),
    ];
    match pick_position(prompter, MAILBOX_QUESTION, options, Some(&shown))? {
        None => return Ok(None),
        Some(0) => return Ok(Some(None)),
        Some(_) => {}
    }
    let mut question = MAILBOX_ADDRESS_QUESTION.to_string();
    loop {
        let Some(address) = type_trimmed(prompter, &question, &shown)? else {
            return Ok(None);
        };
        if is_mailbox_server_address(&address) {
            return Ok(Some(Some(address)));
        }
        question = crate::prompt::reask(BAD_MAILBOX_ADDRESS, MAILBOX_ADDRESS_QUESTION);
    }
}

/// Whether to point the user at the public entries once the settings are written. Nothing
/// in config.yaml holds the answer, so the question shows no current value.
fn ask_wider_network(prompter: &dyn Prompter) -> Result<Option<bool>> {
    let options = vec![
        ONLY_THIS_NETWORK.to_string(),
        THROUGH_A_PUBLIC_ENTRY.to_string(),
    ];
    Ok(
        pick_position(prompter, WIDER_NETWORK_QUESTION, options, None)?
            .map(|position| position == 1),
    )
}

/// The running node's mesh service row when the answer keeps the service it joined
/// through, else a fresh dial.
async fn service_seen(ctx: &RequestContext, rnsd: &MeshRnsd) -> ServiceSeen {
    match ctx.app.mesh.get() {
        Some(runtime) if *rnsd == ctx.app.config.mesh.rnsd => runtime
            .interface_states()
            .first()
            .map_or(ServiceSeen::Unknown, |status| {
                ServiceSeen::of(&status.state)
            }),
        _ => mesh_setup::probe_service(rnsd).await,
    }
}

fn render_changes(changes: &[SettingChange]) -> String {
    let mut table = mesh_table(&["setting", "now", "after"]);
    table.add_rows(changes.iter().map(|change| {
        [
            change.key,
            change.before.as_deref().unwrap_or(NOT_SET),
            change.after.as_deref().unwrap_or(NOT_SET),
        ]
    }));
    table.to_string()
}

/// Says what is left to do; nothing is run for the user.
fn print_next_steps(steps: &[NextStep]) {
    for step in steps {
        match step {
            // The command is printed byte for byte: a hint rewrite must not touch its URL.
            NextStep::InstallService { command } => {
                out_text(mesh_setup::SERVICE_NOT_RUNNING);
                out_path_text(&format!("  {command}"));
            }
            NextStep::FindWiderNetwork => {
                out_text(mesh_setup::REACH_WIDER_NETWORK);
                out_path_text(&format!("  {}", mesh_setup::FIND_WIDER_NETWORK_COMMAND));
            }
            step => out_text(&step.text()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WorkingMode};
    use crate::mesh::setup::{APPLY_WITH_OFF_ON, SERVICE_NOT_RUNNING};
    use crate::testing::{EnvVarGuard, TestConfigDirGuard};
    use serde_json::json;
    use serial_test::serial;
    use std::net::TcpListener;

    const BEFORE_MESH: &str = "\
# coyote settings
model: openai:gpt-4o # the default

save: true
mesh:
";

    const AFTER_MESH: &str = "\
# between
clients:
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
# trailing
";

    const SERVER: &str = "0123456789abcdef0123456789abcdef";

    /// A config.yaml with `mesh_body` as its `mesh:` block, the prompt script and an
    /// output capture, for one run of the wizard.
    struct Wizard {
        _capture: capture::CaptureGuard,
        _script: prompt_script::ScriptGuard,
        _sandbox: EnvVarGuard,
        _config: TestConfigDirGuard,
        original: String,
    }

    impl Wizard {
        fn new(mesh_body: &str, script: prompt_script::ScriptGuard) -> Self {
            let config = TestConfigDirGuard::new("mesh-setup");
            let original = format!("{BEFORE_MESH}{mesh_body}{AFTER_MESH}");
            fs::write(paths::config_file(), &original).unwrap();
            Self {
                _capture: capture::install(),
                _script: script,
                _sandbox: EnvVarGuard::unset(SANDBOX_ENV_FLAG),
                _config: config,
                original,
            }
        }

        fn written(&self) -> String {
            fs::read_to_string(paths::config_file()).unwrap()
        }

        fn backup(&self) -> PathBuf {
            paths::config_file().with_file_name("config.yaml.bak")
        }

        fn assert_untouched(&self) {
            assert_eq!(self.written(), self.original);
            assert!(!self.backup().exists());
        }
    }

    fn ctx() -> RequestContext {
        let app = AppState::test_with(|config| config.function_calling_support = true);
        RequestContext::new(app, WorkingMode::Repl)
    }

    fn selected(text: &str) -> PromptAnswer {
        PromptAnswer::Selected(text.to_string())
    }

    fn keep(value: &str) -> PromptAnswer {
        selected(&format!("Keep \"{value}\""))
    }

    fn keep_list(len: usize) -> PromptAnswer {
        selected(&format!("Keep the list as it is ({len})"))
    }

    fn listening() -> (TcpListener, u16) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    fn change(key: &'static str, before: Option<&str>, after: Option<&str>) -> SettingChange {
        SettingChange {
            key,
            before: before.map(str::to_string),
            after: after.map(str::to_string),
        }
    }

    fn assert_glossary(text: &str) {
        assert!(
            crate::mesh::vocabulary::retired_terms(text).is_empty(),
            "{text}"
        );
    }

    fn assert_every_request_uses_the_glossary() {
        for req in prompt_script::requests() {
            assert_glossary(&req.question);
            req.options
                .iter()
                .for_each(|option| assert_glossary(option));
            req.help.iter().for_each(|help| assert_glossary(help));
        }
    }

    #[tokio::test]
    #[serial]
    async fn the_answers_are_previewed_and_written_keeping_everything_else() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!("  # mesh comment\n  display_name: old\n  rnsd:\n    port: {port}\n"),
            prompt_script::install_answers(
                &[true],
                &[Some(" Ada's laptop "), Some("Ada")],
                &[
                    selected(TYPE_A_NEW_NAME),
                    keep(&format!("port {port}")),
                    selected("Yes"),
                    selected(BRIEF_OPTIONS[1].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        let mut ctx = ctx();

        setup(&mut ctx, None).await.unwrap();

        let block = json!({
            "display_name": "Ada's laptop",
            "rnsd": { "port": port },
            "person_name": "Ada",
            "enabled": true,
            "brief": "manual",
        });
        let written = wizard.written();
        assert_eq!(
            written,
            mesh_block::rewrite(&wizard.original, &block).unwrap()
        );
        assert!(
            written.starts_with(&format!("{BEFORE_MESH}  # mesh comment\n")),
            "{written}"
        );
        assert!(written.ends_with(AFTER_MESH), "{written}");
        assert_eq!(
            fs::read_to_string(wizard.backup()).unwrap(),
            wizard.original
        );
        let mesh = &ctx.app.config.mesh;
        assert_eq!(mesh.display_name.as_deref(), Some("Ada's laptop"));
        assert_eq!(mesh.person_name.as_deref(), Some("Ada"));
        assert!(mesh.enabled);
        assert_eq!(mesh.brief, MeshBrief::Manual);

        let preview = render_changes(&[
            change("mesh.display_name", Some("old"), Some("Ada's laptop")),
            change("mesh.person_name", None, Some("Ada")),
            change("mesh.enabled", Some("false"), Some("true")),
            change("mesh.brief", Some("auto"), Some("manual")),
        ]);
        assert!(preview.contains(NOT_SET), "{preview}");
        assert_eq!(capture::stdout_lines(), [preview, WROTE.to_string()]);

        let requests = prompt_script::requests();
        let questions: Vec<_> = requests.iter().map(|req| req.question.as_str()).collect();
        assert_eq!(
            questions,
            [
                DISPLAY_NAME_QUESTION,
                DISPLAY_NAME_QUESTION,
                PERSON_NAME_QUESTION,
                SERVICE_QUESTION,
                JOIN_QUESTION,
                BRIEF_QUESTION,
                MAILBOX_QUESTION,
                WIDER_NETWORK_QUESTION,
                CONFIRM_QUESTION,
            ]
        );
        assert_eq!(
            requests[0].options,
            ["Keep \"old\"", TYPE_A_NEW_NAME, NO_NAME]
        );
        assert_eq!(requests[0].help.as_deref(), Some("Now: old"));
        assert_eq!(
            requests[3].options,
            [
                format!("Keep \"port {port}\""),
                DEFAULT_SERVICE.to_string(),
                NAMED_SERVICE.to_string(),
                TCP_SERVICE.to_string(),
            ]
        );
        assert_eq!(requests[3].help, Some(format!("Now: port {port}")));
        assert_eq!(requests[4].options, ["No", "Yes"]);
        assert_eq!(requests[5].options[0], BRIEF_OPTIONS[0].1);
        assert_eq!(
            requests[7].options,
            [ONLY_THIS_NETWORK, THROUGH_A_PUBLIC_ENTRY]
        );
        assert_eq!(requests[7].help, None);
        let confirm = requests.last().unwrap();
        assert_eq!(confirm.action, PromptAction::Confirm);
        assert_eq!(confirm.default, Some(json!(false)));
        assert_every_request_uses_the_glossary();
    }

    #[tokio::test]
    #[serial]
    async fn esc_at_any_question_changes_nothing() {
        let body = "  display_name: old\n  person_name: Old\n";
        const ANSWERS_BEFORE_THE_MAILBOX_LIST: usize = 5;
        let answered = [
            keep("old"),
            keep("Old"),
            selected(DEFAULT_SERVICE),
            selected("No"),
            selected(BRIEF_OPTIONS[0].1),
            keep_list(0),
        ];
        let mut cases: Vec<(Vec<Option<&str>>, Vec<PromptAnswer>)> = (0..=answered.len())
            .map(|asked| {
                let mut picks = answered[..asked].to_vec();
                picks.push(PromptAnswer::Cancelled);
                (Vec::new(), picks)
            })
            .collect();
        cases.push((vec![None], vec![selected(TYPE_A_NEW_NAME)]));
        cases.push((
            vec![Some("4242x"), None],
            vec![keep("old"), keep("Old"), selected(TCP_SERVICE)],
        ));
        cases.push((
            vec![None],
            vec![keep("old"), keep("Old"), selected(NAMED_SERVICE)],
        ));
        let mut adding = answered[..ANSWERS_BEFORE_THE_MAILBOX_LIST].to_vec();
        adding.push(selected(ADD_MAILBOX));
        cases.push((vec![None], adding));

        for (texts, picks) in cases {
            let wizard = Wizard::new(body, prompt_script::install_answers(&[], &texts, &picks));
            setup(&mut ctx(), None).await.unwrap();
            wizard.assert_untouched();
            assert_eq!(
                capture::stdout_lines(),
                [NOTHING_CHANGED],
                "{texts:?} {picks:?}"
            );
            assert_eq!(prompt_script::prompts_asked(), texts.len() + picks.len());
        }
    }

    #[tokio::test]
    #[serial]
    async fn esc_at_a_first_typed_name_changes_nothing() {
        let wizard = Wizard::new("", prompt_script::install_answers(&[], &[None], &[]));
        setup(&mut ctx(), None).await.unwrap();
        wizard.assert_untouched();
        assert_eq!(capture::stdout_lines(), [NOTHING_CHANGED]);
        let [req] = prompt_script::requests().try_into().unwrap();
        assert_eq!(req.action, PromptAction::Input);
        assert_eq!(req.question, DISPLAY_NAME_QUESTION);
    }

    #[tokio::test]
    #[serial]
    async fn no_at_the_confirm_changes_nothing() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!("  rnsd:\n    port: {port}\n"),
            prompt_script::install_answers(
                &[false],
                &[Some("Ada"), Some("")],
                &[
                    keep(&format!("port {port}")),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        let mut ctx = ctx();
        setup(&mut ctx, None).await.unwrap();
        wizard.assert_untouched();
        let preview = render_changes(&[change("mesh.display_name", None, Some("Ada"))]);
        assert_eq!(
            capture::stdout_lines(),
            [preview, NOTHING_CHANGED.to_string()]
        );
        assert_eq!(ctx.app.config.mesh.display_name, None);
    }

    #[tokio::test]
    #[serial]
    async fn without_a_terminal_only_the_usage_is_printed() {
        let usage = {
            let _capture = capture::install();
            MeshOutput.usage("", "setup");
            capture::stdout_lines()
        };
        assert!(!usage.is_empty());
        for body in ["", "  display_name: old\n"] {
            let wizard = Wizard::new(body, prompt_script::install_non_interactive());
            setup(&mut ctx(), None).await.unwrap();
            wizard.assert_untouched();
            assert_eq!(capture::stdout_lines(), usage, "{body:?}");
            assert_eq!(prompt_script::prompts_asked(), 0);
        }
    }

    #[tokio::test]
    #[serial]
    async fn answers_matching_the_file_ask_no_confirm() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!(
                "  display_name: old\n  enabled: true\n  propagation_nodes: [{SERVER}]\n  rnsd:\n    port: {port}\n"
            ),
            prompt_script::install_answers(
                &[],
                &[Some("  ")],
                &[
                    keep("old"),
                    keep(&format!("port {port}")),
                    selected("Yes"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(1),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        setup(&mut ctx(), None).await.unwrap();
        wizard.assert_untouched();
        assert_eq!(capture::stdout_lines(), [ALREADY_MATCH]);
        assert!(
            prompt_script::requests()
                .iter()
                .all(|req| req.action != PromptAction::Confirm)
        );
    }

    #[tokio::test]
    #[serial]
    async fn reaching_beyond_this_network_ends_with_the_command_that_finds_public_entries() {
        let (_listener, port) = listening();
        let wizard = Wizard::new(
            &format!("  display_name: old\n  rnsd:\n    port: {port}\n"),
            prompt_script::install_answers(
                &[],
                &[Some("")],
                &[
                    keep("old"),
                    keep(&format!("port {port}")),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(THROUGH_A_PUBLIC_ENTRY),
                ],
            ),
        );
        setup(&mut ctx(), None).await.unwrap();
        wizard.assert_untouched();
        assert_eq!(
            capture::stdout_lines(),
            [
                ALREADY_MATCH,
                "To reach sessions beyond this network, run:",
                "  .mesh network find",
            ]
        );
        assert!(COMMANDS.iter().any(|spec| {
            format!(".mesh {} {}", spec.group, spec.verb) == mesh_setup::FIND_WIDER_NETWORK_COMMAND
        }));
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn a_mesh_service_that_is_not_running_gets_the_install_line() {
        let port = crate::mesh::test_support::closed_port().await.to_string();
        let wizard = Wizard::new(
            "  display_name: old\n",
            prompt_script::install_answers(
                &[true],
                &[Some(""), Some(&port)],
                &[
                    keep("old"),
                    selected(TCP_SERVICE),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        setup(&mut ctx(), None).await.unwrap();
        let preview = render_changes(&[change("mesh.rnsd.port", None, Some(&port))]);
        assert_eq!(
            capture::stdout_lines(),
            [
                preview,
                WROTE.to_string(),
                SERVICE_NOT_RUNNING.to_string(),
                format!("  {}", mesh_setup::INSTALL_COMMAND_UNIX),
            ]
        );
        assert_ne!(wizard.written(), wizard.original);
    }

    #[tokio::test]
    #[serial]
    async fn a_bad_port_and_a_bad_mailbox_address_are_asked_again() {
        let (_listener, port) = listening();
        let port_text = port.to_string();
        let upper = SERVER.to_ascii_uppercase();
        let wizard = Wizard::new(
            "",
            prompt_script::install_answers(
                &[true],
                &[
                    Some("Ada"),
                    Some(""),
                    Some("0"),
                    Some("port"),
                    Some("65536"),
                    Some(&port_text),
                    Some("not-hex"),
                    Some(&upper),
                ],
                &[
                    selected(TCP_SERVICE),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    selected(ADD_MAILBOX),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        let mut ctx = ctx();
        setup(&mut ctx, None).await.unwrap();

        let mesh = &ctx.app.config.mesh;
        assert_eq!(mesh.rnsd.port, Some(port));
        assert_eq!(mesh.propagation_nodes, [SERVER]);
        assert_ne!(wizard.written(), wizard.original);
        let bad_port = crate::prompt::reask(BAD_PORT, PORT_QUESTION);
        let bad_address = crate::prompt::reask(BAD_MAILBOX_ADDRESS, MAILBOX_ADDRESS_QUESTION);
        let typed: Vec<_> = prompt_script::requests()
            .into_iter()
            .filter(|req| req.action == PromptAction::Input)
            .map(|req| req.question)
            .collect();
        assert_eq!(
            typed,
            [
                DISPLAY_NAME_QUESTION,
                PERSON_NAME_QUESTION,
                PORT_QUESTION,
                bad_port.as_str(),
                bad_port.as_str(),
                bad_port.as_str(),
                MAILBOX_ADDRESS_QUESTION,
                bad_address.as_str(),
            ]
        );
        assert_every_request_uses_the_glossary();
    }

    #[tokio::test]
    #[serial]
    async fn a_named_instance_is_asked_again_when_blank() {
        let wizard = Wizard::new(
            "  display_name: old\n",
            prompt_script::install_answers(
                &[true],
                &[Some(""), Some(" "), Some(" lab ")],
                &[
                    keep("old"),
                    selected(NAMED_SERVICE),
                    selected("No"),
                    selected(BRIEF_OPTIONS[0].1),
                    keep_list(0),
                    selected(ONLY_THIS_NETWORK),
                ],
            ),
        );
        let mut ctx = ctx();
        setup(&mut ctx, None).await.unwrap();

        assert_eq!(ctx.app.config.mesh.rnsd.instance.as_deref(), Some("lab"));
        assert_ne!(wizard.written(), wizard.original);
        let questions: Vec<_> = prompt_script::requests()
            .into_iter()
            .map(|req| req.question)
            .collect();
        assert_eq!(questions[3], INSTANCE_QUESTION);
        assert_eq!(
            questions[4],
            crate::prompt::reask(BLANK_INSTANCE, INSTANCE_QUESTION)
        );
        assert_every_request_uses_the_glossary();
    }

    #[tokio::test]
    #[serial]
    async fn the_wizard_refuses_in_a_sandbox_and_without_a_config_file() {
        let _script = prompt_script::install_answers(&[], &[], &[]);
        let _config = TestConfigDirGuard::new("mesh-setup-missing");
        let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
        let err = setup(&mut ctx(), None).await.unwrap_err().to_string();
        assert!(err.starts_with("There is no config file at "), "{err}");

        let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
        let err = setup(&mut ctx(), None).await.unwrap_err().to_string();
        assert_eq!(err, SANDBOX_REFUSAL);
        assert_eq!(prompt_script::prompts_asked(), 0);
    }

    #[test]
    #[serial]
    fn each_next_step_prints_its_own_lines() {
        let _capture = capture::install();
        print_next_steps(&[NextStep::ApplyWithOffOn, NextStep::FindWiderNetwork]);
        assert_eq!(
            capture::stdout_lines(),
            [
                APPLY_WITH_OFF_ON,
                mesh_setup::REACH_WIDER_NETWORK,
                "  .mesh network find"
            ]
        );

        let _capture = capture::install();
        print_next_steps(&[NextStep::InstallService {
            command: mesh_setup::INSTALL_COMMAND_WINDOWS,
        }]);
        assert_eq!(
            capture::stdout_lines(),
            [
                SERVICE_NOT_RUNNING.to_string(),
                format!("  {}", mesh_setup::INSTALL_COMMAND_WINDOWS),
            ]
        );
    }

    #[test]
    fn the_mesh_service_is_named_by_its_name_and_port() {
        let rnsd = |instance: Option<&str>, port: Option<u16>| MeshRnsd {
            instance: instance.map(str::to_string),
            port,
        };
        for (instance, port, shown) in [
            (None, Some(4242), "port 4242"),
            (Some("work"), Some(4242), "work on port 4242"),
            (Some("work"), None, "work"),
            (None, None, DEFAULT_SERVICE),
            (Some(" "), None, DEFAULT_SERVICE),
        ] {
            let text = service_text(&rnsd(instance, port));
            assert_eq!(text, shown);
            assert_glossary(&text);
        }
    }

    #[test]
    fn every_wizard_string_uses_the_glossary() {
        let texts = [
            SANDBOX_REFUSAL,
            DISPLAY_NAME_QUESTION,
            PERSON_NAME_QUESTION,
            TYPE_A_NEW_NAME,
            NO_NAME,
            SERVICE_QUESTION,
            DEFAULT_SERVICE,
            NAMED_SERVICE,
            TCP_SERVICE,
            INSTANCE_QUESTION,
            BLANK_INSTANCE,
            PORT_QUESTION,
            BAD_PORT,
            JOIN_QUESTION,
            BRIEF_QUESTION,
            MAILBOX_QUESTION,
            ADD_MAILBOX,
            MAILBOX_ADDRESS_QUESTION,
            BAD_MAILBOX_ADDRESS,
            WIDER_NETWORK_QUESTION,
            ONLY_THIS_NETWORK,
            THROUGH_A_PUBLIC_ENTRY,
            CONFIRM_QUESTION,
            WROTE,
            ALREADY_MATCH,
            NOT_SET,
        ];
        for text in texts.into_iter().chain(BRIEF_OPTIONS.map(|(_, text)| text)) {
            assert_glossary(text);
        }
    }
}
