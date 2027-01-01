use super::*;
use crate::config::Session;
use crate::mesh::MeshSlot;

pub(crate) const MESH_NEEDS_SESSION: &str = "Mesh needs a session: your address on the mesh comes from an id kept in the session file. Run `.session <name>` first.";
pub(super) const ROTATE_NEEDS_OFF: &str = "Mesh is on. Run `.mesh off` first; your user ID is replaced only while no session on this config dir is on the mesh, then `.mesh on` goes online under the new one.";
const MESH_OFF_IN_WORKER_RUN: &str =
    "The mesh stays off inside a worker run, whatever the config says.";

pub(super) async fn turn_on(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_args(rest, &["--yes", "--fresh"], "", "on")?;
    join(
        ctx,
        JoinOptions {
            yes: args.has("--yes"),
            fresh: args.has("--fresh"),
            preview: true,
        },
    )
    .await
}

/// Whether this session should join on its own right now: config.yaml asked for it,
/// nothing in this run said otherwise (`.mesh off` rewrites the in-memory `mesh.enabled`,
/// and `.mesh on` restores it), no node is running, and this is a top-level session of
/// any mode rather than an envoy run, a child, or a macro. The join itself refuses
/// without a session. A worker run never joins.
pub(crate) fn autostart_wanted(ctx: &RequestContext) -> bool {
    ctx.owns_mesh_session()
        && !ctx.macro_flag
        && ctx.mesh_enabled_in_config
        && ctx.app.config.mesh.enabled
        && ctx.app.mesh.get().is_none()
        && !crate::utils::worker_run_exec()
}

/// Joins the mesh for this session because config.yaml asked for it: `.mesh on --yes`
/// without the preview, so a session start prints the one joined line and any warning.
pub(crate) async fn autostart(ctx: &mut RequestContext) -> Result<()> {
    join(
        ctx,
        JoinOptions {
            yes: true,
            fresh: false,
            preview: false,
        },
    )
    .await
}

/// The one join site behind every REPL path that enters a session: `.session <name>`,
/// `.agent <name> <session>` (an agent's default session included), and a macro run
/// from the prompt whose steps left a session entered. Joins when `autostart_wanted`
/// says so and tells a refused join like any other error while the session stays
/// entered; nothing happens without a session, since the join would only refuse. The
/// REPL loop around the command refreshes the envoy and hook bridges once it returns.
pub(crate) async fn after_session_entered(ctx: &mut RequestContext) {
    if ctx.session.is_none() || !autostart_wanted(ctx) {
        return;
    }
    if let Err(err) = autostart(ctx).await {
        // The REPL's own error rendering, so the refusal looks the same as a typed
        // `.mesh on` that failed, followed by the blank line the REPL leaves after one.
        crate::render::render_command_error(
            crate::mesh::notify::MeshVerbError::wrap(err),
            ctx.command_prefix(),
        );
        out_text("");
    }
}

struct JoinOptions {
    yes: bool,
    fresh: bool,
    /// Whether the preview of what leaves the machine is printed; a typed `.mesh on`
    /// prints it, autostart does not, since config.yaml already decided.
    preview: bool,
}

async fn join(ctx: &mut RequestContext, options: JoinOptions) -> Result<()> {
    let JoinOptions {
        yes,
        fresh,
        preview,
    } = options;
    let mut plan = JoinPlan::prepare(ctx, fresh)?;
    let config = ctx.app.config.mesh.clone();
    let mut shown = Vec::new();
    if preview {
        let open_invites = fresh.then(|| open_invite_count(ctx));
        let text = render_on_preview(&config, &plan.session_name, open_invites, shared_count(ctx));
        shown.push(out_text_shown(&text));
    }
    // Taken so the join's report does not repeat it.
    if let Some(warning) = plan.cwd_warning.take() {
        let warning = live_prefix().render_hints(&warning).into_owned();
        err_path_text(&warning);
        shown.push(warning);
    }
    let shown = shown.join("\n");
    if !confirm_or_flag_showing(
        ctx.prompter.as_ref(),
        &on_confirm(&config).text().plain(),
        (!shown.is_empty()).then_some(shown.as_str()),
        "--yes",
        yes,
    )? {
        out_text("Mesh stays off.");
        return Ok(());
    }
    say_outcome_always(turn_on_core(ctx, plan, Consent::Yes).await?);
    Ok(())
}

/// A join read from the context and ready to run away from it: `prepare` needs the
/// context, `start` does not, so a host that must not wait can run `start` on a task
/// and settle the result at a later request boundary (`MeshSlot::begin_join`,
/// `RequestContext::settle_mesh_join`).
pub(crate) struct JoinPlan {
    config: MeshConfig,
    function_calling_support: bool,
    session_name: String,
    fresh: bool,
    /// The start runs against a copy so a refused start leaves the live session's id, and
    /// the on-disk state keyed by it, exactly as it was. Only `mesh_instance_id` is copied
    /// back, which relies on `MeshRuntime::start` touching nothing else on the trial.
    trial: Session,
    paths: MeshPaths,
    options: NodeOptions,
    cwd_warning: Option<String>,
}

/// What a started join reports. `lines` are the joined line and, on the first start
/// that seeded the self-trust grant, the notice about it; `warnings` are the working
/// directory warning and the interfaces the node came up without. `instance_id` is the
/// id the node runs under, for the caller to copy into the live session.
pub(crate) struct JoinedNode {
    pub(crate) instance_id: Option<String>,
    pub(crate) lines: Vec<String>,
    pub(crate) warnings: Vec<String>,
}

