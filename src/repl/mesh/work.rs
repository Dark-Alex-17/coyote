use super::*;
use crate::mesh::is_control_or_invisible;
use crate::mesh::trust::TRUST_TEXT_MAX_CHARS;
use crate::mesh::work::fields::{ParamDescriptor, ParamType};
use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, WORK_GRANT_WARNING, Why, WorkGrant};
use crate::runs::paths::RunsPaths;
use crate::utils::create_abort_signal;
use crate::worker::owner::{
    self, CardListing, GrantRow, LimitNotChanged, LiveLimit, ProfileRow, QueueView,
};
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
    let overrides = budget_overrides(&args);
    let scope = match args.profiles {
        Some(names) => ProfileScope::Named(names),
        None => ProfileScope::All,
    };
    let grant = WorkGrant::new(scope, overrides, args.label, args.note, SystemTime::now());
    let Ask { confirm, question } = work_grant_confirm(&ctx.app, &store, &identity, &grant)?;
    let disclosure = out_text_shown(&confirm.text().plain());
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
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    match work_grant_core(&cx, &identity, grant, Consent::Yes).await? {
        GrantOutcome::Done(outcome) => {
            say_outcome_always(outcome);
            Ok(())
        }
        GrantOutcome::SavedLimitFailed { saved, cause } => {
            Err(anyhow::Error::msg(cause).context(saved.text.plain()))
        }
    }
}

fn budget_overrides(args: &MutationArgs) -> BudgetOverrides {
    BudgetOverrides {
        concurrency: args.concurrency,
        max_queued: args.max_queued,
        max_tokens_per_day: args.max_tokens_per_day,
        max_cost_usd_per_day: args.max_cost_usd_per_day,
        run_timeout_secs: args.run_timeout_secs,
    }
}

/// The limit `.mesh work grant` reads from `flag` given `text`, or its refusal in the
/// verb's words, so a form field refuses a value as the command line would.
pub(crate) fn grant_flag_value(flag: &str, text: &str) -> Result<BudgetOverrides> {
    let value = quoted_pattern(text).unwrap_or_else(|| text.to_string());
    let args = parse_mutation_args(&format!("{flag} {value}"), "work", "grant")?;
    Ok(budget_overrides(&args))
}

/// A grant refusal without the verb help that ends it, for a screen that shows the
/// refusal beside the value it refuses.
pub(crate) fn without_verb_help(err: &anyhow::Error) -> String {
    let text = err.to_string();
    let help = format!(" {}", render_verb_help("work", "grant"));
    text.strip_suffix(&help).unwrap_or(&text).to_string()
}

/// The disclosure and question put before a grant is stored. Label and note are refused
/// here as the verb refuses them, since the disclosure shows them.
pub(crate) fn work_grant_confirm(
    app: &AppState,
    store: &TrustStore,
    identity: &str,
    grant: &WorkGrant,
) -> Result<Ask> {
    check_private_text("--label", grant.label.as_deref())?;
    check_private_text("--note", grant.note.as_deref())?;
    let runtime = live_runtime(app)?;
    let existed = store.work_grant(identity).is_some();
    let user = runtime.namer().user(Some(identity));
    Ok(Ask {
        confirm: Confirm::YesNo(grant_disclosure(grant, &user, existed).into()),
        question: grant_question(&user),
    })
}

pub(crate) fn grant_question(user: &str) -> String {
    format!("Grant {user} work on this machine?")
}

/// What storing a grant came to. The grant is stored before the run group limit is set,
/// so a failed limit step still leaves the grant in place: `saved` says so and `cause`
/// is why the limit was not set.
pub(crate) enum GrantOutcome {
    Done(CoreOutcome),
    SavedLimitFailed { saved: CoreOutcome, cause: String },
}

fn said(text: String) -> CoreOutcome {
    CoreOutcome {
        text: text.into(),
        warnings: Vec::new(),
    }
}

