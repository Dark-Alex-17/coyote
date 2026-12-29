use super::*;

use crate::config::AppState;
use crate::utils::create_abort_signal;
use futures_util::FutureExt;

mod cores;
pub(crate) use cores::*;

pub(super) const KNOCK_REFUSAL_TAIL: &str = "No request to be trusted is sent to a session you blocked or to a user you blocked; `.mesh access unblock session <who>` or `.mesh access trust session <who>` lifts the one, `.mesh access unblock user <who>` the other.";
pub(super) const UNHEARD_KNOCK_REFUSAL_TAIL: &str = "No request to be trusted is sent to a session you blocked, and the mesh is not asked about one you have not seen; `.mesh access unblock session <who>` lifts the block.";

pub(super) const TRUST_REFUSAL_TAIL: &str = "You are not asking the mesh about a session you blocked and have not seen; run `.mesh access unblock session <who>`, then `.mesh access trust session <who>` again.";

const OWN_IDENTITY_TRUSTED: &str =
    "This is you: your other sessions on this config dir can now message this one.";

/// How long a trusted instance goes unheard before `.mesh access revoke --stale` lists it, when
/// `--older-than` is not given.
const PRUNE_DEFAULT_OLDER_THAN: Duration = Duration::from_secs(30 * 24 * 60 * 60);

pub(super) fn knocks(ctx: &RequestContext) -> Result<()> {
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_core_outcome(finished_core(knocks_core(&cx))?);
    Ok(())
}

/// Unlike the other one-peer verbs, a request to be trusted is not gated on you trusting
/// the session: it is what a session that has not trusted you is asked with. It is still
/// refused for a session you blocked or a user you blocked.
pub(super) async fn knock(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("access", "ask");
        return Ok(());
    };
    let args = parse_mutation_args(rest, "access", "ask")?;
    let Some(target) = args.positional.first() else {
        MeshOutput.usage("access", "ask");
        return Ok(());
    };
    let destination = destination_hash(ctx, target)?;
    let intro = args.intro.as_deref().unwrap_or("");
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    let agree = |Ask { confirm, question }: Ask| {
        let preview = show_confirm(&confirm);
        if confirm_preview_or_flag(
            ctx.prompter.as_ref(),
            &preview,
            &question,
            "--yes",
            args.yes,
        )? {
            Ok(Some(Consent::Yes))
        } else {
            MeshOutput.say("Nothing was sent.");
            Ok(None)
        }
    };
    if let Some(outcome) = ask_core(&cx, destination, intro, agree).await? {
        say_core_outcome(outcome);
    }
    Ok(())
}

/// The session `.mesh access ask` asks, as its confirmation names it.
pub(crate) struct KnockTarget {
    destination: String,
    peer: PeerRecord,
    asked: bool,
    intro: KnockIntro,
    name: String,
    trust: &'static str,
}

/// The session at `destination` once it is heard, or asked of the mesh, and found not
/// refused; `None` when Ctrl-C ended the wait, which has been said.
async fn knock_target(
    app: &AppState,
    abort_signal: &AbortSignal,
    destination: String,
    intro: &str,
) -> Result<Option<KnockTarget>> {
    let runtime = live_runtime(app)?;
    let Some(Contact { peer, asked }) = heard_or_asked(
        &runtime,
        &destination,
        UNHEARD_KNOCK_REFUSAL_TAIL,
        abort_signal,
    )
    .await?
    else {
        return Ok(None);
    };
    let trust = runtime.trust();
    let verdict = trust.authorize(&peer.identity_hash, &destination);
    let standing = trust.identity_standing(&peer.identity_hash);
    let name = runtime.who_at(&destination).to_string();
    if matches!(
        verdict.rule,
        Rule::DestinationDenied | Rule::IdentityBlocked
    ) && let Some(refusal) = trust_refusal(&name, verdict, standing, KNOCK_REFUSAL_TAIL)
    {
        bail!(refusal);
    }
    let intro = KnockIntro::new(intro)?;
    Ok(Some(KnockTarget {
        destination,
        peer,
        asked,
        intro,
        name,
        trust: trust_label(verdict, standing),
    }))
}

/// Prints the text `confirm` shows and returns it as printed, for the dialog that
/// repeats it.
fn show_confirm(confirm: &Confirm) -> String {
    let shown = confirm.text().render(live_prefix());
    out_path_text(&shown);
    shown
}

/// The question `confirmation` asks, or `None` once the lines it settled with are printed.
fn settle_or_ask(confirmation: Confirmation<Ask>) -> Option<Ask> {
    match confirmation {
        Confirmation::Needed(ask) => Some(ask),
        Confirmation::Settled(lines) => {
            say_settled(lines);
            None
        }
    }
}

fn say_settled(lines: Vec<NoticeText>) {
    for line in lines {
        MeshOutput.say(line);
    }
}

fn say_core_outcome(outcome: CoreOutcome) {
    MeshOutput.say(outcome.text);
    for warning in outcome.warnings {
        MeshOutput.warn(warning);
    }
}

/// `core` run to its end on the spot, for the verbs the REPL dispatches without awaiting.
/// Their cores never wait, so they finish on the first poll.
fn finished_core(core: impl Future<Output = Result<CoreOutcome>>) -> Result<CoreOutcome> {
    core.now_or_never()
        .unwrap_or_else(|| Err(anyhow!("the access core waited where it never should")))
}