impl JoinPlan {
    /// Everything a join needs from the context, without asking anyone: refuses while a
    /// inside a worker run, while a node runs, when the config would be invalid with the
    /// mesh on, and without a session; then takes the session's name, a trial copy of the
    /// session, the running agent and the slot's hooks. The working directory warning is
    /// kept for `start` to report rather than printed.
    pub(crate) fn prepare(ctx: &RequestContext, fresh: bool) -> Result<Self> {
        if crate::utils::worker_run_exec() {
            bail!(MESH_OFF_IN_WORKER_RUN);
        }
        if ctx.app.mesh.get().is_some() {
            bail!(MESH_ALREADY_ON);
        }
        let config = ctx.app.config.mesh.clone();
        let function_calling_support = ctx.app.config.function_calling_support;
        let mut enabled_view = config.clone();
        enabled_view.enabled = true;
        enabled_view.validate(function_calling_support)?;
        let Some(session) = ctx.session.as_ref() else {
            bail!(MESH_NEEDS_SESSION);
        };
        let cwd_warning = cwd_warning(&env::current_dir()?, dirs::home_dir().as_deref());
        let mut trial = session.clone();
        if fresh {
            trial.remint_mesh_instance_id();
        }
        Ok(Self {
            config,
            function_calling_support,
            session_name: session.name().to_string(),
            fresh,
            trial,
            paths: MeshPaths::from_env(),
            options: NodeOptions {
                hooks: ctx.app.mesh.hooks(),
                agent: running_agent(ctx),
                ..NodeOptions::default()
            },
            cwd_warning,
        })
    }

    /// Starts the node under `paths` instead of the config and cache dirs of the
    /// environment.
    #[cfg(all(test, unix))]
    pub(crate) fn with_paths(mut self, paths: MeshPaths) -> Self {
        self.paths = paths;
        self
    }

    /// Starts the node and installs it in `slot`. Prints nothing: what a join tells the
    /// human comes back in the `JoinedNode`. The session's id, the in-memory
    /// `mesh.enabled` and the tool catalogs are the caller's to update, since they live
    /// on the context.
    pub(crate) async fn start(self, slot: Arc<MeshSlot>) -> Result<JoinedNode> {
        let Self {
            config,
            function_calling_support,
            session_name,
            fresh,
            mut trial,
            paths,
            options,
            cwd_warning,
        } = self;
        let runtime = MeshRuntime::start(
            &config,
            function_calling_support,
            &mut trial,
            paths,
            options,
        )
        .await?;
        slot.install(Arc::clone(&runtime))?;
        let mut lines = vec![joined_line(
            &session_name,
            &runtime.current_destination_hash(),
            fresh,
        )];
        if runtime.self_trust_seeded_on_upgrade() {
            lines.push(self_trust_notice(runtime.fingerprint()));
        }
        let warnings = cwd_warning
            .into_iter()
            .chain(interface_warnings(&runtime.interface_states()))
            .collect();
        Ok(JoinedNode {
            instance_id: trial.mesh_instance_id().map(str::to_string),
            lines,
            warnings,
        })
    }
}

/// Starts the node for the session and puts the mesh__* tools in the catalogs. It writes
/// the session's instance id and the in-memory `mesh.enabled`, so it needs the context.
/// Every line but the last is printed as it comes; the last is the outcome's text.
pub(crate) async fn turn_on_core(
    ctx: &mut RequestContext,
    plan: JoinPlan,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let node = plan.start(Arc::clone(&ctx.app.mesh)).await?;
    ctx.adopt_joined_node(&node);
    ctx.save_session_for_mesh_id();
    let JoinedNode {
        mut lines,
        warnings,
        ..
    } = node;
    let text = lines.pop().unwrap_or_default();
    for line in &lines {
        out_text(line);
    }
    Ok(CoreOutcome {
        text: text.into(),
        warnings: warnings.into_iter().map(NoticeText::from).collect(),
    })
}

pub(super) fn running_agent(ctx: &RequestContext) -> Option<String> {
    ctx.agent.as_ref().map(|agent| agent.name().to_string())
}

pub(super) async fn turn_off(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_args(rest, &["--yes"], "", "off")?;
    if ctx.app.mesh.get().is_some()
        && !confirm_or_flag(
            ctx.prompter.as_ref(),
            &off_confirm().text().plain(),
            "--yes",
            args.has("--yes"),
        )?
    {
        out_text("Mesh stays on.");
        return Ok(());
    }
    say_outcome_always(turn_off_core(ctx, Consent::Yes).await?);
    Ok(())
}

pub(crate) fn off_confirm() -> Confirm {
    Confirm::YesNo(NoticeText::from(
        "Turn mesh off? Other sessions lose this one and the mesh__* tools leave the tool catalog.",
    ))
}

/// Stops the node if one runs and turns the mesh off for the rest of the session. It
/// writes the in-memory `mesh.enabled` and the tool catalogs, so it needs the context.
pub(crate) async fn turn_off_core(
    ctx: &mut RequestContext,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let already_off = ctx.app.mesh.get().is_none();
    if already_off {
        ctx.set_mesh_enabled_for_session(false);
        let app = Arc::clone(&ctx.app.config);
        ctx.refresh_mesh_tools(&app);
    } else {
        let stopped = stop_node(ctx).await;
        ctx.set_mesh_enabled_for_session(false);
        stopped?;
    }
    Ok(CoreOutcome {
        text: turn_off_line(already_off, ctx.mesh_enabled_in_config).into(),
        warnings: Vec::new(),
    })
}

/// What `.mesh off` prints, naming `.mesh on` once. Typed `.mesh off` is the run's
/// decision: with `mesh.enabled: true` in config.yaml the sessions entered after it
/// would otherwise join again, so the line says it stays off.
fn turn_off_line(already_off: bool, mesh_enabled_in_config: bool) -> String {
    let state = if already_off {
        OFF_LINE_ALREADY_OFF
    } else {
        OFF_LINE_OFF
    };
    let stays_off = if mesh_enabled_in_config {
        OFF_LINE_STAYS_OFF
    } else {
        ""
    };
    format!("{OFF_LINE_LEAD}{state}{OFF_LINE_SCOPE}{stays_off}{OFF_LINE_TAIL}")
}

pub(crate) const OFF_LINE_LEAD: &str = "Mesh is ";
pub(crate) const OFF_LINE_OFF: &str = "off";
pub(crate) const OFF_LINE_ALREADY_OFF: &str = "already off";
pub(crate) const OFF_LINE_SCOPE: &str = " for this session";
pub(crate) const OFF_LINE_STAYS_OFF: &str = " (it stays off for the rest of this run)";
pub(crate) const OFF_LINE_TAIL: &str = "; `.mesh on` joins again.";