pub(crate) async fn work_grant_core(
    cx: &CoreCx<'_>,
    identity: &str,
    grant: WorkGrant,
    _consent: Consent,
) -> Result<GrantOutcome> {
    let runtime = live_runtime(cx.app)?;
    let store = runtime.trust();
    let user = runtime.namer().user(Some(identity));
    let existed = store.work_grant(identity).is_some();
    let concurrency = grant.overrides.concurrency;
    let profiles = profiles_text(&grant.profiles);
    let applied = match owner::apply_grant(&store, &RunsPaths::resolve(), identity, grant).await {
        Ok(applied) => applied,
        Err(err) if err.downcast_ref::<LimitNotChanged>().is_some() => {
            // `apply_grant` puts the marker on last, so it is the first link.
            let cause = err
                .chain()
                .skip(1)
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(": ");
            return Ok(GrantOutcome::SavedLimitFailed {
                saved: said(LimitNotChanged.to_string()),
                cause,
            });
        }
        Err(err) => return Err(err),
    };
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
    if !cx.app.config.mesh.worker.enabled {
        text.push_str(
            " Work is turned off here, so the grant takes no tasks until mesh.worker.enabled is true in config.yaml.",
        );
    }
    Ok(GrantOutcome::Done(said(text)))
}

/// The trust list refuses the same text at write; refusing it here keeps it out of the
/// preview too.
pub(crate) fn check_private_text(flag: &str, text: Option<&str>) -> Result<()> {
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
    lines.push(grant_covers_line(grant));
    if let Some(label) = &grant.label {
        lines.push(format!("Label: {label}"));
    }
    if let Some(note) = &grant.note {
        lines.push(format!("Note: {note}"));
    }
    if existed {
        lines.push(grant_replaces_line(user));
    }
    lines.join("\n")
}

pub(crate) fn grant_replaces_line(user: &str) -> String {
    format!(
        "It replaces the work grant {user} holds now and every limit stored in it; their run group keeps its current limit unless `--concurrency` is given."
    )
}

pub(crate) fn grant_covers_line(grant: &WorkGrant) -> String {
    format!(
        "The grant covers {} with {}.",
        profiles_text(&grant.profiles),
        limits_text(&grant.overrides)
    )
}

/// The `.mesh work grant` line that gives `user` this grant, with only the flags the
/// grant sets, in the order the usage lists them. A label or note the parser cannot read
/// back (one holding a double quote or starting with `--`) is quoted as it stands.
pub(crate) fn grant_command_line(user: &str, grant: &WorkGrant) -> String {
    let mut line = format!(".mesh work grant {user}");
    match &grant.profiles {
        ProfileScope::All => line.push_str(" --all-profiles"),
        ProfileScope::Named(names) => line.push_str(&format!(" --profiles {}", names.join(","))),
    }
    let overrides = &grant.overrides;
    if let Some(concurrency) = overrides.concurrency {
        line.push_str(&format!(" --concurrency {concurrency}"));
    }
    if let Some(queued) = overrides.max_queued {
        line.push_str(&format!(" --max-queued {queued}"));
    }
    if let Some(tokens) = overrides.max_tokens_per_day {
        line.push_str(&format!(" --max-tokens-per-day {tokens}"));
    }
    if let Some(cost) = overrides.max_cost_usd_per_day {
        line.push_str(&format!(" --max-cost-usd-per-day {}", cost.dollars()));
    }
    if let Some(secs) = overrides.run_timeout_secs {
        line.push_str(&format!(" --run-timeout-secs {secs}"));
    }
    for (flag, text) in [("--label", &grant.label), ("--note", &grant.note)] {
        if let Some(text) = text {
            let quoted = quoted_pattern(text).unwrap_or_else(|| format!("\"{text}\""));
            line.push_str(&format!(" {flag} {quoted}"));
        }
    }
    line
}

pub(crate) fn profiles_text(scope: &ProfileScope) -> String {
    match scope {
        ProfileScope::All => "all profiles".to_string(),
        ProfileScope::Named(names) => names.join(", "),
    }
}