/// Opens the progress line of `.mesh access ask` and of `.mesh files request`.
pub(crate) const ASKING_LEAD: &str = "Asking ";
pub(crate) const KNOCK_PROGRESS_TAIL: &str = " to trust you; Ctrl-C cancels...";
/// Follows `unreachable_head` and the left-the-mesh hint when `.mesh access ask` finds no
/// route.
pub(crate) const KNOCK_UNREACHABLE_TAIL: &str = "Try again in a minute; nothing was queued for it, because a request to be trusted can be held on a mailbox server only after the session has been seen online. `.mesh people list` shows when it was last seen.";

/// The line `.mesh access ask` shows before it asks to send, naming the session as
/// `.mesh messaging send` does. The name and the intro the human typed are quoted as they
/// stand.
pub(super) fn knock_confirmation(
    name: &str,
    destination: &str,
    trust: &str,
    intro: &str,
) -> NoticeText {
    let intro_label = if intro.is_empty() {
        NoticeText::from("without an intro")
    } else {
        NoticeText::from("with intro \"").peer(intro).frame("\"")
    };
    NoticeText::default()
        .frame("This asks ")
        .peer(name)
        .frame(format!(
            " ({}, trust: {trust}) to trust this session of yours, ",
            short(destination)
        ))
        .then(intro_label)
        .frame(format!(
            "; if the session is not reachable the request is held on a mailbox server. {KNOCK_PREVIEW_FIRST_CONTACT}"
        ))
}

pub(crate) const KNOCK_PREVIEW_FIRST_CONTACT: &str = "Only a session whose user already knows you hears it (they trusted you, or another session of yours, before); for first contact use `.mesh access trust` on both sides.";

/// The line `.mesh access ask` ends with for a request that was delivered somewhere. A
/// link that came up and drew no reply is the mark of a session whose owner does not know
/// you, so that report says what the request is for instead of calling it unreachable.
fn knock_report(who: &str, outcome: &KnockOutcome) -> NoticeText {
    let tail = match outcome {
        KnockOutcome {
            via: KnockVia::Direct,
            ..
        } => " directly; its user decides whether to trust you.".to_string(),
        KnockOutcome {
            via: KnockVia::StoreAndForward,
            fallback: Some(KnockFallback::Unanswered),
        } => format!("{KNOCK_STORED_AFTER_SILENCE}{KNOCK_IS_NOT_FIRST_CONTACT}"),
        KnockOutcome {
            via: KnockVia::StoreAndForward,
            ..
        } => " through a mailbox server, which holds the request until the session fetches it."
            .to_string(),
    };
    NoticeText::default()
        .frame(KNOCK_REPORT_LEAD)
        .peer(who)
        .frame(format!("{KNOCK_REPORT_TRUST}{tail}"))
}

pub(crate) const KNOCK_REPORT_LEAD: &str = "Asked ";
pub(crate) const KNOCK_REPORT_TRUST: &str = " to trust you";
pub(crate) const KNOCK_STORED_AFTER_SILENCE: &str = "; no answer over the connection, so a mailbox server holds the request until the session fetches it. ";

pub(super) async fn trust(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("access", "trust");
        return Ok(());
    };
    let (reach, rest) = split_reach(rest);
    let args = parse_mutation_args(rest, "access", "trust")?;
    let Some(arg) = classify_trust(reach, args)? else {
        MeshOutput.usage("access", "trust");
        return Ok(());
    };
    let store = trust_store(&ctx.app)?;
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    match arg {
        TrustArg::Destination { target, yes } => {
            let destination = destination_hash(ctx, &target)?;
            let mesh = &*ctx.app.mesh;
            if let Some(runtime) = mesh.get() {
                refuse_own_session(&runtime, &destination)?;
                if runtime.peer_row(&destination).is_none()
                    && mesh.knock(&destination, SystemTime::now()).is_none()
                    && heard_or_asked(&runtime, &destination, TRUST_REFUSAL_TAIL, abort_signal)
                        .await?
                        .is_none()
                {
                    return Ok(());
                }
            }
            let Ask { confirm, question } = trust_session_confirm(&ctx.app, &store, &destination);
            let preview = show_confirm(&confirm);
            if !confirm_preview_or_flag(ctx.prompter.as_ref(), &preview, &question, "--yes", yes)? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            say_core_outcome(trust_session_core(&cx, &destination, Consent::Yes).await?);
        }
        TrustArg::Identity { target, yes } => {
            let (identity, via) = user_target(ctx, &target)?;
            let Some(Ask { confirm, question }) = settle_or_ask(trust_user_confirm(
                &ctx.app,
                &store,
                &identity,
                via.as_deref(),
            )?) else {
                return Ok(());
            };
            let preview = show_confirm(&confirm);
            if !confirm_preview_or_flag(ctx.prompter.as_ref(), &preview, &question, "--yes", yes)? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            say_core_outcome(trust_user_core(&cx, &identity, Consent::Yes).await?);
        }
    }
    Ok(())
}

/// The owner just acted on `identity`, so each of its instances earns one knock line
/// again. A mesh that is off holds no gate and so nothing to reset.
fn reset_knock_surfacing(app: &AppState, identity: &str) {
    if let Some(runtime) = app.mesh.get() {
        runtime.reset_knocks_surfaced(identity);
    }
}

/// The owner just trusted `identity` (or its one session `destination`), so each session
/// the grant covers is asked for its card once, for the names it advertises.
fn fetch_cards_after_grant(app: &AppState, identity: &str, destination: Option<&str>) {
    if let Some(runtime) = app.mesh.get() {
        runtime.fetch_cards_after_owner_grant(identity, destination);
    }
}