/// The one leave site behind every REPL path that exits a session: `.exit session`, and
/// `.exit agent` while the agent holds one. The node's instance id belongs to the session
/// being exited, so while a session is held and the node runs, the node is stopped the way
/// `.mesh off` stops it (tools dropped, hooks fired), but the in-memory `mesh.enabled` is
/// left alone, so the next session joins again when config.yaml asks for it. Nothing to
/// do while the mesh is off, and nothing to do without a session: an isolated macro's
/// context holds none, and the node it shares belongs to the session outside it.
pub(crate) async fn before_session_left(ctx: &mut RequestContext) -> Result<()> {
    if ctx.session.is_none() || ctx.app.mesh.get().is_none() {
        return Ok(());
    }
    out_text(LEAVING_FOR_SESSION_EXIT);
    stop_node(ctx).await
}

pub(crate) const LEAVING_FOR_SESSION_EXIT: &str =
    "Leaving the mesh: the session it runs for is being exited.";

/// Stops the node and takes the mesh__* tools out of the catalogs; the caller decides
/// what the in-memory `mesh.enabled` becomes.
async fn stop_node(ctx: &mut RequestContext) -> Result<()> {
    let stopped = ctx.app.mesh.stop().await;
    ctx.app.mesh.clear_digest_for_new_epoch();
    let app = Arc::clone(&ctx.app.config);
    ctx.refresh_mesh_tools(&app);
    stopped?;
    Ok(())
}

const NODE_OFF_LINE: &str = "mesh: off - .mesh on joins";

pub(super) fn show_config(ctx: &RequestContext) {
    let abort = crate::utils::create_abort_signal();
    let session_row = (SESSION_STEERING_ROW.to_string(), session_steering_text(ctx));
    say_outcome_always(show_config_apply(
        &CoreCx {
            app: &ctx.app,
            abort: &abort,
            prompter: ctx.prompter.as_ref(),
        },
        Some(session_row),
    ));
}

/// The settings table without the session row: a core has no session to read it from.
pub(crate) async fn show_config_core(cx: &CoreCx<'_>, _consent: Consent) -> Result<CoreOutcome> {
    Ok(show_config_apply(cx, None))
}

fn show_config_apply(cx: &CoreCx<'_>, session_row: Option<(String, String)>) -> CoreOutcome {
    let node = cx.app.mesh.get();
    let mut rows = mesh_settings_rows(&cx.app.config.mesh);
    // The rows ahead of `reach` mirror the `mesh:` rows of `.info` while the node runs, and the
    // node-off table ends on `reach`, so the session row moves to stay out of both.
    match node {
        Some(runtime) => {
            rows.push((
                "reach".to_string(),
                reach_row_of_states(&runtime.interface_states()),
            ));
            rows.extend(session_row);
            let predecessors = identity::predecessors(&MeshPaths::from_env().identity_path);
            rows.extend(node_fact_rows(
                &runtime,
                predecessors.as_deref(),
                SystemTime::now(),
            ));
        }
        None => {
            MeshOutput.say(NODE_OFF_LINE);
            rows.extend(session_row);
            rows.push((
                "reach".to_string(),
                reach_line(&reach_facts_of_config(&cx.app.config.mesh)),
            ));
        }
    }
    CoreOutcome {
        text: render_info_table(rows).into(),
        warnings: Vec::new(),
    }
}

pub(super) async fn status(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    let outcome = match classify_status(rest) {
        StatusArg::Own => status_core(&cx, Consent::Yes).await?,
        StatusArg::Set(objective) => status_objective_apply(&cx, Some(objective))?,
        StatusArg::Clear => status_objective_apply(&cx, None)?,
        StatusArg::Fetch(_) | StatusArg::Help => {
            MeshOutput.usage("", "status");
            return Ok(());
        }
    };
    say_outcome_always(outcome);
    Ok(())
}

/// The own card, then the envoy memory, rnsd and LAN lines. Every line but the last is
/// printed as it is known, so the slow LAN reading does not hold back the card.
async fn status_core(cx: &CoreCx<'_>, _consent: Consent) -> Result<CoreOutcome> {
    let Some(runtime) = cx.app.mesh.get() else {
        bail!(MESH_OFF);
    };
    let source: Arc<dyn CardSource> = cx.app.mesh.clone();
    let card = StatusHandler::new(Arc::downgrade(&source)).card(SystemTime::now());
    out_text(&render_for_human(&card, SystemTime::now()));
    let mut last = format!("envoy memory: {}", envoy_memory_text(&runtime));
    if let Some(status) = runtime.interface_states().first() {
        out_text(&last);
        last = render_rnsd_line(status);
    }
    let lan = runtime.lan_reading(ReadEffort::Quick).await;
    if let Some(line) = render_lan_line(lan.hosts()) {
        out_text(&last);
        last = line;
    }
    Ok(CoreOutcome {
        text: last.into(),
        warnings: Vec::new(),
    })
}

/// Sets the card's objective override, or clears it with `None`.
pub(crate) async fn status_objective_core(
    cx: &CoreCx<'_>,
    objective: Option<&str>,
    _consent: Consent,
) -> Result<CoreOutcome> {
    status_objective_apply(cx, objective)
}

fn status_objective_apply(cx: &CoreCx<'_>, objective: Option<&str>) -> Result<CoreOutcome> {
    cx.app
        .mesh
        .set_objective_override(objective.map(str::to_string));
    let text = match objective {
        Some(objective) => cx
            .app
            .config
            .command_prefix
            .render_hints(&format!(
                "{OBJECTIVE_SET_LEAD}{objective}{OBJECTIVE_SET_TAIL}"
            ))
            .into_owned(),
        None => {
            "Objective override cleared; the card shows the session's own objective.".to_string()
        }
    };
    Ok(CoreOutcome {
        text: text.into(),
        warnings: Vec::new(),
    })
}

