use super::*;
use crate::mesh::is_control_or_invisible;
use crate::mesh::trust::TRUST_TEXT_MAX_CHARS;
use crate::mesh::work::fields::{ParamDescriptor, ParamType};
use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, WORK_GRANT_WARNING, Why, WorkGrant};
use crate::runs::paths::RunsPaths;
use crate::worker::owner::{self, CardListing, GrantRow, LiveLimit, ProfileRow, QueueView};
use std::time::UNIX_EPOCH;

const GRANTS_TABLE_HEADER: [&str; 7] = [
    "user",
    "user ID",
    "profiles",
    "limits",
    "label",
    "note",
    "takes tasks",
];

const PROFILES_TABLE_HEADER: [&str; 4] = ["profile", "params", "default", "card"];

const QUEUE_TABLE_HEADER: [&str; 5] = ["task", "from", "profile", "state", "run"];

const LOAD_TABLE_HEADER: [&str; 4] = ["from", "queued", "running", "run limit"];

/// The one positional a work verb takes, refused with `missing` and the verb's help when
/// it is absent or empty.
fn one_positional<'a>(args: &'a MutationArgs, missing: &str, verb: &str) -> Result<&'a str> {
    match args.positional.first() {
        Some(token) if !token.is_empty() => Ok(token),
        _ => bail!("{missing} {}", render_verb_help("work", verb)),
    }
}

pub(super) async fn work_grant(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "work", "grant")?;
    let who = one_positional(&args, "Name the user to grant work to.", "grant")?;
    if args.profiles.is_some() && args.all_profiles {
        bail!(
            "Pass `--profiles` or `--all-profiles`, not both. {}",
            render_verb_help("work", "grant")
        );
    }
    check_private_text("--label", args.label.as_deref())?;
    check_private_text("--note", args.note.as_deref())?;
    let runtime = live(ctx)?;
    let (identity, _) = user_target(ctx, who)?;
    let store = runtime.trust();
    let worker = &ctx.app.config.mesh.worker;
    let scope = match args.profiles {
        Some(names) => ProfileScope::Named(names),
        None => ProfileScope::All,
    };
    let overrides = BudgetOverrides {
        concurrency: args.concurrency,
        max_queued: args.max_queued,
        max_tokens_per_day: args.max_tokens_per_day,
        max_cost_usd_per_day: args.max_cost_usd_per_day,
        run_timeout_secs: args.run_timeout_secs,
    };
    let grant = WorkGrant::new(scope, overrides, args.label, args.note, SystemTime::now());
    let user = runtime.namer().user(Some(&identity));
    let existed = store.work_grant(&identity).is_some();
    let disclosure = out_text_shown(&grant_disclosure(&grant, &user, existed));
    let question = format!("Grant {user} work on this machine?");
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &disclosure,
        &question,
        "--yes",
        args.yes,
    )? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    let concurrency = grant.overrides.concurrency;
    let profiles = profiles_text(&grant.profiles);
    let applied = owner::apply_grant(&store, &RunsPaths::resolve(), &identity, grant).await?;
    let lead = if existed {
        format!("Updated the work grant of {user}")
    } else {
        format!("Granted {user} work")
    };
    let mut text = format!("{lead}: their sessions may send this machine tasks under {profiles}.");
    if applied.group_limit_changed
        && let Some(concurrency) = concurrency
    {
        text.push_str(&format!(
            " Their tasks now run {}.",
            running_at_once(concurrency)
        ));
    }
    if !worker.enabled {
        text.push_str(
            " Work is turned off here, so the grant takes no tasks until mesh.worker.enabled is true in config.yaml.",
        );
    }
    out_text(&text);
    Ok(())
}

/// The trust list refuses the same text at write; refusing it here keeps it out of the
/// preview too.
fn check_private_text(flag: &str, text: Option<&str>) -> Result<()> {
    let Some(text) = text else {
        return Ok(());
    };
    if text.chars().count() > TRUST_TEXT_MAX_CHARS {
        bail!(
            "`{flag}` takes at most {TRUST_TEXT_MAX_CHARS} characters; shorten it. {}",
            render_verb_help("work", "grant")
        );
    }
    if text.chars().any(is_control_or_invisible) {
        bail!(
            "`{flag}` holds a control or invisible character; type it as plain text. {}",
            render_verb_help("work", "grant")
        );
    }
    Ok(())
}