/// The preview and the write are two store calls, so a change between them shows in the
/// final line.
pub(super) fn untrust(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("access", "revoke");
        return Ok(());
    };
    let (reach, rest) = split_reach(rest);
    let args = parse_mutation_args(rest, "access", "revoke")?;
    let Some(arg) = classify_untrust(reach, args)? else {
        MeshOutput.usage("access", "revoke");
        return Ok(());
    };
    let store = trust_store(&ctx.app)?;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    match arg {
        UntrustArg::Destination {
            target,
            yes,
            dry_run,
        } => {
            let destination = destination_hash(ctx, &target)?;
            let Ask { confirm, question } =
                untrust_session_confirm(&ctx.app, &store, &destination)?;
            let disclosure = show_confirm(&confirm);
            if dry_run {
                out_text(DRY_RUN_NOTHING_CHANGED);
                return Ok(());
            }
            if !confirm_preview_or_flag(
                ctx.prompter.as_ref(),
                &disclosure,
                &question,
                "--yes",
                yes,
            )? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            say_core_outcome(finished_core(untrust_session_core(
                &cx,
                &destination,
                Consent::Yes,
            ))?);
        }
        UntrustArg::Identity { target, confirm } => {
            let (identity, via) = user_target(ctx, &target)?;
            match confirm {
                None => {
                    show_confirm(&untrust_user_confirm(
                        &ctx.app,
                        &store,
                        &identity,
                        via.as_deref(),
                    )?);
                }
                Some(token) => say_core_outcome(finished_core(untrust_user_core(
                    &cx,
                    &identity,
                    Consent::Token(token),
                ))?),
            }
        }
        UntrustArg::Stale {
            older_than,
            confirm,
        } => match confirm {
            None => match prune_confirm(&ctx.app, &store, older_than)? {
                Confirmation::Needed(confirm) => {
                    show_confirm(&confirm);
                }
                Confirmation::Settled(lines) => say_settled(lines),
            },
            Some(token) => say_core_outcome(finished_core(prune_core(
                &cx,
                older_than,
                Consent::Token(token),
            ))?),
        },
    }
    Ok(())
}

pub(crate) const REVOKES_LEAD: &str = "This revokes ";
pub(crate) const REVOKES_MIDDLE: &str =
    ": it can no longer message you, ask your envoy or fetch your files; ";
pub(crate) const REVOKES_TAIL: &str =
    " stays known, so they can ask again and you will see the request. ";

/// How a revoked session is treated from now on: a block that stands keeps its requests
/// to be trusted out too, so the remedy is named in place of the request.
fn untrusted_tail(destination: &str, deny_stays: bool) -> String {
    if deny_stays {
        format!(
            "It stays blocked, so its requests to be trusted are ignored; .mesh access unblock session {destination} lifts that."
        )
    } else {
        UNTRUSTED_REQUEST_LISTED.to_string()
    }
}

pub(crate) const UNTRUSTED_REQUEST_LISTED: &str =
    "A request from it to be trusted is listed by .mesh access requests again.";

/// The namer for the trust verbs: the running node's, else one read from `store` alone
/// when the node is off, which knows no session of yours.
pub(super) fn trust_namer(app: &AppState, store: &TrustStore) -> Namer {
    match app.mesh.get() {
        Some(runtime) => runtime.namer(),
        None => Namer::new(store.people(&[]), None, HashMap::new()),
    }
}

/// What a revocation says of the envoy memory once its sweep has run, from the count
/// `before` the write and the one read `after` it; nothing when there was nothing to
/// forget and no store the sweep could not read.
fn envoy_memory_sweep_line(
    identity: &str,
    before: Option<Result<RememberedOf, EnvoyMemoryError>>,
    after: Option<Result<RememberedOf, EnvoyMemoryError>>,
) -> Option<String> {
    let unreadable = match &after {
        Some(Ok(remembered)) => unreadable_memory_stores(remembered.unreadable_stores),
        _ => None,
    };
    let sentence = match after {
        Some(Ok(RememberedOf { threads: 0, .. })) | None => match before {
            Some(Ok(remembered)) if remembered.threads > 0 => Some(format!(
                "{FORGOT_MEMORY_LEAD}{}{FORGOT_MEMORY_TAIL}",
                plural(
                    remembered.threads,
                    "envoy conversation",
                    "envoy conversations"
                )
            )),
            _ => None,
        },
        Some(Ok(remaining)) => Some(format!(
            "{} remembered of it could not be forgotten; run .mesh envoy memory forget {identity}.",
            plural(
                remaining.threads,
                "envoy conversation",
                "envoy conversations"
            )
        )),
        Some(Err(err)) => Some(format!(
            "Its remembered envoy conversations could not be counted: {}; run .mesh envoy memory forget {identity} to be sure.",
            redact_hashes(&err.to_string())
        )),
    };
    match (sentence, unreadable) {
        (sentence, None) => sentence,
        (None, Some(stores)) => Some(format!("{stores}.")),
        (Some(sentence), Some(stores)) => Some(format!("{sentence} {stores}.")),
    }
}

pub(crate) const FORGOT_MEMORY_LEAD: &str = "Forgot the ";
pub(crate) const FORGOT_MEMORY_TAIL: &str = " remembered of it.";