pub(crate) fn running_at_once(concurrency: u32) -> String {
    match concurrency {
        0 => "with no limit on how many run at once".to_string(),
        limit => format!("{limit} at a time"),
    }
}

pub(crate) fn limits_text(overrides: &BudgetOverrides) -> String {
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
    let Ask { confirm, question } = work_revoke_confirm(&ctx.app, &store, &identity)?;
    let disclosure = out_text_shown(&confirm.text().plain());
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
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_always(work_revoke_core(&cx, &identity, Consent::Yes)?);
    Ok(())
}

/// The preview and question put before a grant is taken back; refused when `identity`
/// holds none.
pub(crate) fn work_revoke_confirm(
    app: &AppState,
    store: &TrustStore,
    identity: &str,
) -> Result<Ask> {
    let user = live_runtime(app)?.namer().user(Some(identity));
    if store.work_grant(identity).is_none() {
        bail!(
            "{user} holds no work grant, so there is nothing to take back; `.mesh work grants` lists the grants."
        );
    }
    Ok(Ask {
        confirm: Confirm::YesNo(
            format!(
                "This takes back the work grant of {user}: their sessions can no longer send this machine tasks."
            )
            .into(),
        ),
        question: format!("Take back the work grant of {user}?"),
    })
}

pub(crate) fn work_revoke_core(
    cx: &CoreCx<'_>,
    identity: &str,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let runtime = live_runtime(cx.app)?;
    let user = runtime.namer().user(Some(identity));
    owner::revoke(&runtime.trust(), identity)?;
    Ok(said(format!(
        "Took back the work grant of {user}; `.mesh work grant` gives one again."
    )))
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
    refuse_unsafe_task_id(task)?;
    live(ctx)?;
    let Ask { confirm, question } = work_cancel_confirm(&MeshPaths::from_env().cache_dir, task)?;
    let disclosure = out_text_shown(&confirm.text().plain());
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
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_always(work_cancel_core(&cx, task, Consent::Yes)?);
    Ok(())
}

fn refuse_unsafe_task_id(task: &str) -> Result<()> {
    if task.chars().any(is_control_or_invisible) {
        bail!(
            "'{}' is not a task id: it holds a control or invisible character; `.mesh work queue` lists the ids. {}",
            task.escape_debug(),
            render_verb_help("work", "cancel")
        );
    }
    Ok(())
}

/// The preview and question put before a task is cancelled; refused when `task` is not a
/// safe id or is not queued or running in the queue under `cache_dir`.
pub(crate) fn work_cancel_confirm(cache_dir: &Path, task: &str) -> Result<Ask> {
    refuse_unsafe_task_id(task)?;
    if !owner::open_task(cache_dir, task)? {
        bail!(
            "No task {task} is queued or running, so there is nothing to cancel; `.mesh work queue` lists the tasks."
        );
    }
    Ok(Ask {
        confirm: Confirm::YesNo(
            format!(
                "This cancels task {task}: the worker stops it and the session that sent it hears it was cancelled."
            )
            .into(),
        ),
        question: format!("Cancel task {task}?"),
    })
}