pub(crate) const OBJECTIVE_SET_LEAD: &str = "Objective set to \"";
pub(crate) const OBJECTIVE_SET_TAIL: &str = "\" for this session; sessions that ask see it in your status card; unless brief mode is off, your envoy also answers from it. `.mesh status clear` removes it.";

/// Like `access revoke user`, a dry run until the printed token comes back. Bare
/// `.mesh config rotate-identity` is the dry run itself: there is no target to prompt help for. The
/// identity lock is taken here so a node in another process refuses the dry run as well,
/// after the key is named so a config dir without one is left untouched; `rotate_identity`
/// re-reads the key under its own lock, so the guard is released before the confirm.
pub(super) fn rotate(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "config", "rotate-identity")?;
    if args.yes {
        bail!(ROTATE_NEEDS_TOKEN);
    }
    if let Some(token) = args.positional.first() {
        return Err(unexpected(token, "config", "rotate-identity"));
    }
    if args.dry_run && args.confirm.is_some() {
        return Err(unexpected("--dry-run", "config", "rotate-identity"));
    }
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    match args.confirm {
        None => MeshOutput.say(rotate_identity_confirm(&cx)?.text().clone()),
        Some(token) => {
            let rotation = rotate_identity_apply(&cx, Consent::Token(token))?;
            MeshOutput.say(rotation.text);
            if let Some(failure) = rotation.trust_failure {
                return Err(failure);
            }
        }
    }
    Ok(())
}

const ROTATE_NEEDS_TOKEN: &str = "`.mesh config rotate-identity` takes `--confirm rotate-<key-short>` from a dry run, not `--yes`.";

/// The dry run: what rotating replaces, and the token that names the current key.
pub(crate) fn rotate_identity_confirm(cx: &CoreCx<'_>) -> Result<Confirm> {
    if cx.app.mesh.get().is_some() {
        bail!(ROTATE_NEEDS_OFF);
    }
    let path = MeshPaths::from_env().identity_path;
    let old = fingerprint(&identity::current_identity(&path)?);
    let _lock = identity::IdentityLock::exclusive(&path)?;
    let expected = format!("rotate-{}", short(&old));
    let config_dir = MeshPaths::from_env().config_dir;
    let recorded = identity::predecessors(&path)?.len();
    let own_trust = match TrustStore::open(&config_dir) {
        Ok(store) => NoticeText::default()
            .frame(rotation_self_trust_preview(store.self_trust_rotation(&old))),
        Err(err) => unread_trust_preview(&config_dir, &err),
    };
    let lines = [
        format!("Rotating gives you a new user ID in place of {old}:"),
        "  a new key is minted and written over mesh/identity.key; the old private key is not kept".to_string(),
        format!(
            "  the old user ID is appended to mesh/{} ({recorded} recorded so far)",
            identity::PREDECESSORS_FILE
        ),
        "  your session id is unchanged, so the session goes online at a new address under the new user ID".to_string(),
        "  rotation is refused while any session on this config dir is on the mesh: each one holds mesh/identity.key.lock".to_string(),
        "  every user who trusted you or your sessions now sees a stranger and must run .mesh access trust again after verifying the new user ID out of band".to_string(),
    ];
    let text = NoticeText::default()
        .frame(format!("{}\n  ", lines.join("\n")))
        .then(own_trust)
        .frame(format!(
            "\n{DRY_RUN_NOTHING_CHANGED} To rotate, run: .mesh config rotate-identity --confirm {expected}"
        ));
    Ok(Confirm::Typed {
        token: expected,
        text,
    })
}

/// Rotates only on the token for the key it reads itself, so a token from a dry run of an
/// earlier key, or a plain yes, is refused and the key is left as it is. A trust list the
/// rotation could not update is a warning beside the rotation's own text.
pub(crate) async fn rotate_identity_core(cx: &CoreCx<'_>, consent: Consent) -> Result<CoreOutcome> {
    let rotation = rotate_identity_apply(cx, consent)?;
    Ok(CoreOutcome {
        text: rotation.text,
        warnings: rotation.trust_failure.iter().map(error_notice).collect(),
    })
}

/// A done rotation: what it reports, and the error naming the trust list it could not
/// update, if any. The REPL raises that error after the text; a screen shows it as a warning.
struct RotationReport {
    text: NoticeText,
    trust_failure: Option<anyhow::Error>,
}

fn rotate_identity_apply(cx: &CoreCx<'_>, consent: Consent) -> Result<RotationReport> {
    if cx.app.mesh.get().is_some() {
        bail!(ROTATE_NEEDS_OFF);
    }
    let path = MeshPaths::from_env().identity_path;
    let old = fingerprint(&identity::current_identity(&path)?);
    let lock = identity::IdentityLock::exclusive(&path)?;
    let expected = format!("rotate-{}", short(&old));
    let config_dir = MeshPaths::from_env().config_dir;
    match consent {
        Consent::Yes => bail!(ROTATE_NEEDS_TOKEN),
        Consent::Token(token) if token != expected => bail!(
            "'{token}' is not the token for user ID {}; run .mesh config rotate-identity --confirm {expected}",
            short(&old)
        ),
        Consent::Token(_) => {}
    }
    drop(lock);
    let rotation = identity::rotate_identity(&path, &old, SystemTime::now())?;
    let new = &rotation.new_fingerprint;
    let moved = TrustStore::open(&config_dir).and_then(|trust| {
        trust.set_observer(Arc::new(TrustHookObserver(cx.app.mesh.hooks())));
        trust.rotate_self_trust(&old, new, SystemTime::now())
    });
    let mut text = format!(
        "Rotated your user ID: {} -> {new}.\nEarlier user IDs recorded: {}. Run .mesh on to go online under the new user ID; other users must trust it again.",
        rotation.old_fingerprint, rotation.predecessors
    );
    let trust_failure = match moved {
        Ok(own_trust) => {
            text.push('\n');
            text.push_str(&rotated_self_trust_text(new, own_trust));
            None
        }
        Err(err) => {
            let trust_path = trust_file_path(&config_dir);
            Some(QuotingError::wrap(
                NoticeText::default()
                    .frame("Your trust list at ")
                    .peer(trust_path.clone())
                    .frame(" was not updated for the new user ID (")
                    .peer(format!("{err:#}"))
                    .frame("), so it is not trusted and your sessions on this config dir cannot message each other yet. Make the file readable and writable again (fix or move ")
                    .peer(trust_path)
                    .frame(format!(
                        "), then run .mesh on, then .mesh access trust user {new}; .mesh access revoke user {old} withdraws the old user ID's \"{SELF_TRUST_LABEL}\" grant if the list still holds it."
                    )),
            ))
        }
    };
    Ok(RotationReport {
        text: text.into(),
        trust_failure,
    })
}