/// What a revocation's disclosure says of the envoy memory stores whose index cannot be
/// read: they may hold more of the identity, and only `.mesh envoy memory forget all` reaches
/// them. Nothing when every store could be read.
fn unreadable_memory_stores(stores: usize) -> Option<String> {
    match stores {
        0 => None,
        1 => Some(
            "1 envoy memory store whose index cannot be read may hold more of it; run .mesh envoy memory forget all to empty it"
                .to_string(),
        ),
        n => Some(format!(
            "{n} envoy memory stores whose index cannot be read may hold more of it; run .mesh envoy memory forget all to empty them"
        )),
    }
}

/// The steering records a revoke, block or forget of a user takes, as the item of a list
/// (`their steering grant and 2 session-address exclusions`), and whether it names more
/// than one; `None` when the user holds none.
fn steering_records(their: &str, dropped: &DroppedDelegations) -> Option<(String, bool)> {
    let exclusions = plural(
        dropped.exclusions,
        "session-address exclusion",
        "session-address exclusions",
    );
    match (dropped.steering_grant, dropped.exclusions) {
        (false, 0) => None,
        (true, 0) => Some((format!("{their} steering grant"), false)),
        (false, n) => Some((format!("{their} {exclusions}"), n > 1)),
        (true, _) => Some((format!("{their} steering grant and {exclusions}"), true)),
    }
}

/// The sentence a revoke or block line adds, space first, when the user's steering
/// records go with it: `go too` before it runs, `are gone too` once `done`. Empty when
/// the user holds none.
fn steering_records_line(their: &str, dropped: &DroppedDelegations, done: bool) -> String {
    let Some((mut records, many)) = steering_records(their, dropped) else {
        return String::new();
    };
    records[..1].make_ascii_uppercase();
    let verb = match (done, many) {
        (false, false) => "goes too",
        (false, true) => "go too",
        (true, false) => "is gone too",
        (true, true) => "are gone too",
    };
    format!(" {records} {verb}.")
}

/// Like `access revoke user`, a dry run until the printed token comes back, with the
/// `forget-<short>` token.
pub(super) fn forget(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("access", "forget");
        return Ok(());
    };
    let (reach, rest) = split_reach(rest);
    let args = parse_mutation_args(rest, "access", "forget")?;
    let Some(ForgetArg { target, confirm }) = classify_forget(reach, args)? else {
        MeshOutput.usage("access", "forget");
        return Ok(());
    };
    let store = trust_store(&ctx.app)?;
    let (identity, via) = user_target(ctx, &target)?;
    match confirm {
        None => {
            show_confirm(&forget_confirm(
                &ctx.app,
                &store,
                &identity,
                via.as_deref(),
            )?);
        }
        Some(token) => {
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &ctx.app,
                abort: &abort,
                prompter: ctx.prompter.as_ref(),
            };
            say_core_outcome(finished_core(forget_core(
                &cx,
                &identity,
                Consent::Token(token),
            ))?);
        }
    }
    Ok(())
}

pub(crate) const STRANGER_ALREADY_LEAD: &str = " is a stranger already: no trust, block, request to be trusted, name, remembered attachment or envoy memory is recorded for them, so there is nothing to forget. .mesh envoy memory forget ";
pub(crate) const STRANGER_ALREADY_TAIL: &str =
    " --dry-run lists what the envoy memory on disk holds of them.";
pub(crate) const FORGET_CLAIMS_ONE: &str = "remembered attachment, grant or access request";
pub(crate) const FORGET_CLAIMS_MANY: &str = "remembered attachments, grants and access requests";
pub(crate) const FORGET_CLAIMS_TAIL: &str = " from their sessions";
pub(crate) const FORGOT_LEAD: &str = "Forgot ";
pub(crate) const FORGOT_TAIL: &str = ": trust, blocks, requests to be trusted, names, remembered attachments and envoy memory erased; they are a stranger again.";

pub(super) fn block(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("access", "block");
        return Ok(());
    };
    let (reach, rest) = split_reach(rest);
    let args = parse_mutation_args(rest, "access", "block")?;
    let Some(arg) = classify_block(reach, args, "block")? else {
        MeshOutput.usage("access", "block");
        return Ok(());
    };
    let store = trust_store(&ctx.app)?;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    match arg {
        BlockArg::Destination { target, yes, note } => {
            let destination = destination_hash(ctx, &target)?;
            let Some(Ask { confirm, question }) = settle_or_ask(block_session_confirm(
                &ctx.app,
                &store,
                &destination,
                note.as_deref(),
            )?) else {
                return Ok(());
            };
            let disclosure = show_confirm(&confirm);
            if !confirm_preview_or_flag(
                ctx.prompter.as_ref(),
                &disclosure,
                &question,
                "--yes",
                yes,
            )? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            say_core_outcome(finished_core(block_session_core(
                &cx,
                &destination,
                note,
                Consent::Yes,
            ))?);
        }
        BlockArg::Identity { target, yes, note } => {
            let (identity, via) = user_target(ctx, &target)?;
            let target = UserTarget {
                identity: &identity,
                via: via.as_deref(),
            };
            let Some(Ask { confirm, question }) = settle_or_ask(block_user_confirm(
                &ctx.app,
                &store,
                target,
                note.as_deref(),
            )) else {
                return Ok(());
            };
            let disclosure = show_confirm(&confirm);
            if !confirm_preview_or_flag(
                ctx.prompter.as_ref(),
                &disclosure,
                &question,
                "--yes",
                yes,
            )? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            say_core_outcome(finished_core(block_user_core(
                &cx,
                &identity,
                note,
                Consent::Yes,
            ))?);
        }
    }
    Ok(())
}