/// What a grant lets its holder do, shown before it is stored: the warning, every time,
/// then the whole grant, since a re-grant replaces every stored limit the old one set.
fn grant_disclosure(grant: &WorkGrant, user: &str, existed: bool) -> String {
    let mut lines = vec![WORK_GRANT_WARNING.to_string()];
    lines.push(format!(
        "The grant covers {} with {}.",
        profiles_text(&grant.profiles),
        limits_text(&grant.overrides)
    ));
    if let Some(label) = &grant.label {
        lines.push(format!("Label: {label}"));
    }
    if let Some(note) = &grant.note {
        lines.push(format!("Note: {note}"));
    }
    if existed {
        lines.push(format!(
            "It replaces the work grant {user} holds now and every limit stored in it; their run group keeps its current limit unless `--concurrency` is given."
        ));
    }
    lines.join("\n")
}

fn profiles_text(scope: &ProfileScope) -> String {
    match scope {
        ProfileScope::All => "all profiles".to_string(),
        ProfileScope::Named(names) => names.join(", "),
    }
}

fn running_at_once(concurrency: u32) -> String {
    match concurrency {
        0 => "with no limit on how many run at once".to_string(),
        limit => format!("{limit} at a time"),
    }
}

fn limits_text(overrides: &BudgetOverrides) -> String {
    let mut parts = Vec::new();
    if let Some(concurrency) = overrides.concurrency {
        parts.push(match concurrency {
            0 => "no limit on tasks at once".to_string(),
            limit => format!("{limit} at once"),
        });
    }
    if let Some(queued) = overrides.max_queued {
        parts.push(format!("{queued} queued"));
    }
    if let Some(tokens) = overrides.max_tokens_per_day {
        parts.push(format!("{tokens} tokens a day"));
    }
    if let Some(cost) = overrides.max_cost_usd_per_day {
        parts.push(format!("${:.2} a day", cost.dollars()));
    }
    if let Some(secs) = overrides.run_timeout_secs {
        parts.push(format!("{secs}s a run"));
    }
    if parts.is_empty() {
        "the worker's default limits".to_string()
    } else {
        parts.join(", ")
    }
}

pub(super) fn work_revoke(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "work", "revoke")?;
    let who = one_positional(
        &args,
        "Name the user whose work grant to take back.",
        "revoke",
    )?;
    let runtime = live(ctx)?;
    let (identity, _) = user_target(ctx, who)?;
    let store = runtime.trust();
    let user = runtime.namer().user(Some(&identity));
    if store.work_grant(&identity).is_none() {
        bail!(
            "{user} holds no work grant, so there is nothing to take back; `.mesh work grants` lists the grants."
        );
    }
    let disclosure = out_text_shown(&format!(
        "This takes back the work grant of {user}: their sessions can no longer send this machine tasks."
    ));
    let question = format!("Take back the work grant of {user}?");
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &disclosure,
        &question,
        "--yes",
        args.yes,
    )? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    owner::revoke(&store, &identity)?;
    out_text(&format!(
        "Took back the work grant of {user}; `.mesh work grant` gives one again."
    ));
    Ok(())
}

pub(super) fn work_grants(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let who = optional_positional(rest, "work", "grants")?;
    let runtime = live(ctx)?;
    let only = match who {
        Some(who) => Some(user_target(ctx, &who)?.0),
        None => None,
    };
    let rows = owner::grant_rows(
        &runtime.trust(),
        ctx.app.config.mesh.worker.enabled,
        &runtime.known_sessions(),
        only.as_deref(),
    );
    MeshOutput.say(render_grants(&rows));
    Ok(())
}