fn trust_file_path(config_dir: &Path) -> String {
    crate::mesh::mesh_config_dir(config_dir)
        .join("trust.yaml")
        .display()
        .to_string()
}

/// The dry run's line on the own grant; see `planned_self_trust_rotation`.
pub(super) fn rotation_self_trust_preview(own_trust: SelfTrustRotation) -> String {
    let next = "to let your sessions on this config dir message each other after rotating, run .mesh on, then .mesh access trust user <the new user ID the rotation prints>";
    match own_trust {
        SelfTrustRotation {
            granted: true,
            retired: true,
            ..
        } => format!(
            "your own trust list retires the old user ID's \"{SELF_TRUST_LABEL}\" grant, which nobody can use once the old private key is gone, and trusts the new user ID as \"{SELF_TRUST_LABEL}\" in its place, so your sessions on this config dir can still message each other; its other entries stay"
        ),
        SelfTrustRotation {
            granted: true,
            retired: false,
            ..
        } => format!(
            "your own trust list keeps its entries and trusts the new user ID as \"{SELF_TRUST_LABEL}\", so your sessions on this config dir can message each other"
        ),
        SelfTrustRotation {
            blocked_old: true, ..
        } => format!(
            "your own trust list keeps its entries and does not trust the new user ID, because the old user ID is blocked on it and so holds no \"{SELF_TRUST_LABEL}\" grant to move; {next}"
        ),
        SelfTrustRotation { .. } => format!(
            "your own trust list keeps its entries and does not trust the new user ID, because the old user ID holds no \"{SELF_TRUST_LABEL}\" grant; {next}"
        ),
    }
}

/// The dry run's line on the own grant when the trust list cannot be read; the rotation
/// itself does not need the list, so the dry run still names the token. The path and the
/// parser's words are quoted, so only the commands follow the prefix.
fn unread_trust_preview(config_dir: &Path, err: &anyhow::Error) -> NoticeText {
    NoticeText::default()
        .frame("the trust list could not be read (")
        .peer(format!("{err:#}"))
        .frame(format!(
            "), so rotating will not move the \"{SELF_TRUST_LABEL}\" grant; fix or move "
        ))
        .peer(trust_file_path(config_dir))
        .frame(", and after rotating run .mesh on, then .mesh access trust user <the new user ID the rotation prints>")
}

/// What `rotate_self_trust` did, for the rotation's result.
pub(super) fn rotated_self_trust_text(new: &str, own_trust: SelfTrustRotation) -> String {
    let new_short = short(new);
    let next = "To let your sessions on this config dir message each other, run .mesh on, then";
    match own_trust {
        SelfTrustRotation {
            granted: true,
            retired: true,
            ..
        } => format!(
            "Retired the old user ID's \"{SELF_TRUST_LABEL}\" grant and trusted the new user ID {new_short} as \"{SELF_TRUST_LABEL}\" in its place, so your sessions on this config dir can message each other."
        ),
        SelfTrustRotation {
            granted: true,
            retired: false,
            ..
        } => format!(
            "Trusted the new user ID {new_short} as \"{SELF_TRUST_LABEL}\", so your sessions on this config dir can message each other."
        ),
        SelfTrustRotation {
            blocked_new: true,
            retired,
            ..
        } => {
            let what = if retired {
                format!("Retired the old user ID's \"{SELF_TRUST_LABEL}\" grant; the")
            } else {
                "The".to_string()
            };
            format!(
                "{what} new user ID {new_short} is blocked on your trust list, so it was not trusted. {next} .mesh access unblock user {new} --yes and .mesh access trust user {new}."
            )
        }
        SelfTrustRotation { retired: true, .. } => format!(
            "Retired the old user ID's \"{SELF_TRUST_LABEL}\" grant; the new user ID {new_short} already held a grant for every session, so your sessions on this config dir can message each other."
        ),
        SelfTrustRotation {
            blocked_old: true, ..
        } => format!(
            "The new user ID {new_short} is not trusted, because the old user ID was blocked on your trust list and so held no \"{SELF_TRUST_LABEL}\" grant to move. {next} .mesh access trust user {new}."
        ),
        SelfTrustRotation { .. } => format!(
            "The new user ID {new_short} is not trusted, because the old user ID held no \"{SELF_TRUST_LABEL}\" grant. {next} .mesh access trust user {new}."
        ),
    }
}

/// The `reach` row of a running node whose local rnsd is not connected: nothing is
/// reachable through it yet.
const NOTHING_REACHABLE_YET_LINE: &str =
    "nothing reachable yet (the mesh service is not connected; the `rnsd` row below says why)";

/// The rnsd endpoints a running node is connected through; an unreachable one, retrying
/// or not, reaches nothing, so it is not counted.
fn reach_facts_of_states(states: &[InterfaceStatus]) -> Vec<String> {
    states
        .iter()
        .filter(|status| status.state == InterfaceState::Connected)
        .map(|status| status.endpoint.clone())
        .collect()
}

/// The `reach` row of a running node: `reach_line` over its connected interfaces, or
/// the nothing-reachable line when none is.
fn reach_row_of_states(states: &[InterfaceStatus]) -> String {
    let connected = reach_facts_of_states(states);
    if connected.is_empty() {
        return NOTHING_REACHABLE_YET_LINE.to_string();
    }
    reach_line(&connected)
}