pub(super) fn unblock(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("access", "unblock");
        return Ok(());
    };
    let (reach, rest) = split_reach(rest);
    let args = parse_mutation_args(rest, "access", "unblock")?;
    let Some(arg) = classify_block(reach, args, "unblock")? else {
        MeshOutput.usage("access", "unblock");
        return Ok(());
    };
    let store = trust_store(&ctx.app)?;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    match arg {
        BlockArg::Destination { target, yes, .. } => {
            let destination = destination_hash(ctx, &target)?;
            let Ask { confirm, question } =
                unblock_session_confirm(&ctx.app, &store, &destination)?;
            let disclosure = show_confirm(&confirm);
            if !confirm_preview_or_flag(
                ctx.prompter.as_ref(),
                &disclosure,
                &question,
                "--yes",
                yes,
            )? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            say_core_outcome(finished_core(unblock_session_core(
                &cx,
                &destination,
                Consent::Yes,
            ))?);
        }
        BlockArg::Identity { target, yes, .. } => {
            let (identity, via) = user_target(ctx, &target)?;
            let Ask { confirm, question } =
                unblock_user_confirm(&ctx.app, &store, &identity, via.as_deref())?;
            let disclosure = show_confirm(&confirm);
            if !confirm_preview_or_flag(
                ctx.prompter.as_ref(),
                &disclosure,
                &question,
                "--yes",
                yes,
            )? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            say_core_outcome(finished_core(unblock_user_core(
                &cx,
                &identity,
                Consent::Yes,
            ))?);
        }
    }
    Ok(())
}

/// What trusts a session once its block is lifted, worded the same in the preview and
/// the confirmation; where nothing does, the sentence names the verb that would.
fn unblocked_standing(namer: &Namer, destination: &str, served_by: &ServedBy) -> String {
    match served_by {
        ServedBy::IdentityGrant(identity) => format!(
            "it is trusted again, as every session of {} is.",
            namer.user(Some(identity))
        ),
        ServedBy::OwnRecord => "it is trusted again on its own.".to_string(),
        ServedBy::IdentityBlocked(identity) => format!(
            "nothing is trusted and {} is blocked: .mesh access unblock user {identity} first, then .mesh access trust session {destination} trusts it.",
            namer.user(Some(identity))
        ),
        ServedBy::Nothing => {
            format!("nothing is trusted: .mesh access trust session {destination} trusts it again.")
        }
        ServedBy::Unresolved => format!(
            "its user is not known yet; once it is seen or asks to be trusted, trusting every session of that user covers it, otherwise .mesh access trust session {destination} does."
        ),
    }
}

/// The store behind every trust mutation, refused with the store's own teaching text while
/// the mesh is off; the store checks again through `LiveMesh` on the call itself.
pub(super) fn trust_store(app: &AppState) -> Result<Arc<TrustStore>> {
    app.mesh
        .get()
        .map(|runtime| runtime.trust())
        .ok_or_else(|| anyhow!(crate::mesh::trust::MESH_OFF))
}

fn change_text(change: TrustChange) -> &'static str {
    match change {
        TrustChange::Added => "added",
        TrustChange::Updated => "updated",
    }
}

/// The first line of a `.mesh access trust session` that went through. The grant is one
/// session, so the tail says what its user gets out of it: a fresh user becomes known
/// (their other sessions may ask to be trusted), one already trusted for every session
/// had every session trusted before and still has.
fn trusted_destination_line(store: &TrustStore, namer: &Namer, outcome: &TrustOutcome) -> String {
    let who = namer.who(Some(&outcome.identity_hash), &outcome.destination_hash);
    let head = format!(
        "{TRUSTED_LEAD}{who}{TRUSTED_CHANGE_LEAD}{}{TRUSTED_CHANGE_TAIL}",
        change_text(outcome.change)
    );
    if grants_all(store, &outcome.identity_hash) {
        return format!("{head} {}{TRUSTED_FOR_EVERY_SESSION_TAIL}", who.user);
    }
    let known = match outcome.change {
        TrustChange::Added => USER_NOW_KNOWN,
        TrustChange::Updated => USER_KNOWN,
    };
    format!("{head} {} {known}{ONLY_THIS_SESSION_TAIL}", who.user)
}

pub(crate) const TRUSTED_LEAD: &str = "Trusted ";
pub(crate) const TRUSTED_CHANGE_LEAD: &str = " - ";
pub(crate) const TRUSTED_CHANGE_TAIL: &str = ".";
pub(crate) const TRUSTED_FOR_EVERY_SESSION_TAIL: &str =
    " is trusted for every session, so all of theirs are trusted.";
pub(crate) const USER_NOW_KNOWN: &str = "is now known";
pub(crate) const USER_KNOWN: &str = "is known";
pub(crate) const ONLY_THIS_SESSION_TAIL: &str =
    " - their other sessions may ask to be trusted - but only this session is trusted.";

/// A trust record as the listings name it: an identity record by its user, a destination
/// record as `<user> / <session>` under the identity it is bound to.
fn record_label(namer: &Namer, record: &TrustRecord) -> String {
    match record.tier {
        Tier::Identity => namer.user(Some(&record.hash)),
        Tier::Destination => namer
            .who(record.identity.as_deref(), &record.hash)
            .to_string(),
    }
}