/// The grants as a table. Holders' names can be their own advertised text, so the table
/// is quoted as it stands; labels and notes were typed by hand into the trust list, so
/// they are cleaned before they are shown.
fn render_grants(rows: &[GrantRow]) -> NoticeText {
    if rows.is_empty() {
        return NoticeText::from(
            "No work grants. `.mesh work grant <user>` lets a user's sessions send this machine tasks.",
        );
    }
    let mut table = mesh_table(&GRANTS_TABLE_HEADER);
    let shown = |text: &Option<String>| {
        text.as_deref()
            .and_then(|text| display_text(text, TRUST_TEXT_MAX_CHARS))
            .unwrap_or_default()
    };
    for row in rows {
        let takes = match row.inert {
            None => "yes".to_string(),
            Some(why) => format!("inert: {}", why.text()),
        };
        table.add_row([
            row.holder.clone(),
            short(&row.identity).to_string(),
            profiles_text(&row.grant.profiles),
            limits_text(&row.grant.overrides),
            shown(&row.grant.label),
            shown(&row.grant.note),
            takes,
        ]);
    }
    joined_text(
        [
            NoticeText::default().peer(table.to_string()),
            NoticeText::from(format!(
                "{}. Labels and notes are yours alone and never sent; `.mesh work revoke <user>` takes a grant back.",
                plural(rows.len(), "work grant", "work grants")
            )),
        ],
        "\n",
    )
}

pub(super) fn work_profiles(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], "work", "profiles")?;
    live(ctx)?;
    let rows = owner::profile_rows(&ctx.app.config.mesh.worker)?;
    MeshOutput.say(render_profiles(&rows));
    Ok(())
}

fn render_profiles(rows: &[ProfileRow]) -> NoticeText {
    if rows.is_empty() {
        return NoticeText::from(
            "No worker profiles. They are set in mesh.worker.profiles in config.yaml.",
        );
    }
    let mut table = mesh_table(&PROFILES_TABLE_HEADER);
    for row in rows {
        let params = match &row.params {
            None => "cannot be described".to_string(),
            Some(params) if params.is_empty() => "none".to_string(),
            Some(params) => params.iter().map(param_text).collect::<Vec<_>>().join(", "),
        };
        let card = match row.card {
            CardListing::WithParams => "name and params",
            CardListing::NameOnly => "name only",
            CardListing::Absent => "not listed",
        };
        table.add_row([
            row.name.clone(),
            params,
            if row.default { "default" } else { "" }.to_string(),
            card.to_string(),
        ]);
    }
    joined_text(
        [
            NoticeText::default().peer(table.to_string()),
            NoticeText::from(format!(
                "{}. The card column is what a session you granted work sees of each; profiles change in mesh.worker.profiles in config.yaml.",
                plural(rows.len(), "profile", "profiles")
            )),
        ],
        "\n",
    )
}

fn param_text(param: &ParamDescriptor) -> String {
    let kind = match param.kind {
        ParamType::Str => "str",
        ParamType::Uint => "uint",
        ParamType::Bool => "bool",
    };
    let required = if param.required { ", required" } else { "" };
    format!("{} ({kind}{required})", param.name)
}

pub(super) async fn work_queue(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let who = optional_positional(rest, "work", "queue")?;
    let runtime = live(ctx)?;
    let only = match who {
        Some(who) => Some(user_target(ctx, &who)?.0),
        None => None,
    };
    let view = owner::queue_view(
        &MeshPaths::from_env().cache_dir,
        &RunsPaths::resolve(),
        only.as_deref(),
    )
    .await?;
    MeshOutput.say(render_queue(&runtime.namer(), &view, only.as_deref()));
    Ok(())
}