/// The local rnsd the config names, for a node that is off.
pub(super) fn reach_facts_of_config(config: &MeshConfig) -> Vec<String> {
    vec![config.rnsd.endpoint().to_string()]
}

/// How far this node is visible: as far as the local rnsd reaches, which only its own
/// `rnstatus` knows.
pub(super) fn reach_line(endpoints: &[String]) -> String {
    format!(
        "{LOOPBACK_REACH_LEAD}{}{LOOPBACK_REACH_TAIL}",
        endpoints.join(", ")
    )
}

pub(crate) const LOOPBACK_REACH_LEAD: &str = "via the mesh service at ";
pub(crate) const LOOPBACK_REACH_TAIL: &str = " - rnstatus shows what it reaches";

pub(crate) const LOCAL_RNSD_AUDIENCE: &str = "everyone reachable through it";

/// How many paths the share files already hand every trusted session, for the `.mesh on`
/// preview: the peer-less entries only, after the built-in and user denies, so a
/// peer-scoped allow is not counted and neither is a file a deny holds back. Counted up
/// to `LIST_PAGE_SIZE`, with the read-only case hint in place of the probe, since nothing
/// may touch the tree before the user consents to serving it. `None` before a snapshot
/// names the share root.
pub(super) fn shared_count(ctx: &RequestContext) -> Option<MatchCount> {
    let (root, locations) = share_locations(ctx)?;
    let (set, _warning) = ShareSet::load_quietly(locations);
    Some(preview_count(set.count_shared(
        &PeerRef::unscoped(),
        case_folding_hint(&root).unwrap_or(false),
        DEFAULT_LIST_WALK_BOUND,
        LIST_PAGE_SIZE + 1,
    )))
}

/// A walk counted up to one past the page, mapped to what the preview says. A cap
/// reached on duplicate candidates leaves later start directories unwalked, so a capped
/// count still within the page is a floor.
pub(super) fn preview_count(count: MatchCount) -> MatchCount {
    MatchCount {
        files: count.files.min(LIST_PAGE_SIZE),
        capped: count.files > LIST_PAGE_SIZE,
        truncated: count.truncated || (count.capped && count.files <= LIST_PAGE_SIZE),
    }
}

/// What `.mesh on` prints before anything leaves the machine. `fresh` holds how many
/// invites are still open when `--fresh` gives the session a new address.
pub(super) fn render_on_preview(
    config: &MeshConfig,
    session_name: &str,
    fresh: Option<usize>,
    shared: Option<MatchCount>,
) -> String {
    let mut lines = vec![
        format!(
            "Joining the mesh for session '{session_name}' (this session only; config.yaml is not changed)."
        ),
        "What leaves this machine:".to_string(),
    ];
    lines.push(if config.announce {
        "  online notice: your session's address and protocol version, repeated while the mesh is on"
            .to_string()
    } else {
        "  online notice: nothing until you contact a session (`announce` is false)".to_string()
    });
    lines.push(match (config.announce, config.propagation_sync_interval_secs) {
        (false, _) => "  mailbox sync: off (`announce` is false); .mesh messaging sync runs one".to_string(),
        (true, 0) => {
            "  mailbox sync: off (propagation_sync_interval_secs: 0); .mesh messaging sync runs one"
                .to_string()
        }
        (true, interval) => format!(
            "  mailbox sync: your session identifies itself to the nearest mailbox server seen, at join and every {interval} s; .mesh messaging sync runs one now"
        ),
    });
    lines.push(match &config.display_name {
        Some(name) => format!("  display name: '{name}', in every online notice"),
        None => "  display name: none".to_string(),
    });
    lines.push(STATUS_CARD_PREVIEW_ROW.to_string());
    lines.push(
        match config.brief {
            MeshBrief::Auto => BRIEF_AUTO_PREVIEW_ROW,
            MeshBrief::Manual => BRIEF_MANUAL_PREVIEW_ROW,
            MeshBrief::Off => BRIEF_OFF_PREVIEW_ROW,
        }
        .to_string(),
    );
    if let Some(shared) = shared.filter(|shared| shared.files > 0) {
        let n = match shared {
            MatchCount { capped: true, .. } => format!("{LIST_PAGE_SIZE} or more"),
            MatchCount {
                truncated: true,
                files,
                ..
            } => format!("at least {files}"),
            MatchCount { files, .. } => files.to_string(),
        };
        lines.push(format!(
            "  files: {n} path(s) are shared with trusted sessions (`.mesh files list`)"
        ));
    }
    if let Some(open_invites) = fresh {
        let still_open = if open_invites > 0 {
            format!(" ({open_invites} still open: `.mesh invite list`)")
        } else {
            String::new()
        };
        lines.push(format!(
            "  fresh id: this session gets a new mesh id and address; whoever trusted the old address must trust the new one, and invite codes made before it name the old address{still_open}"
        ));
    }
    lines.push("To whom:".to_string());
    lines.push(format!(
        "{AUDIENCE_ROW_INDENT}the mesh service on this machine at {}{AUDIENCE_ROW_SEPARATOR}{LOCAL_RNSD_AUDIENCE}",
        config.rnsd.endpoint()
    ));
    lines.push("Turn it off again with `.mesh off`.".to_string());
    lines.join("\n")
}

pub(crate) const AUDIENCE_ROW_INDENT: &str = "  ";
pub(crate) const AUDIENCE_ROW_SEPARATOR: &str = ": ";
pub(crate) const STATUS_CARD_PREVIEW_ROW: &str = "  status card: this session's objective, state, repo and todo, served to trusted sessions on request";
pub(crate) const BRIEF_AUTO_PREVIEW_ROW: &str = "  brief: what your envoy answers trusted sessions from (the card, the session digest in auto mode, your note and the todo list); it is never sent as such";
pub(crate) const BRIEF_MANUAL_PREVIEW_ROW: &str = "  brief: what your envoy answers trusted sessions from (the card, your note and the todo list); it is never sent as such";
pub(crate) const BRIEF_OFF_PREVIEW_ROW: &str = "  brief: none (brief mode is off): your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card; .mesh envoy brief auto or .mesh envoy brief manual turns it on";