/// Whom an access verb acts on: a user, covering every session of theirs now and later,
/// or one session. The word in front of the address picks it, so the address is read as
/// that kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reach {
    User,
    Session,
}

/// The leading `user` or `session` word of an access verb's arguments, and the rest.
fn split_reach(rest: &str) -> (Option<Reach>, &str) {
    match split_verb(Some(rest)) {
        Some(("user", tail)) => (Some(Reach::User), tail.unwrap_or("")),
        Some(("session", tail)) => (Some(Reach::Session), tail.unwrap_or("")),
        _ => (None, rest),
    }
}

/// The refusal for an address typed with no `user` or `session` word in front of it.
fn reach_needed(verb: &str, target: &str) -> anyhow::Error {
    if verb == "forget" {
        return anyhow!(
            "Say `user` before the address: `.mesh access forget user {target}` erases everything you know about that user."
        );
    }
    anyhow!(
        "Say whom this acts on: `.mesh access {verb} user {target}` covers every session of that user, now and later; `.mesh access {verb} session {target}` that one session."
    )
}

/// The address of a user and, when it named one of their sessions instead, that
/// session's destination.
#[derive(Debug, Clone, Copy)]
pub(crate) struct UserTarget<'a> {
    pub(crate) identity: &'a str,
    pub(crate) via: Option<&'a str>,
}

/// The user `token` names after the `user` word: a user's name, `<user>/<session>`, or a
/// hash or prefix of a user; failing those, a session's address, which names that
/// session's user (returned with the session's destination so the confirmation can say
/// so). A whole hash is a user unless only a session is known by it.
pub(super) fn user_target(ctx: &RequestContext, token: &str) -> Result<(String, Option<String>)> {
    let as_user = identity_hash(ctx, token);
    if let Ok(identity) = &as_user {
        let known_user = known_hashes(ctx, HashKind::Identity)
            .iter()
            .any(|hash| same_hash(hash, identity));
        if known_user || canonical_hash(token).is_none() || token.contains('/') {
            return as_user.map(|identity| (identity, None));
        }
    }
    let Ok(destination) = destination_hash(ctx, token) else {
        return as_user.map(|identity| (identity, None));
    };
    match proven_identity_of_session(&ctx.app, &destination) {
        Some(identity) => Ok((identity, Some(destination))),
        None => as_user.map(|identity| (identity, None)),
    }
}

/// The proven identity of the session at `destination`, the only kind a user-wide verb
/// may act on: a peer row the destination re-derives from, the trust record it is bound
/// to, or one of the sessions `<user>/<session>` picks from.
pub(super) fn proven_identity_of_session(app: &AppState, destination: &str) -> Option<String> {
    let runtime = app.mesh.get()?;
    if let Some(identity) = runtime.identity_at(destination) {
        return Some(identity);
    }
    runtime
        .known_sessions()
        .into_iter()
        .find(|(_, at)| same_hash(at, destination))
        .map(|(identity, _)| identity)
}

/// The identity a line names the session at `destination` under: the proven one, else
/// the one its request to be trusted claims, else the user the people section files the
/// session's name under. For naming only; no verb acts on it.
fn named_identity_of_session(app: &AppState, destination: &str) -> Option<String> {
    let runtime = app.mesh.get()?;
    proven_identity_of_session(app, destination)
        .or_else(|| {
            app.mesh
                .knock(destination, SystemTime::now())
                .map(|knock| knock.identity_hash)
        })
        .or_else(|| {
            runtime
                .namer()
                .people()
                .identity_of_session(destination)
                .map(str::to_string)
        })
}

/// What a confirmation says first when a user was named by one of their sessions.
pub(super) fn via_session_clause(namer: &Namer, identity: &str, via: Option<&str>) -> String {
    match via {
        Some(destination) => format!(
            "{} is a session of {user}, so this acts on {user} and every session of theirs. ",
            namer.who(Some(identity), destination),
            user = namer.user(Some(identity))
        ),
        None => String::new(),
    }
}

/// How a user-wide line speaks of a user: in the third person, or in the second for your
/// own identity, which reads `you`.
struct UserWords {
    /// The user as a subject or object: their name, or `you`.
    user: String,
    /// `every session of <user>`, or `every session of yours`.
    every_session: String,
    /// `theirs`, or `yours`.
    theirs: &'static str,
    /// `they`, or `you`.
    they: &'static str,
    /// `their`, or `your`.
    their: &'static str,
}

impl UserWords {
    fn of(namer: &Namer, identity: &str) -> Self {
        if namer.is_you(identity) {
            return Self {
                user: YOU.to_string(),
                every_session: "every session of yours".to_string(),
                theirs: "yours",
                they: "you",
                their: "your",
            };
        }
        let user = namer.user(Some(identity));
        Self {
            every_session: format!("every session of {user}"),
            user,
            theirs: "theirs",
            they: "they",
            their: "their",
        }
    }
}

/// `<user> / <session>` for the session at `destination`, its user read as
/// `named_identity_of_session` reads it.
pub(super) fn session_who(app: &AppState, store: &TrustStore, destination: &str) -> Who {
    trust_namer(app, store).who(
        named_identity_of_session(app, destination).as_deref(),
        destination,
    )
}

#[derive(Debug)]
enum TrustArg {
    Destination { target: String, yes: bool },
    Identity { target: String, yes: bool },
}