/// Cancels `task` in this user's queue; the worker stops it and tells its session.
/// Refused when `task` is not a safe id, so a caller that skips the confirm step still
/// cannot pass one through.
pub(crate) fn work_cancel_core(
    cx: &CoreCx<'_>,
    task: &str,
    _consent: Consent,
) -> Result<CoreOutcome> {
    refuse_unsafe_task_id(task)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    owner::cancel(
        &MeshPaths::from_env().cache_dir,
        task,
        now,
        cx.app.mesh.hooks(),
    )?;
    Ok(said(format!(
        "Cancelled task {task}; the worker stops it and tells the session that sent it."
    )))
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
    use crate::mesh::work::grant::{UsdAmount, Why};
    use crate::mesh::work::queue::WorkQueue;
    use crate::mesh::work::task::TaskRecord;
    use crate::testing::TestConfigDirGuard;
    use crate::worker::owner::{QueueRow, RequesterLoad, UNLIMITED_GROUP_LIMIT};
    use serial_test::serial;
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

    fn named(names: &[&str]) -> ProfileScope {
        ProfileScope::Named(names.iter().map(|name| name.to_string()).collect())
    }

    #[test]
    fn the_covers_line_names_the_profiles_and_the_limits() {
        let grant = held(None, None, None).grant;

        assert_eq!(
            grant_covers_line(&grant),
            "The grant covers coding, review with no limit on tasks at once, 2 queued."
        );
    }

    #[test]
    fn the_command_line_spells_only_the_flags_the_grant_sets() {
        let bea = WorkGrant::new(
            named(&["review-pr"]),
            BudgetOverrides::default(),
            Some("Bea's reviews".to_string()),
            None,
            UNIX_EPOCH,
        );
        let maki = WorkGrant::new(
            named(&["review-pr", "run-tests"]),
            BudgetOverrides {
                concurrency: Some(2),
                max_tokens_per_day: Some(50_000),
                run_timeout_secs: Some(1200),
                ..BudgetOverrides::default()
            },
            None,
            None,
            UNIX_EPOCH,
        );
        let everyone = WorkGrant::new(
            ProfileScope::All,
            BudgetOverrides::default(),
            None,
            None,
            UNIX_EPOCH,
        );

        assert_eq!(
            grant_command_line("bea", &bea),
            ".mesh work grant bea --profiles review-pr --label \"Bea's reviews\""
        );
        assert_eq!(
            grant_command_line("maki", &maki),
            ".mesh work grant maki --profiles review-pr,run-tests --concurrency 2 --max-tokens-per-day 50000 --run-timeout-secs 1200"
        );
        assert_eq!(
            grant_command_line("tia", &everyone),
            ".mesh work grant tia --all-profiles"
        );
    }

    #[test]
    fn the_command_line_parses_back_to_the_same_grant() {
        let grant = WorkGrant::new(
            named(&["coding", "review"]),
            BudgetOverrides {
                concurrency: Some(0),
                max_queued: Some(4),
                max_tokens_per_day: Some(50_000),
                max_cost_usd_per_day: UsdAmount::new(2.75),
                run_timeout_secs: Some(600),
            },
            Some("Bea's laptop, at home".to_string()),
            Some("for the release week".to_string()),
            UNIX_EPOCH,
        );

        let line = grant_command_line("bea", &grant);
        let rest = line.strip_prefix(".mesh work grant ").unwrap();
        let args = parse_mutation_args(rest, "work", "grant").unwrap();

        assert_eq!(args.positional, ["bea"]);
        assert_eq!(
            args.profiles,
            Some(vec!["coding".to_string(), "review".to_string()])
        );
        assert!(!args.all_profiles);
        assert_eq!(args.concurrency, grant.overrides.concurrency);
        assert_eq!(args.max_queued, grant.overrides.max_queued);
        assert_eq!(args.max_tokens_per_day, grant.overrides.max_tokens_per_day);
        assert_eq!(
            args.max_cost_usd_per_day,
            grant.overrides.max_cost_usd_per_day
        );
        assert_eq!(args.run_timeout_secs, grant.overrides.run_timeout_secs);
        assert_eq!(args.label, grant.label);
        assert_eq!(args.note, grant.note);
        assert!(!args.yes);

        let all = WorkGrant::new(
            ProfileScope::All,
            BudgetOverrides::default(),
            None,
            None,
            UNIX_EPOCH,
        );
        let line = grant_command_line("bea", &all);
        let args = parse_mutation_args(
            line.strip_prefix(".mesh work grant ").unwrap(),
            "work",
            "grant",
        )
        .unwrap();
        assert!(args.all_profiles);
        assert_eq!(args.profiles, None);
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
                    box_name: None,
                },
                QueueRow {
                    id: "t0002abc".to_string(),
                    requester: bob.clone(),
                    profile: "review".to_string(),
                    state: "running",
                    run_id: Some(42),
                    box_name: None,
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

    fn queue_one_task(cache_dir: &Path, id: &str) {
        let now = 1_700_000_000;
        let task = TaskRecord::admit(
            id.to_string(),
            "ab".repeat(16),
            "cd".repeat(16),
            "thread-1".to_string(),
            "coding".to_string(),
            now,
            None,
        );
        WorkQueue::open(cache_dir)
            .unwrap()
            .admit(task, now)
            .unwrap();
    }

    #[test]
    fn cancel_confirm_previews_the_cancel_and_refuses_a_bad_or_unknown_id() {
        let tmp = TempDir::new("work-cancel-confirm");
        queue_one_task(&tmp.path, "t0001abc");

        let Ask { confirm, question } = work_cancel_confirm(&tmp.path, "t0001abc").unwrap();
        assert_eq!(
            confirm.text().plain(),
            "This cancels task t0001abc: the worker stops it and the session that sent it hears it was cancelled."
        );
        assert_eq!(question, "Cancel task t0001abc?");

        let unknown = work_cancel_confirm(&tmp.path, "t0009abc")
            .err()
            .unwrap()
            .to_string();
        assert_eq!(
            unknown,
            "No task t0009abc is queued or running, so there is nothing to cancel; `.mesh work queue` lists the tasks."
        );
        let unsafe_id = work_cancel_confirm(&tmp.path, "t\u{7}x")
            .err()
            .unwrap()
            .to_string();
        assert_eq!(
            unsafe_id,
            format!(
                "'t\\u{{7}}x' is not a task id: it holds a control or invisible character; `.mesh work queue` lists the ids. {}",
                render_verb_help("work", "cancel")
            )
        );
    }

    #[test]
    #[serial]
    fn cancel_core_cancels_an_open_task() {
        let _guard = TestConfigDirGuard::new("work-cancel-core");
        let cache_dir = MeshPaths::from_env().cache_dir;
        fs::create_dir_all(&cache_dir).unwrap();
        queue_one_task(&cache_dir, "t0001abc");
        let app = AppState::test_with(|_| {});
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let outcome = work_cancel_core(&cx, "t0001abc", Consent::Yes).unwrap();

        assert_eq!(
            outcome.text.plain(),
            "Cancelled task t0001abc; the worker stops it and tells the session that sent it."
        );
        assert!(!owner::open_task(&cache_dir, "t0001abc").unwrap());
    }

    #[test]
    #[serial]
    fn cancel_core_refuses_a_bad_id_and_passes_on_the_queue_refusal() {
        let _guard = TestConfigDirGuard::new("work-cancel-core-refusals");
        let cache_dir = MeshPaths::from_env().cache_dir;
        fs::create_dir_all(&cache_dir).unwrap();
        queue_one_task(&cache_dir, "t0001abc");
        let app = AppState::test_with(|_| {});
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &app,
            abort: &abort,
            prompter: &crate::prompt::ScriptedPrompter::refusing(),
        };

        let unsafe_id = work_cancel_core(&cx, "t\u{7}x", Consent::Yes)
            .err()
            .unwrap()
            .to_string();
        assert_eq!(
            unsafe_id,
            refuse_unsafe_task_id("t\u{7}x").unwrap_err().to_string()
        );
        assert!(
            unsafe_id.starts_with("'t\\u{7}x' is not a task id: "),
            "{unsafe_id}"
        );

        let unknown = work_cancel_core(&cx, "t0009abc", Consent::Yes)
            .err()
            .unwrap()
            .to_string();
        let direct = owner::cancel(&cache_dir, "t0009abc", 1_700_000_000, app.mesh.hooks())
            .unwrap_err()
            .to_string();
        assert!(
            unknown.starts_with("Task t0009abc was not cancelled: "),
            "{unknown}"
        );
        assert_eq!(unknown, direct);
        assert!(owner::open_task(&cache_dir, "t0001abc").unwrap());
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

#[cfg(all(test, unix))]
mod core_tests;