pub(crate) fn on_confirm(config: &MeshConfig) -> Confirm {
    Confirm::YesNo(NoticeText::from(on_question(config)))
}

fn on_question(config: &MeshConfig) -> String {
    format!(
        "Join the mesh through the mesh service at {}, visible to everyone it reaches?",
        config.rnsd.endpoint()
    )
}

/// The envoy's read-only tools are confined to the working directory, so joining from
/// `$HOME` or a filesystem root leaves the name deny-list as the only barrier to dotfiles.
/// Home is compared by canonical path when both resolve, so a symlinked home still warns.
fn cwd_warning(cwd: &Path, home: Option<&Path>) -> Option<String> {
    let is_home = home.is_some_and(|home| {
        home == cwd
            || matches!(
                (fs::canonicalize(cwd), fs::canonicalize(home)),
                (Ok(cwd), Ok(home)) if cwd == home
            )
    });
    if is_home || cwd.parent().is_none() {
        Some(format!(
            "Warning: this session's working directory is {}. Another session's question is answered by the envoy with read-only tools confined to it, so every file under it that the name deny-list does not cover is one question away from another session. Start Coyote from a project directory before joining the mesh.",
            cwd.display()
        ))
    } else {
        None
    }
}

/// Told once, on the first start that gave an existing identity its own grant; a fresh
/// config dir gets the grant with its first key and needs no telling.
pub(super) fn self_trust_notice(identity: &str) -> String {
    format!(
        "Trusted your own user {} as \"{SELF_TRUST_LABEL}\", so your other sessions on this config dir can message this one; .mesh access revoke user {identity} takes the grant back.",
        short(identity)
    )
}

/// One line per interface the node came up without, in config order; `.mesh on` and
/// autostart print them on stderr after the summary, `MeshRuntime::start` never does.
pub(crate) fn interface_warnings(states: &[InterfaceStatus]) -> Vec<String> {
    states
        .iter()
        .filter_map(|status| {
            let label = &status.label;
            Some(match &status.state {
                InterfaceState::Connected => return None,
                InterfaceState::Connecting {
                    dial_failure:
                        Some(DialFailure {
                            reason,
                            advice: DialAdvice::StartRnsd,
                        }),
                } => format!(
                    "{WARNING_LEAD}{label}{NOT_REACHABLE_WARNING_LEAD}{reason}{START_RNSD_WARNING_TAIL}"
                ),
                InterfaceState::Connecting {
                    dial_failure:
                        Some(DialFailure {
                            reason,
                            advice: DialAdvice::Redialing,
                        }),
                } => format!(
                    "{WARNING_LEAD}{label}{NOT_REACHABLE_WARNING_LEAD}{reason}{REDIALING_WARNING_TAIL}"
                ),
                InterfaceState::Connecting { dial_failure: None } => format!(
                    "{WARNING_LEAD}{label}{CONNECTING_WARNING_TAIL}"
                ),
                InterfaceState::Disconnected { reason } => format!(
                    "{WARNING_LEAD}{label}{LOST_CONNECTION_WARNING_LEAD}{reason}{DISCONNECTED_WARNING_TAIL}"
                ),
            })
        })
        .collect()
}

pub(crate) const NOT_REACHABLE_WARNING_LEAD: &str = " is not reachable yet: ";
pub(crate) const LOST_CONNECTION_WARNING_LEAD: &str = " lost its connection: ";
pub(crate) const START_RNSD_WARNING_TAIL: &str =
    "; start the mesh service (`rnsd`), and `.mesh config show` shows when it connects";
pub(crate) const REDIALING_WARNING_TAIL: &str =
    "; the transport keeps redialing it, and `.mesh config show` shows when it connects";
pub(crate) const CONNECTING_WARNING_TAIL: &str =
    " has not finished connecting; mesh traffic through it waits until it does";
pub(crate) const DISCONNECTED_WARNING_TAIL: &str =
    "; the transport is redialing it, and `.mesh config show` shows when it reconnects";

/// The `.mesh config show` card: the settings, then the node's own rows, as one key/value
/// table.
fn render_info_table(rows: Vec<(String, String)>) -> String {
    let mut table = mesh_table(&INFO_TABLE_HEADER);
    table.add_rows(rows.into_iter().map(|(name, value)| [name, value]));
    table.to_string()
}

pub(crate) const INFO_TABLE_HEADER: [&str; 2] = ["key", "value"];
pub(crate) const USER_HASH_KEY: &str = "user ID";
pub(crate) const SESSION_HASH_KEY: &str = "session address";
pub(crate) const SESSION_ID_KEY: &str = "session id";
pub(crate) const RNSD_KEY: &str = "rnsd";
pub(crate) const JOINED_KEY: &str = "joined";
pub(crate) const LAST_ANNOUNCE_KEY: &str = "last seen";
pub(crate) const ENVOY_MEMORY_KEY: &str = "envoy memory";
pub(crate) const PROPAGATION_NODES_KEY: &str = "propagation_nodes";
pub(crate) const EARLIER_USER_HASHES_KEY: &str = "earlier user IDs";
pub(crate) const KEY_CHANGES_KEY: &str = "key changes";

pub(super) fn node_fact_rows(
    runtime: &MeshRuntime,
    predecessors: Result<&[Predecessor], &anyhow::Error>,
    now: SystemTime,
) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let mut row = |name: &str, value: String| rows.push((name.to_string(), value));
    row(USER_HASH_KEY, runtime.fingerprint().to_string());
    if let Some(text) = predecessors_text(predecessors, now) {
        row(EARLIER_USER_HASHES_KEY, text);
    }
    row(SESSION_HASH_KEY, runtime.current_destination_hash());
    row(SESSION_ID_KEY, runtime.current_instance_id());
    if let Some(status) = runtime.interface_states().first() {
        row(RNSD_KEY, rnsd_row_value(status));
    }
    for (name, value) in liveness_rows(
        runtime.joined_at(),
        runtime.last_announce_at(),
        runtime.announces(),
        now,
    ) {
        row(&name, value);
    }
    let key_changes = runtime
        .trust()
        .records()
        .iter()
        .filter(|record| record.key_changed.is_some())
        .count();
    if key_changes > 0 {
        row(
            KEY_CHANGES_KEY,
            format!(
                "{key_changes} session(s) came online under another user ID; see .mesh people list"
            ),
        );
    }
    row(ENVOY_MEMORY_KEY, envoy_memory_text(runtime));
    rows.extend(propagation_node_rows(
        runtime.propagation_nodes().snapshot(),
        &runtime
            .configured_propagation_nodes()
            .hashes()
            .iter()
            .map(|hash| hash.to_hex_string())
            .collect::<Vec<_>>(),
        now,
    ));
    rows
}