fn render_queue(namer: &Namer, view: &QueueView, only: Option<&str>) -> NoticeText {
    if view.tasks.is_empty() {
        return match only {
            Some(identity) => NoticeText::from("No tasks from ")
                .peer(namer.user(Some(identity)))
                .frame(" are queued or running."),
            None => NoticeText::from("No tasks are queued or running on this machine's worker."),
        };
    }
    let mut tasks = mesh_table(&QUEUE_TABLE_HEADER);
    let shown = |text: &str| display_text(text, TRUST_TEXT_MAX_CHARS).unwrap_or_default();
    for row in &view.tasks {
        tasks.add_row([
            shown(&row.id),
            namer.user(Some(&row.requester)),
            shown(&row.profile),
            row.state.to_string(),
            row.run_id.map(|id| id.to_string()).unwrap_or_default(),
        ]);
    }
    let mut loads = mesh_table(&LOAD_TABLE_HEADER);
    for load in &view.requesters {
        loads.add_row([
            namer.user(Some(&load.identity)),
            load.queued.to_string(),
            load.running.to_string(),
            LiveLimit::of(load.limit).text(),
        ]);
    }
    joined_text(
        [
            NoticeText::default().peer(tasks.to_string()),
            NoticeText::default().peer(loads.to_string()),
            NoticeText::from(format!(
                "{}. `.mesh work cancel <task id>` cancels one.",
                plural(view.tasks.len(), "task", "tasks")
            )),
        ],
        "\n",
    )
}

pub(super) fn work_cancel(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "work", "cancel")?;
    let task = one_positional(
        &args,
        "Name the task to cancel by its id; `.mesh work queue` lists them.",
        "cancel",
    )?;
    if task.chars().any(is_control_or_invisible) {
        bail!(
            "'{}' is not a task id: it holds a control or invisible character; `.mesh work queue` lists the ids. {}",
            task.escape_debug(),
            render_verb_help("work", "cancel")
        );
    }
    live(ctx)?;
    let cache_dir = MeshPaths::from_env().cache_dir;
    if !owner::open_task(&cache_dir, task)? {
        bail!(
            "No task {task} is queued or running, so there is nothing to cancel; `.mesh work queue` lists the tasks."
        );
    }
    let disclosure = out_text_shown(&format!(
        "This cancels task {task}: the worker stops it and the session that sent it hears it was cancelled."
    ));
    let question = format!("Cancel task {task}?");
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &disclosure,
        &question,
        "--yes",
        args.yes,
    )? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    owner::cancel(&cache_dir, task, now, ctx.app.mesh.hooks())?;
    out_text(&format!(
        "Cancelled task {task}; the worker stops it and tells the session that sent it."
    ));
    Ok(())
}

/// What one person's work grant amounts to here, read once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct WorkFacts {
    /// The `work:` line of `.mesh people info <user>`.
    pub(crate) line: String,
    pub(crate) grant: Option<WorkGrant>,
    /// Why the grant cannot take tasks now; `None` when it can or there is none.
    pub(crate) inert: Option<Why>,
}

pub(crate) fn work_facts(runtime: &MeshRuntime, worker_enabled: bool, identity: &str) -> WorkFacts {
    facts_of(
        &runtime.trust(),
        worker_enabled,
        &runtime.known_sessions(),
        identity,
    )
}

fn facts_of(
    store: &TrustStore,
    worker_enabled: bool,
    known_sessions: &[(String, String)],
    identity: &str,
) -> WorkFacts {
    let rows = owner::grant_rows(store, worker_enabled, known_sessions, Some(identity));
    let Some(row) = rows.into_iter().next() else {
        return WorkFacts {
            line: "work: none".to_string(),
            grant: None,
            inert: None,
        };
    };
    let line = match row.inert {
        Some(why) => format!("work: granted, inert: {}", why.text()),
        None => format!("work: granted ({})", profiles_text(&row.grant.profiles)),
    };
    WorkFacts {
        line,
        grant: Some(row.grant),
        inert: row.inert,
    }
}

/// The `work:` line of `.mesh people info <user>`.
pub(super) fn work_status_line(
    runtime: &MeshRuntime,
    worker_enabled: bool,
    identity: &str,
) -> String {
    work_facts(runtime, worker_enabled, identity).line
}