/// `None` when no target was named: the caller prints the usage.
fn classify_trust(reach: Option<Reach>, args: MutationArgs) -> Result<Option<TrustArg>> {
    for (given, flag) in [
        (args.older_than.is_some(), "--older-than"),
        (args.dry_run, "--dry-run"),
        (args.confirm.is_some(), "--confirm"),
    ] {
        if given {
            return Err(unexpected(flag, "access", "trust"));
        }
    }
    let Some(target) = args.positional.into_iter().next() else {
        return Ok(None);
    };
    let yes = args.yes;
    match reach {
        Some(Reach::User) => Ok(Some(TrustArg::Identity { target, yes })),
        Some(Reach::Session) => Ok(Some(TrustArg::Destination { target, yes })),
        None => Err(reach_needed("trust", &target)),
    }
}

#[derive(Debug)]
enum UntrustArg {
    Destination {
        target: String,
        yes: bool,
        dry_run: bool,
    },
    Identity {
        target: String,
        confirm: Option<String>,
    },
    Stale {
        older_than: Option<Duration>,
        confirm: Option<String>,
    },
}

fn classify_untrust(reach: Option<Reach>, args: MutationArgs) -> Result<Option<UntrustArg>> {
    if args.stale {
        if args.yes {
            return Err(stale_token_not_yes());
        }
        if let Some(target) = args.positional.first() {
            return Err(unexpected(target, "access", "revoke"));
        }
        if let Some(reach) = reach {
            let word = match reach {
                Reach::User => "user",
                Reach::Session => "session",
            };
            return Err(unexpected(word, "access", "revoke"));
        }
        if args.dry_run && args.confirm.is_some() {
            return Err(unexpected("--dry-run", "access", "revoke"));
        }
        return Ok(Some(UntrustArg::Stale {
            older_than: args.older_than,
            confirm: args.confirm,
        }));
    }
    if args.older_than.is_some() {
        return Err(unexpected("--older-than", "access", "revoke"));
    }
    let Some(target) = args.positional.first().cloned() else {
        return Ok(None);
    };
    match reach {
        Some(Reach::User) => {
            let confirm = confirmed_user_arg(args.yes, args.dry_run, args.confirm, "revoke")?;
            return Ok(Some(UntrustArg::Identity { target, confirm }));
        }
        Some(Reach::Session) => {}
        None => return Err(reach_needed("revoke", &target)),
    }
    refuse_yes_with_dry_run(args.yes, args.dry_run, "access", "revoke")?;
    if args.confirm.is_some() {
        return Err(unexpected("--confirm", "access", "revoke"));
    }
    Ok(Some(UntrustArg::Destination {
        target,
        yes: args.yes,
        dry_run: args.dry_run,
    }))
}

/// The refusal of a plain yes for `access revoke --stale`, whose consent is the token.
fn stale_token_not_yes() -> anyhow::Error {
    anyhow!(
        "`.mesh access revoke --stale` takes `--confirm prune-<N>` from a dry run, not `--yes`."
    )
}

/// The `user` form of `access revoke` and `access forget`: a dry run until
/// `--confirm <verb>-<user-short>` comes back, never `--yes`.
fn confirmed_user_arg(
    yes: bool,
    dry_run: bool,
    confirm: Option<String>,
    verb: &str,
) -> Result<Option<String>> {
    if yes {
        return Err(user_token_not_yes(verb));
    }
    if dry_run && confirm.is_some() {
        return Err(unexpected("--dry-run", "access", verb));
    }
    Ok(confirm)
}

/// The refusal of a plain yes for `access <verb> user`, whose consent is the token.
fn user_token_not_yes(verb: &str) -> anyhow::Error {
    anyhow!(
        "`.mesh access {verb} user` takes `--confirm {verb}-<user-short>` from a dry run, not `--yes`."
    )
}

#[derive(Debug)]
struct ForgetArg {
    target: String,
    confirm: Option<String>,
}

/// `access forget` takes a user only, since forgetting is about a person, not one of
/// their sessions; `session` is refused with the verbs that act on one.
fn classify_forget(reach: Option<Reach>, args: MutationArgs) -> Result<Option<ForgetArg>> {
    let Some(target) = args.positional.first().cloned() else {
        return Ok(None);
    };
    match reach {
        Some(Reach::User) => {}
        Some(Reach::Session) => bail!(
            ".mesh access forget acts on a user: `.mesh access forget user {target}` erases everything you know about the user of that session, while `.mesh access revoke session {target}` takes back the trust in the session and `.mesh access block session {target}` refuses it."
        ),
        None => return Err(reach_needed("forget", &target)),
    }
    let confirm = confirmed_user_arg(args.yes, args.dry_run, args.confirm, "forget")?;
    Ok(Some(ForgetArg { target, confirm }))
}

#[derive(Debug)]
enum BlockArg {
    Destination {
        target: String,
        yes: bool,
        note: Option<String>,
    },
    Identity {
        target: String,
        yes: bool,
        note: Option<String>,
    },
}

/// `access block` and `access unblock` take `user <who>` or `session <who>`; `None` when
/// no address was named.
fn classify_block(
    reach: Option<Reach>,
    args: MutationArgs,
    verb: &str,
) -> Result<Option<BlockArg>> {
    let Some(target) = args.positional.into_iter().next() else {
        return Ok(None);
    };
    let (yes, note) = (args.yes, args.note);
    match reach {
        Some(Reach::User) => Ok(Some(BlockArg::Identity { target, yes, note })),
        Some(Reach::Session) => Ok(Some(BlockArg::Destination { target, yes, note })),
        None => Err(reach_needed(verb, &target)),
    }
}