/// How long the node has been up and when it last announced. The heartbeat ticks every
/// `HEARTBEAT_PERIOD_SECS` from the moment the node joined, and an announce between ticks
/// (a reconnect's) does not move it, so `next in` counts from `joined_at`, not from the
/// last announce.
pub(super) fn liveness_rows(
    joined_at: SystemTime,
    last_announce: Option<SystemTime>,
    announces: bool,
    now: SystemTime,
) -> Vec<(String, String)> {
    let up = now.duration_since(joined_at).unwrap_or_default().as_secs();
    let next = Duration::from_secs(HEARTBEAT_PERIOD_SECS - up % HEARTBEAT_PERIOD_SECS);
    let last_announce = match (announces, last_announce) {
        (false, _) => ANNOUNCE_OFF_ROW.to_string(),
        (true, Some(at)) => format!("{} (next in {})", age_text(now, at), span_text(next)),
        (true, None) => format!("none yet (next in {})", span_text(next)),
    };
    vec![
        (JOINED_KEY.to_string(), age_text(now, joined_at)),
        (LAST_ANNOUNCE_KEY.to_string(), last_announce),
    ]
}

pub(crate) const ANNOUNCE_OFF_ROW: &str = "never (`announce` is off)";

fn rnsd_row_value(status: &InterfaceStatus) -> String {
    format!("{}{RNSD_ROW_GAP}{}", status.endpoint, status.state)
}

/// The two spaces between the rnsd endpoint and its state on the `rnsd` row.
pub(crate) const RNSD_ROW_GAP: &str = "  ";

/// The `.mesh status` line for the hosts the local rnsd's AutoInterfaces reach; `None`,
/// and no line, when the rnsd runs none or the count could not be read.
fn render_lan_line(hosts: Option<u64>) -> Option<String> {
    hosts.map(|hosts| match hosts {
        1 => "other machines on this network: 1".to_string(),
        hosts => format!("other machines on this network: {hosts}"),
    })
}

/// The `.mesh status` line for the local rnsd, in the state words of the `rnsd` row.
fn render_rnsd_line(status: &InterfaceStatus) -> String {
    format!("{RNSD_KEY}: {} {}", status.endpoint, status.state)
}

/// `None` with nothing retired; a file that cannot be read is reported, not hidden.
fn predecessors_text(
    predecessors: Result<&[Predecessor], &anyhow::Error>,
    now: SystemTime,
) -> Option<String> {
    match predecessors {
        Err(err) => Some(format!("unreadable: {err:#}")),
        Ok([]) => None,
        Ok(all) => {
            let latest = &all[all.len() - 1];
            let when = parse_rfc3339(&latest.rotated_at)
                .map(|then| age_text(now, then))
                .or_else(|| display_text(&latest.rotated_at, DISPLAY_NAME_MAX_CHARS))
                .unwrap_or_else(|| "-".to_string());
            Some(format!(
                "{} (latest {} rotated {when})",
                all.len(),
                short(&latest.identity_hash)
            ))
        }
    }
}

/// Nearest first, the most recently heard breaking ties, so the row the node picks for
/// store-and-forward is the top one. A node the pickers skip as aged out is not listed.
/// A node `configured` lists says so beside its hops and age, and one not filed is listed
/// after the filed ones as not resolved yet, in place of the none-heard row.
fn propagation_node_rows(
    mut nodes: Vec<PropagationNodeRecord>,
    configured: &[String],
    now: SystemTime,
) -> Vec<(String, String)> {
    let heard = nodes.len();
    nodes.retain(|node| !node.is_expired(now));
    nodes.sort_by_key(|node| (node.hops, std::cmp::Reverse(node.last_seen)));
    let filed: Vec<String> = nodes
        .iter()
        .map(|record| record.node.destination.address_hash.to_hex_string())
        .collect();
    let unresolved: Vec<&String> = configured
        .iter()
        .filter(|hash| !filed.contains(hash))
        .collect();
    let mut rows = Vec::new();
    if nodes.is_empty() && unresolved.is_empty() {
        let none = if heard == 0 {
            "none heard yet".to_string()
        } else {
            format!(
                "none seen in the last {} h ({heard} aged out); .mesh messaging sync finds one once it comes online again",
                PROPAGATION_NODE_TTL.as_secs() / 3600
            )
        };
        rows.push((PROPAGATION_NODES_KEY.to_string(), none));
    }
    for (i, (record, hash)) in nodes.iter().zip(&filed).enumerate() {
        let mark = if configured.contains(hash) {
            "configured, "
        } else {
            ""
        };
        rows.push((
            format!("{PROPAGATION_NODES_KEY}[{i}]"),
            format!(
                "{hash} ({mark}{} hop(s), {})",
                record.hops,
                age_text(now, record.last_seen),
            ),
        ));
    }
    for (i, hash) in unresolved.into_iter().enumerate() {
        rows.push((
            format!("{PROPAGATION_NODES_KEY}[{}]", filed.len() + i),
            format!(
                "{hash} (configured, not resolved yet; asking again every {} s)",
                crate::mesh::CONFIGURED_NODE_ASK_GAP.as_secs()
            ),
        ));
    }
    rows
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod rotate_core_tests;

#[cfg(test)]
mod core_fit_tests;

#[cfg(test)]
mod core_outcome_tests;

// Starts a node on the loopback fixtures under `test_support`, which only run on unix.
#[cfg(all(test, unix))]
mod join_tests;