/// The line under `.mesh people list` saying whether this config takes work and how many
/// users hold a grant; `None` when it takes none and nobody holds one.
pub(super) fn work_footer(store: &TrustStore, worker_enabled: bool) -> Option<String> {
    let held = store.work_grants().len();
    if !worker_enabled && held == 0 {
        return None;
    }
    let holders = format!(
        "{} {}",
        plural(held, "user", "users"),
        if held == 1 { "holds" } else { "hold" }
    );
    Some(if worker_enabled {
        format!(
            "This config takes work, and {holders} a work grant; `.mesh work grants` lists them."
        )
    } else {
        format!(
            "This config takes no work (mesh.worker.enabled is false), though {holders} a work grant; `.mesh work grants` lists them."
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::{TempDir, fake_hash};
    use crate::mesh::trust::TRUST_FILE_VERSION;
    use crate::mesh::work::grant::Why;
    use crate::worker::owner::{QueueRow, RequesterLoad, UNLIMITED_GROUP_LIMIT};
    use std::fs;
    use std::time::Duration;

    fn held(label: Option<&str>, note: Option<&str>, inert: Option<Why>) -> GrantRow {
        GrantRow {
            identity: "ab".repeat(16),
            holder: "bea".to_string(),
            grant: WorkGrant::new(
                ProfileScope::Named(vec!["coding".to_string(), "review".to_string()]),
                BudgetOverrides {
                    concurrency: Some(0),
                    max_queued: Some(2),
                    ..BudgetOverrides::default()
                },
                label.map(str::to_string),
                note.map(str::to_string),
                UNIX_EPOCH + Duration::from_secs(1_700_000_000),
            ),
            inert,
        }
    }

    #[test]
    fn the_grants_listing_cleans_hand_edited_label_and_note_and_marks_inert_grants() {
        let rows = [
            held(
                Some("bea's \u{1b}[31mlaptop"),
                Some("for\u{7} the \u{202e}release"),
                Some(Why::WorkOff),
            ),
            held(None, None, None),
        ];

        let text = render_grants(&rows).plain();

        assert!(!text.contains(['\u{1b}', '\u{7}', '\u{202e}']), "{text:?}");
        for shown in [
            "laptop",
            "release",
            "inert: work is turned off here",
            "coding, review",
            "no limit on tasks at once, 2 queued",
            "2 work grants.",
        ] {
            assert!(text.contains(shown), "{shown}: {text}");
        }
        assert_eq!(text.matches("inert:").count(), 1, "{text}");
    }

    #[test]
    fn the_grant_disclosure_shows_the_warning_and_the_whole_new_grant() {
        let grant = held(Some("bea's laptop"), None, None).grant;

        let fresh = grant_disclosure(&grant, "bea", false);
        let again = grant_disclosure(&grant, "bea", true);

        assert_eq!(
            fresh,
            [
                WORK_GRANT_WARNING,
                "The grant covers coding, review with no limit on tasks at once, 2 queued.",
                "Label: bea's laptop",
            ]
            .join("\n")
        );
        assert_eq!(
            again,
            format!(
                "{fresh}\nIt replaces the work grant bea holds now and every limit stored in it; their run group keeps its current limit unless `--concurrency` is given."
            )
        );
        let plain = grant_disclosure(
            &WorkGrant::new(
                ProfileScope::All,
                BudgetOverrides::default(),
                None,
                None,
                UNIX_EPOCH,
            ),
            "you",
            false,
        );
        assert_eq!(
            plain,
            format!(
                "{WORK_GRANT_WARNING}\nThe grant covers all profiles with the worker's default limits."
            )
        );
    }

    fn profile(name: &str, default: bool, card: CardListing) -> ProfileRow {
        ProfileRow {
            name: name.to_string(),
            default,
            params: Some(vec![ParamDescriptor {
                name: "repo".to_string(),
                kind: ParamType::Str,
                required: true,
                max_chars: None,
                values: None,
                pattern: false,
            }]),
            card,
        }
    }

    #[test]
    fn the_profiles_listing_shows_params_the_default_and_the_card() {
        let mut bare = profile("notes", false, CardListing::Absent);
        bare.params = None;
        let rows = [
            profile("coding", true, CardListing::WithParams),
            profile("shell", false, CardListing::NameOnly),
            bare,
        ];

        let text = render_profiles(&rows).plain();

        for header in PROFILES_TABLE_HEADER {
            assert!(text.contains(header), "{header}: {text}");
        }
        let line_of = |name: &str| {
            text.lines()
                .find(|line| line.contains(name))
                .unwrap_or_else(|| panic!("{name}: {text}"))
                .to_string()
        };
        let coding = line_of("coding");
        for cell in ["repo (str, required)", "default", "name and params"] {
            assert!(coding.contains(cell), "{cell}: {coding}");
        }
        let shell = line_of("shell");
        for cell in ["repo (str, required)", "name only"] {
            assert!(shell.contains(cell), "{cell}: {shell}");
        }
        assert!(!shell.contains("default"), "{shell}");
        let notes = line_of("notes");
        for cell in ["cannot be described", "not listed"] {
            assert!(notes.contains(cell), "{cell}: {notes}");
        }
        assert!(text.contains("3 profiles."), "{text}");
    }

    #[test]
    fn the_queue_listing_shows_each_task_and_each_requester_load_cleaned() {
        let (alice, bob) = ("ab".repeat(16), "ef".repeat(16));
        let view = QueueView {
            tasks: vec![
                QueueRow {
                    id: "t0001\u{1b}[31mabc".to_string(),
                    requester: alice.clone(),
                    profile: "cod\u{202e}ing".to_string(),
                    state: "admitted",
                    run_id: None,
                },
                QueueRow {
                    id: "t0002abc".to_string(),
                    requester: bob.clone(),
                    profile: "review".to_string(),
                    state: "running",
                    run_id: Some(42),
                },
            ],
            requesters: vec![
                RequesterLoad {
                    identity: alice.clone(),
                    queued: 1,
                    running: 0,
                    limit: Some(UNLIMITED_GROUP_LIMIT),
                },
                RequesterLoad {
                    identity: bob.clone(),
                    queued: 0,
                    running: 1,
                    limit: None,
                },
            ],
        };

        let text = render_queue(&Namer::default(), &view, None).plain();

        assert!(!text.contains(['\u{1b}', '\u{202e}']), "{text:?}");
        for header in QUEUE_TABLE_HEADER.iter().chain(LOAD_TABLE_HEADER.iter()) {
            assert!(text.contains(header), "{header}: {text}");
        }
        let running = text
            .lines()
            .find(|line| line.contains("t0002abc"))
            .unwrap_or_else(|| panic!("{text}"));
        for cell in ["review", "running", "42"] {
            assert!(running.contains(cell), "{cell}: {running}");
        }
        for shown in ["abc", "ing", "admitted", "unlimited", "unknown", "2 tasks."] {
            assert!(text.contains(shown), "{shown}: {text}");
        }
    }

    fn store_knowing(tmp: &TempDir, identity: &str) -> TrustStore {
        let ts = "2023-11-14T22:13:20Z";
        fs::create_dir_all(tmp.path.join("mesh")).unwrap();
        fs::write(
            tmp.path.join("mesh").join("trust.yaml"),
            format!(
                "version: {TRUST_FILE_VERSION}\nidentities:\n  {identity}:\n    added_at: {ts}\n    last_seen_at: {ts}\n    note: null\n    all_destinations: true\n"
            ),
        )
        .unwrap();
        TrustStore::open(&tmp.path).unwrap()
    }

    #[test]
    fn work_facts_say_none_granted_or_inert_with_the_grant_and_why() {
        let tmp = TempDir::new("work-facts");
        let alice = fake_hash(0x11);
        let store = store_knowing(&tmp, &alice);
        let sessions = vec![(alice.clone(), fake_hash(0x33))];

        assert_eq!(
            facts_of(&store, true, &sessions, &alice),
            WorkFacts {
                line: "work: none".to_string(),
                grant: None,
                inert: None,
            }
        );

        let grant = held(None, None, None).grant;
        store.set_work_grant(&alice, grant.clone()).unwrap();
        assert_eq!(
            facts_of(&store, true, &sessions, &alice),
            WorkFacts {
                line: "work: granted (coding, review)".to_string(),
                grant: Some(grant.clone()),
                inert: None,
            }
        );
        assert_eq!(
            facts_of(&store, false, &sessions, &alice),
            WorkFacts {
                line: "work: granted, inert: work is turned off here".to_string(),
                grant: Some(grant),
                inert: Some(Why::WorkOff),
            }
        );
    }
}