/// Why a verb declines to reach a session that is in the table but not trusted, `who`
/// naming it `<user> / <session>` and `only` being the verb's own rule; `None` for a
/// trusted one.
pub(super) fn trust_refusal(
    who: &str,
    verdict: Verdict,
    standing: IdentityStanding,
    only: &str,
) -> Option<String> {
    (verdict.decision != Decision::Allow).then(|| untrusted_line(who, verdict, standing, only))
}

/// The line `.mesh access trust` adds for a record the newly trusted instance supersedes: its mark
/// is cleared, and what the old key keeps, a grant or a refusal, stays, with the verb that
/// changes it.
fn superseded_line(old: &BindingConflict, identity_grants_all: bool) -> String {
    let destination = &old.destination_hash;
    let standing = if old.denied {
        format!(
            "The old key stays refused there; {}.",
            denied_remedy(destination, &old.bound_identity)
        )
    } else {
        format!(
            "The old record stays trusted for the old key; {}.",
            trusted_remedy(destination, &old.bound_identity, identity_grants_all)
        )
    };
    format!(
        "  This session was trusted before as {destination} under another user's key; that record's key-change mark is cleared. {standing}"
    )
}

/// The cached requests to be trusted, each row naming the session `<user> / <session>`
/// with the hashes last, then one line per user whose requests the rate limit dropped
/// within the last refill interval; a user whose every request was dropped is listed
/// under the empty-list sentence rather than hidden by it. The gate remembers at most
/// `KNOCK_DROPS_REMEMBERED` drops per user, so a count at that cap reads `N+`. Each
/// drop line ends with what trusts the user: trusting one of their listed requests, or
/// the fact that none is on file. The intro column is rendered at the length the cache
/// keeps an intro, never shorter. The table holds the peers' names and intros, so it is
/// quoted as it stands; the sentences around it follow the prefix.
pub(super) fn render_knocks(
    namer: &Namer,
    records: &[KnockRecord],
    now: SystemTime,
    dropped: &[DroppedKnocks],
) -> NoticeText {
    let mut lines = Vec::new();
    if records.is_empty() {
        lines.push(NoticeText::from(
            "No requests to be trusted. A session that asks you to trust it appears here.",
        ));
    } else {
        let mut table = mesh_table(&KNOCKS_TABLE_HEADER);
        for knock in records {
            let age = knock
                .received_at
                .time()
                .map(|then| age_text(now, then))
                .unwrap_or_else(|| "unknown".to_string());
            table.add_row([
                namer
                    .who(Some(&knock.identity_hash), &knock.destination_hash)
                    .to_string(),
                name_label(knock.display_name.as_deref()),
                age,
                peer_line(knock.intro.as_deref(), KNOCK_INTRO_MAX_CHARS)
                    .unwrap_or_else(|| "(no intro)".to_string()),
                short(&knock.identity_hash).to_string(),
                short(&knock.destination_hash).to_string(),
            ]);
        }
        lines.push(NoticeText::default().peer(table.to_string()));
        lines.push(NoticeText::from(format!(
            "{}. Names and intros are those sessions' own text; .mesh access trust session <who> trusts one.",
            plural(records.len(), "request", "requests")
        )));
    }
    for drop in dropped {
        let next = if drop.next_token_in.is_zero() {
            "the next one is accepted now".to_string()
        } else {
            format!(
                "{RATE_LIMITED_NEXT_LEAD}{}m",
                drop.next_token_in.as_secs().div_ceil(60).max(1)
            )
        };
        let count = if drop.count >= KNOCK_DROPS_REMEMBERED {
            format!("{}+", drop.count)
        } else {
            drop.count.to_string()
        };
        let newest_cached = records
            .iter()
            .find(|knock| knock.identity_hash == drop.identity_hash);
        let serve = match newest_cached {
            Some(knock) => format!(
                "{RATE_LIMITED_LISTED_LEAD}{}{RATE_LIMITED_LISTED_TAIL}",
                knock.destination_hash
            ),
            None => RATE_LIMITED_NONE_ON_FILE.to_string(),
        };
        lines.push(NoticeText::from(format!(
            "{}{RATE_LIMITED_FROM}{}{RATE_LIMITED_IN_THE_LAST}{}{RATE_LIMITED_NOTE}{next}){serve}",
            count,
            namer.user(Some(&drop.identity_hash)),
            period_text(KNOCK_BUCKET_REFILL_INTERVAL),
        )));
    }
    joined_text(lines, "\n")
}

pub(crate) const RATE_LIMITED_FROM: &str = " request(s) from ";
pub(crate) const RATE_LIMITED_IN_THE_LAST: &str = " dropped in the last ";
pub(crate) const RATE_LIMITED_NOTE: &str = " (rate limit; ";
pub(crate) const RATE_LIMITED_NEXT_LEAD: &str = "next accepted in ";
pub(crate) const RATE_LIMITED_LISTED_LEAD: &str =
    "; their earlier requests are listed above, .mesh access trust session ";
pub(crate) const RATE_LIMITED_LISTED_TAIL: &str = " on one of them trusts it";
pub(crate) const RATE_LIMITED_NONE_ON_FILE: &str = "; none of their requests is on file";

pub(crate) const KNOCKS_TABLE_HEADER: [&str; 6] =
    ["who", "name", "age", "intro", "user", "session"];

#[cfg(test)]
mod tests;

#[cfg(all(test, unix))]
mod core_tests;
