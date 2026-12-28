use super::*;
use crate::mesh::connects::{CONNECT_RECORD_VERSION, ConnectRecord, ConnectStore};
use crate::mesh::invite::{self, ConnectTrust, InviteCode};
use crate::mesh::invites::InviteScope;

pub(super) const KNOCK_REFUSAL_TAIL: &str = "No request to be trusted is sent to a session you blocked or to a user you blocked; `.mesh access unblock session <who>` or `.mesh access trust session <who>` lifts the one, `.mesh access unblock user <who>` the other.";
pub(super) const UNHEARD_KNOCK_REFUSAL_TAIL: &str = "No request to be trusted is sent to a session you blocked, and the mesh is not asked about one you have not seen; `.mesh access unblock session <who>` lifts the block.";

pub(super) const TRUST_REFUSAL_TAIL: &str = "You are not asking the mesh about a session you blocked and have not seen; run `.mesh access unblock session <who>`, then `.mesh access trust session <who>` again.";

const OWN_IDENTITY_TRUSTED: &str =
    "This is you: your other sessions on this config dir can now message this one.";

/// How long a trusted instance goes unheard before `.mesh access revoke --stale` lists it, when
/// `--older-than` is not given.
const PRUNE_DEFAULT_OLDER_THAN: Duration = Duration::from_secs(30 * 24 * 60 * 60);

pub(super) fn knocks(ctx: &RequestContext) -> Result<()> {
    let runtime = live(ctx)?;
    let now = SystemTime::now();
    let records = runtime.pending_knocks(now)?;
    let dropped = runtime.dropped_knocks(Instant::now());
    MeshOutput.say(render_knocks(&runtime.namer(), &records, now, &dropped));
    if records.is_empty() || !can_ask() {
        return Ok(());
    }
    walk_knocks(ctx, &runtime, &records, now)
}

const KNOCK_TRUST: &str = "Trust this session";
const KNOCK_DECLINE: &str = "Decline";
const KNOCK_BLOCK: &str = "Block this session";
const KNOCK_SKIP: &str = "Skip";

/// Asks once about each session in `records`, newest first. The pick is the consent, so
/// nothing asks again; Esc ends the walk and Ctrl-C stops the command. A trust or block
/// runs before the session's requests leave the cache, because trusting a session not in
/// the peer table takes its cached request as the proof of its user.
fn walk_knocks(
    ctx: &RequestContext,
    runtime: &MeshRuntime,
    records: &[KnockRecord],
    now: SystemTime,
) -> Result<()> {
    let store = runtime.trust();
    let namer = runtime.namer();
    for (knock, count) in knock_sessions(records) {
        let identity = &knock.identity_hash;
        let destination = &knock.destination_hash;
        let who = namer.who(Some(identity), destination);
        let question = knock_question(&who, knock, count, now);
        let pick = Pick {
            group: "access",
            verb: "requests",
            question: &question,
            options: [KNOCK_TRUST, KNOCK_DECLINE, KNOCK_BLOCK, KNOCK_SKIP]
                .map(str::to_string)
                .to_vec(),
            help: Some(knock_help(
                &who,
                knock,
                session_blocked(&store, destination),
            )),
        };
        let Some(choice) = pick_one(ctx.prompter.as_ref(), pick)? else {
            return Ok(());
        };
        match choice.as_str() {
            KNOCK_TRUST => {
                refuse_own_session(runtime, destination)?;
                trust_session(ctx, &store, destination, now)?;
                warn_unless_removed(runtime.remove_knocks(identity, destination), &who);
            }
            KNOCK_BLOCK => {
                block_session(ctx, &store, &namer, destination, None, now)?;
                warn_unless_removed(runtime.remove_knocks(identity, destination), &who);
            }
            KNOCK_DECLINE => {
                runtime.remove_knocks(identity, destination)?;
                reset_knock_surfacing(ctx, identity);
                let requests = if count == 1 {
                    "the request to be trusted".to_string()
                } else {
                    format!("the {count} requests to be trusted")
                };
                out_text(&format!(
                    "Declined {requests} from {who}; it can ask again."
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Each session in `records` with how many requests it left, in first-seen order, so
/// with `records` newest first each session carries its newest request.
fn knock_sessions(records: &[KnockRecord]) -> Vec<(&KnockRecord, usize)> {
    let mut sessions: Vec<(&KnockRecord, usize)> = Vec::new();
    for record in records {
        let seen = sessions.iter_mut().find(|(newest, _)| {
            newest.identity_hash == record.identity_hash
                && newest.destination_hash == record.destination_hash
        });
        match seen {
            Some((_, count)) => *count += 1,
            None => sessions.push((record, 1)),
        }
    }
    sessions
}

/// A nameless session reads `(no name, <age>)`, the words the table's name column uses.
fn knock_question(who: &Who, knock: &KnockRecord, count: usize, now: SystemTime) -> String {
    let age = knock
        .received_at
        .time()
        .map(|then| age_text(now, then))
        .unwrap_or_else(|| "unknown".to_string());
    let name = shown_name(knock.display_name.as_deref()).unwrap_or_else(|| "no name".to_string());
    if count == 1 {
        format!("Request to be trusted from {who} ({name}, {age})")
    } else {
        format!("{count} requests to be trusted from {who} ({name}, newest {age})")
    }
}

/// The full-screen UI shows the table only once the command returns, so each question
/// carries the intro and what each answer does. `blocked` is whether the session is
/// blocked now, which trusting it would lift.
fn knock_help(who: &Who, knock: &KnockRecord, blocked: bool) -> String {
    let intro = match peer_line(knock.intro.as_deref(), KNOCK_INTRO_MAX_CHARS) {
        Some(intro) => format!("Intro: \"{intro}\""),
        None => "No intro.".to_string(),
    };
    [
        intro,
        trust_session_disclosure(who, blocked),
        block_session_disclosure(who, true),
        "Decline drops the request and lets the session ask again; Skip leaves it listed; Esc stops asking.".to_string(),
    ]
    .join("\n")
}

/// The trust or block stands either way, so a cache that could not be rewritten is a
/// warning rather than an error.
fn warn_unless_removed(removed: Result<usize>, who: &Who) {
    if let Err(err) = removed {
        err_text(&format!(
            "The request to be trusted from {who} could not be taken off the list, so it may still be listed: {err:#}."
        ));
    }
}

/// Unlike the other one-peer verbs, a request to be trusted is not gated on you trusting
/// the session: it is what a session that has not trusted you is asked with. It is still
/// refused for a session you blocked or a user you blocked.
pub(super) async fn knock(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "access", "ask")?;
    let target = match args.positional.first() {
        Some(target) => target.clone(),
        None => match ask_target(ctx)? {
            Some(hash) => hash,
            None => return Ok(()),
        },
    };
    let destination = destination_hash(ctx, &target)?;
    let runtime = live(ctx)?;
    let Some(Contact { peer, asked }) = heard_or_asked(
        &runtime,
        &destination,
        UNHEARD_KNOCK_REFUSAL_TAIL,
        abort_signal,
    )
    .await?
    else {
        return Ok(());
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
    let intro = KnockIntro::new(args.intro.as_deref().unwrap_or(""))?;
    let preview = knock_confirmation(
        &name,
        &destination,
        trust_label(verdict, standing),
        intro.as_str(),
    )
    .render(live_prefix());
    out_path_text(&preview);
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &preview,
        "Ask to be trusted?",
        "--yes",
        args.yes,
    )? {
        MeshOutput.say("Nothing was sent.");
        return Ok(());
    }
    let route = match route_to(&runtime, &destination, asked, abort_signal).await {
        Ok(route) => route,
        Err(Unrouted::NoAnswer) => {
            let text = format!(
                "{}{} {KNOCK_UNREACHABLE_TAIL}",
                unreachable_head(&destination),
                left_mesh_hint(Some(&peer), SystemTime::now())
            );
            return Err(session_led_or_plain(text, &name, &destination));
        }
        Err(Unrouted::Interrupted) => {
            MeshOutput.say("Request interrupted.");
            return Ok(());
        }
    };
    MeshOutput.say(
        NoticeText::default()
            .frame(ASKING_LEAD)
            .peer(name.as_str())
            .frame(KNOCK_PROGRESS_TAIL),
    );
    result_follows();
    let outcome = tokio::select! {
        outcome = runtime.knock(route, &intro) => outcome,
        _ = wait_user_interrupt(Some(abort_signal)) => {
            MeshOutput.say("Request interrupted.");
            return Ok(());
        }
    };
    match outcome {
        Ok(outcome) => MeshOutput.say(knock_report(&name, &outcome)),
        Err(err) => return Err(QuotingError::wrap(err.notice())),
    }
    Ok(())
}

fn ask_target(ctx: &RequestContext) -> Result<Option<String>> {
    pick_missing(
        ctx,
        "access",
        "ask",
        "Ask which session to trust you?",
        |runtime| {
            session_choices(
                &runtime.namer(),
                &session_standings(runtime),
                askable,
                SystemTime::now(),
            )
        },
    )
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
    let Some(arg) = access_arg(ctx, &TRUST_PICK, rest, classify_trust)? else {
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let mesh = &*ctx.app.mesh;
    let now = SystemTime::now();
    match arg {
        TrustArg::Destination { target, yes } => {
            let destination = destination_hash(ctx, &target)?;
            if let Some(runtime) = mesh.get() {
                refuse_own_session(&runtime, &destination)?;
                if runtime.peer_row(&destination).is_none()
                    && mesh.knock(&destination, now).is_none()
                    && heard_or_asked(&runtime, &destination, TRUST_REFUSAL_TAIL, abort_signal)
                        .await?
                        .is_none()
                {
                    return Ok(());
                }
            }
            let who = session_who(ctx, &store, &destination);
            let preview = trust_session_disclosure(&who, session_blocked(&store, &destination));
            let preview = out_text_shown(&preview);
            let question = format!("Trust {who}?");
            if !confirm_preview_or_flag(ctx.prompter.as_ref(), &preview, &question, "--yes", yes)? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            trust_session(ctx, &store, &destination, now)?;
        }
        TrustArg::Identity { target, yes } => {
            let (identity, via) = user_target(ctx, &target)?;
            let own_identity = live(ctx)?.fingerprint() == identity;
            let namer = trust_namer(ctx, &store);
            let words = UserWords::of(&namer, &identity);
            let UserWords {
                user,
                every_session,
                theirs,
                ..
            } = &words;
            if own_identity && grants_all(&store, &identity) {
                out_text(&format!(
                    "This is you, and every session of yours is trusted already, so nothing was changed; .mesh access revoke user {identity} takes that back."
                ));
                return Ok(());
            }
            let mut preview = via_session_clause(&namer, &identity, via.as_deref());
            preview.push_str(&format!(
                "This trusts {user}, covering {every_session}, now and later: each can message you, ask your envoy and fetch the files you share. Should {user} ever change keys, you are told when a session is seen under the new one, but nothing is marked; .mesh access trust session <who> is the grant that keeps a mark."
            ));
            let refused = store.denied_destinations_of(mesh, &identity)?.len();
            if refused > 0 {
                preview.push_str(&format!(
                    " {} of {theirs} stay blocked; .mesh access unblock session <who> lifts each.",
                    plural(refused, "session", "sessions")
                ));
            }
            let preview = out_text_shown(&preview);
            let question = format!("Trust {every_session}, now and later?");
            if !confirm_preview_or_flag(ctx.prompter.as_ref(), &preview, &question, "--yes", yes)? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            let change = store.trust_identity(mesh, &identity, TrustOptions::default(), now)?;
            reset_knock_surfacing(ctx, &identity);
            fetch_cards_after_grant(ctx, &identity, None);
            let mut lines = vec![format!(
                "Trusted {user}, every session of {theirs}, now and later - {}.",
                change_text(change)
            )];
            if own_identity {
                lines.push(OWN_IDENTITY_TRUSTED.to_string());
            }
            out_text(&lines.join("\n"));
        }
    }
    Ok(())
}

/// Whether the session at `destination` itself is blocked, as opposed to its user.
pub(super) fn session_blocked(store: &TrustStore, destination: &str) -> bool {
    store.records().iter().any(|record| {
        record.tier == Tier::Destination && record.hash == destination && record.denied
    })
}

/// What trusting the session does, ending with the lifted block when `blocked`.
fn trust_session_disclosure(who: &Who, blocked: bool) -> String {
    let mut disclosure = format!(
        "This trusts {who}: that session can message you, ask your envoy and fetch the files you share."
    );
    if blocked {
        disclosure.push_str(" This also lifts the block on it.");
    }
    disclosure
}

/// Trusts the session at `destination` once the owner has agreed, and reports it.
fn trust_session(
    ctx: &RequestContext,
    store: &TrustStore,
    destination: &str,
    now: SystemTime,
) -> Result<()> {
    let outcome =
        store.trust_destination(&*ctx.app.mesh, destination, TrustOptions::default(), now)?;
    reset_knock_surfacing(ctx, &outcome.identity_hash);
    fetch_cards_after_grant(ctx, &outcome.identity_hash, Some(&outcome.destination_hash));
    let namer = trust_namer(ctx, store);
    out_text(&trusted_session_lines(store, &namer, &outcome).join("\n"));
    Ok(())
}

/// What a session trust that went through reports: the trusted line, then the lifted block
/// and each record the trust superseded.
fn trusted_session_lines(store: &TrustStore, namer: &Namer, outcome: &TrustOutcome) -> Vec<String> {
    let mut lines = vec![trusted_destination_line(store, namer, outcome)];
    if outcome.deny_lifted {
        lines.push("The block on this session is lifted.".to_string());
    }
    lines.extend(
        outcome
            .superseded
            .iter()
            .map(|old| superseded_line(old, grants_all(store, &old.bound_identity))),
    );
    lines
}

/// The owner just acted on `identity`, so each of its instances earns one knock line
/// again. A mesh that is off holds no gate and so nothing to reset.
pub(super) fn reset_knock_surfacing(ctx: &RequestContext, identity: &str) {
    if let Some(runtime) = ctx.app.mesh.get() {
        runtime.reset_knocks_surfaced(identity);
    }
}

/// The owner just trusted `identity` (or its one session `destination`), so each session
/// the grant covers is asked for its card once, for the names it advertises.
pub(super) fn fetch_cards_after_grant(
    ctx: &RequestContext,
    identity: &str,
    destination: Option<&str>,
) {
    if let Some(runtime) = ctx.app.mesh.get() {
        runtime.fetch_cards_after_owner_grant(identity, destination);
    }
}

const CONNECT_ONLY_SESSION: &str = "Only this session";
const CONNECT_EVERY_SESSION: &str = "Every session of this user";
const CONNECT_WAITING: &str = "Send this reply code back to whoever invited you, for them to enter with `.mesh invite accept <reply-code>`. You are waiting for them to accept: until they enter it, their session does not answer yours.";
const CONNECT_LOST_CODE: &str =
    "Lost the reply code? Run `.mesh connect` with the same invite code again to see it.";

/// Trusts whoever sent the invite code on the line and prints the reply code that lets
/// them trust this session back. The inviter is not asked for its card here, since it
/// does not answer until it has entered the reply code.
pub(super) async fn connect(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let (code, scope) = parse_connect_args(rest.unwrap_or(""))?;
    if code.is_empty() {
        MeshOutput.usage("", "connect");
        return Ok(());
    }
    let invite = InviteCode::decode(&code)?;
    let runtime = live(ctx)?;
    let destination = hex_lower(invite.session_address());
    refuse_own_session(&runtime, &destination)?;
    let store = trust_store(ctx)?;
    if session_blocked(&store, &destination) {
        let who = session_who(ctx, &store, &destination);
        bail!(
            "You blocked this session ({who}). Unblock it with `.mesh access unblock session {}` first if you want to connect.",
            short(&destination)
        );
    }
    if runtime.peer_row(&destination).is_none()
        && heard_or_asked(&runtime, &destination, TRUST_REFUSAL_TAIL, abort_signal)
            .await?
            .is_none()
    {
        return Ok(());
    }
    let scope = match scope {
        Some(scope) => scope,
        None => match pick_connect_scope(ctx)? {
            Some(scope) => scope,
            None => return Ok(()),
        },
    };
    let own_session: [u8; 16] = decode_hex(&runtime.current_destination_hash())
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| anyhow!("This session's address could not be read."))?;
    let now = SystemTime::now();
    let outcome = invite::connect(&store, &*ctx.app.mesh, &own_session, &invite, scope, now)?;
    let identity = match &outcome.trusted {
        ConnectTrust::Session(trusted) => canonical_hash(&trusted.identity_hash),
        ConnectTrust::User { identity_hash, .. } => Some(identity_hash.clone()),
    };
    let recorded = ConnectStore::new(runtime.cache_dir()).record(ConnectRecord {
        version: CONNECT_RECORD_VERSION,
        destination: destination.clone(),
        identity,
        scope,
        created: Rfc3339::at(now),
    });
    let namer = trust_namer(ctx, &store);
    let mut lines = match &outcome.trusted {
        ConnectTrust::Session(trusted) => {
            reset_knock_surfacing(ctx, &trusted.identity_hash);
            trusted_session_lines(&store, &namer, trusted)
        }
        ConnectTrust::User {
            identity_hash,
            change,
        } => {
            reset_knock_surfacing(ctx, identity_hash);
            let UserWords { user, theirs, .. } = UserWords::of(&namer, identity_hash);
            vec![format!(
                "Trusted {user}, every session of {theirs}, now and later - {}.",
                change_text(*change)
            )]
        }
    };
    lines.push(format!("Your reply code: {}", outcome.reply));
    lines.push(CONNECT_WAITING.to_string());
    lines.push(CONNECT_LOST_CODE.to_string());
    out_text(&lines.join("\n"));
    // The trust is already given, so a list that could not be written only costs the
    // waiting mark in `.mesh people list`.
    if let Err(err) = recorded {
        err_text(&format!(
            "Your reply code could not be noted as waiting for them to accept, so `.mesh people list` will not show it: {err:#}."
        ));
    }
    Ok(())
}

/// The code and the scope flag of a `.mesh connect` line. A code may be typed with spaces
/// between its groups, so every word that is not a flag belongs to it.
fn parse_connect_args(rest: &str) -> Result<(String, Option<InviteScope>)> {
    let mut scope = None;
    let mut code = Vec::new();
    for token in rest.split_whitespace() {
        let flagged = match token {
            "--session" => InviteScope::Session,
            "--user" => InviteScope::User,
            _ if token.starts_with("--") => return Err(unexpected(token, "", "connect")),
            _ => {
                code.push(token);
                continue;
            }
        };
        if scope.replace(flagged).is_some() {
            return Err(unexpected(token, "", "connect"));
        }
    }
    Ok((code.join(" "), scope))
}

/// `None` when the question was dismissed, or there was no terminal to ask on and the
/// usage was printed instead.
fn pick_connect_scope(ctx: &RequestContext) -> Result<Option<InviteScope>> {
    let pick = Pick {
        group: "",
        verb: "connect",
        question: "Trust only the session that invited you, or every session of its user?",
        options: [CONNECT_ONLY_SESSION, CONNECT_EVERY_SESSION]
            .map(str::to_string)
            .to_vec(),
        help: Some("Put --session or --user on the line to skip this question.".to_string()),
    };
    Ok(
        pick_one(ctx.prompter.as_ref(), pick)?.map(|choice| match choice.as_str() {
            CONNECT_EVERY_SESSION => InviteScope::User,
            _ => InviteScope::Session,
        }),
    )
}

/// Without `--confirm` this is a dry run: it lists what would go and prints the token that
/// removes exactly that many. The token, not `--yes`, is the consent, and it is checked
/// against a fresh count so a list that moved since the dry run is never pruned blind.
fn prune(
    ctx: &RequestContext,
    store: &TrustStore,
    mesh: &dyn LiveMesh,
    older_than: Option<Duration>,
    confirm: Option<String>,
    now: SystemTime,
) -> Result<()> {
    let threshold = older_than.unwrap_or(PRUNE_DEFAULT_OLDER_THAN);
    let threshold_text = older_than_text(threshold);
    let expected = confirm.as_deref().map(prune_token_count).transpose()?;
    let stale = store.prune_destinations(mesh, threshold, now, true)?;
    if let Some(expected) = expected
        && expected != stale.len()
    {
        bail!(
            "The stale list has changed since the dry run (now {}, token names {expected}); run .mesh access revoke --stale again for a fresh token.",
            stale.len()
        );
    }
    if stale.is_empty() {
        out_text(&format!(
            "No trusted session has gone unseen for {threshold_text}; nothing to drop."
        ));
        return Ok(());
    }
    let namer = trust_namer(ctx, store);
    let records = store.records();
    let label_of = |hash: &str| {
        records
            .iter()
            .find(|record| record.hash == *hash)
            .map_or_else(
                || short(hash).to_string(),
                |record| record_label(&namer, record),
            )
    };
    if expected.is_none() {
        let mut lines = vec![format!(
            "Trusted sessions not seen in the last {threshold_text}:"
        )];
        let mut key_changed = 0;
        for hash in &stale {
            let who = records
                .iter()
                .find(|record| record.hash == *hash)
                .map(|record| {
                    let mut who = format!(
                        "{}  last seen {}",
                        record_label(&namer, record),
                        age_text(now, record.last_seen_at)
                    );
                    if let Some(change) = &record.key_changed {
                        key_changed += 1;
                        who.push_str(&format!(
                            " key changed: seen under user {} {}",
                            short(&change.seen_identity),
                            age_text(now, change.at)
                        ));
                    }
                    who
                })
                .unwrap_or_default();
            lines.push(format!("  {who}  {hash}"));
        }
        let older_than_flag = older_than
            .map(|_| format!(" --older-than {threshold_text}"))
            .unwrap_or_default();
        let marked = match key_changed {
            0 => String::new(),
            n => format!(", {n} of them marked key-changed"),
        };
        lines.push(format!(
            "{DRY_RUN_NOTHING_CHANGED} To revoke these {}{marked}, run: .mesh access revoke --stale{older_than_flag} --confirm prune-{}",
            plural(stale.len(), "session", "sessions"),
            stale.len()
        ));
        out_text(&lines.join("\n"));
        return Ok(());
    }
    let removed = store.prune_destinations(mesh, threshold, now, false)?;
    let mut lines = vec![format!(
        "Revoked {}:",
        plural(removed.len(), "trusted session", "trusted sessions")
    )];
    lines.extend(
        removed
            .iter()
            .map(|hash| format!("  {}  {hash}", label_of(hash))),
    );
    out_text(&lines.join("\n"));
    match live(ctx)?.prune_knocks(now) {
        Ok(0) => {}
        Ok(dropped) => out_text(&format!(
            "Dropped {} that had expired.",
            plural(dropped, "request to be trusted", "requests to be trusted")
        )),
        Err(err) => err_text(&format!(
            "The expired requests to be trusted could not be dropped: {err:#}"
        )),
    }
    Ok(())
}

/// The preview and the write are two store calls, so a change between them shows in the
/// final line.
pub(super) fn untrust(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(arg) = access_arg(ctx, &REVOKE_PICK, rest, classify_untrust)? else {
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let mesh: &dyn LiveMesh = ctx.app.mesh.as_ref();
    let now = SystemTime::now();
    match arg {
        UntrustArg::Destination {
            target,
            yes,
            dry_run,
        } => {
            let destination = destination_hash(ctx, &target)?;
            let preview = store.untrust_destination(mesh, &destination, true)?;
            let namer = trust_namer(ctx, &store);
            let who = namer.who(Some(&preview.identity), &destination);
            let disclosure = format!(
                "{REVOKES_LEAD}{who}{REVOKES_MIDDLE}{}{REVOKES_TAIL}{}",
                who.user,
                untrusted_tail(&destination, preview.deny_stays)
            );
            let disclosure = out_text_shown(&disclosure);
            if dry_run {
                out_text(DRY_RUN_NOTHING_CHANGED);
                return Ok(());
            }
            let question = format!("Revoke {who}?");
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
            let outcome = store.untrust_destination(mesh, &destination, false)?;
            reset_knock_surfacing(ctx, &outcome.identity);
            forget_pending_connect(ctx, &destination);
            let who = namer.who(Some(&outcome.identity), &destination);
            out_text(&format!(
                "Revoked {who}: {} stays known and can ask again. {}",
                who.user,
                untrusted_tail(&destination, outcome.deny_stays)
            ));
        }
        UntrustArg::Identity { target, confirm } => {
            let (identity, via) = user_target(ctx, &target)?;
            let confirmed = confirm.is_some();
            let namer = trust_namer(ctx, &store);
            untrust_identity(
                &store,
                &namer,
                mesh,
                &identity,
                via.as_deref(),
                confirm,
                now,
            )?;
            if confirmed {
                reset_knock_surfacing(ctx, &identity);
                forget_pending_connect(ctx, &identity);
            }
        }
        UntrustArg::Stale {
            older_than,
            confirm,
        } => {
            prune(ctx, &store, mesh, older_than, confirm, now)?;
        }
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

/// Ends any wait on a reply code to the session or user `hash`, in the list under the
/// running node's cache dir or, with the mesh off, the configured one. The untrust or
/// block stands either way, so a list that could not be rewritten is a warning.
fn forget_pending_connect(ctx: &RequestContext, hash: &str) {
    let cache_dir = ctx
        .app
        .mesh
        .get()
        .map(|runtime| runtime.cache_dir().to_path_buf())
        .unwrap_or_else(|| MeshPaths::from_env().cache_dir);
    if let Err(err) = ConnectStore::new(&cache_dir).forget(hash) {
        err_text(&format!(
            "The wait for them to accept your reply code could not be cleared, so `.mesh people list` may still show it: {err:#}."
        ));
    }
}

/// The namer for the trust verbs: the running node's, else one read from `store` alone
/// when the node is off, which knows no session of yours.
fn trust_namer(ctx: &RequestContext, store: &TrustStore) -> Namer {
    match ctx.app.mesh.get() {
        Some(runtime) => runtime.namer(),
        None => Namer::new(store.people(&[]), None, HashMap::new()),
    }
}

/// Like `prune`, a dry run until the printed token comes back; the store's dry run is the
/// refusal check and names what goes. Every grant goes, the one for every session and each
/// session's own, while the user stays known but not trusted: their requests to be trusted
/// are still listed, and their names and the envoy memory of them stay for `access forget`.
/// `via` is the session the user was named by, which the dry run names first.
fn untrust_identity(
    store: &TrustStore,
    namer: &Namer,
    mesh: &dyn LiveMesh,
    identity: &str,
    via: Option<&str>,
    confirm: Option<String>,
    now: SystemTime,
) -> Result<()> {
    let preview = store.untrust_identity(mesh, identity, true)?;
    let words = UserWords::of(namer, identity);
    let UserWords {
        user,
        every_session,
        theirs,
        ..
    } = &words;
    let expected = format!("revoke-{}", short(identity));
    if let Some(token) = &confirm
        && *token != expected
    {
        bail!(
            "'{token}' is not the token for {user}; run .mesh access revoke user {identity} --confirm {expected}"
        );
    }
    let known_tail = if namer.is_you(identity) {
        "Your other sessions on this config dir can no longer message this one.".to_string()
    } else {
        format!(
            "{user} stays known but not trusted: they cannot message you or use anything you share, and when they ask to be trusted again, .mesh access requests lists it. Their name and what your envoy remembers of them stay; .mesh access forget user {identity} erases those too."
        )
    };
    match confirm {
        None => {
            let records = store.records();
            let mut lines = vec![format!(
                "{}Revoking {user} takes back:",
                via_session_clause(namer, identity, via)
            )];
            if preview.was_granting {
                lines.push(format!("  the trust in {every_session}, now and later"));
            }
            for hash in &preview.removed {
                let record = records.iter().find(|record| record.hash == *hash);
                lines.push(format!(
                    "  {}  last seen {}  {hash}",
                    namer.who(Some(identity), hash),
                    record.map_or_else(
                        || "-".to_string(),
                        |record| age_text(now, record.last_seen_at)
                    ),
                ));
            }
            let blocked = records
                .iter()
                .filter(|record| {
                    record.tier == Tier::Destination
                        && record.denied
                        && record.identity.as_deref() == Some(identity)
                })
                .count();
            match blocked {
                0 => {}
                1 => lines.push(format!(
                    "  (1 session of {theirs} is blocked, and stays so)"
                )),
                n => lines.push(format!(
                    "  ({n} sessions of {theirs} are blocked, and stay so)"
                )),
            }
            lines.push(known_tail);
            lines.push(format!(
                "{DRY_RUN_NOTHING_CHANGED} To revoke, run: .mesh access revoke user {identity} --confirm {expected}"
            ));
            out_text(&lines.join("\n"));
        }
        Some(_) => {
            let revoked = store.untrust_identity(mesh, identity, false)?;
            let what = match (revoked.was_granting, revoked.removed.len()) {
                (true, 0) => format!("the trust in every session of {theirs} is gone"),
                (true, n) => format!(
                    "the trust in every session of {theirs} and in {} is gone",
                    plural(n, "session on its own", "sessions on their own")
                ),
                (false, n) => format!(
                    "the trust in {} of {theirs} is gone",
                    plural(n, "session", "sessions")
                ),
            };
            out_text(&format!(
                "Revoked {user}: {what}. {known_tail} .mesh access trust user {identity} trusts them again."
            ));
        }
    }
    Ok(())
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

/// Like `access revoke user`, a dry run until the printed token comes back, with the
/// `forget-<short>` token. The trust store is swept first and the knock gate after it, so
/// a request to be trusted that lands between the two is filed against a stranger and
/// kept. The remembered attachments, grants and access requests are swept third. The
/// user's name is read before the sweep, since the sweep erases it.
pub(super) fn forget(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(ForgetArg { target, confirm }) = access_arg(ctx, &FORGET_PICK, rest, classify_forget)?
    else {
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let runtime = live(ctx)?;
    let mesh: &dyn LiveMesh = ctx.app.mesh.as_ref();
    let now = SystemTime::now();
    let (identity, via) = user_target(ctx, &target)?;
    let namer = runtime.namer();
    let user = namer.user(Some(&identity));
    let preview = store.forget_identity(mesh, &identity, true)?;
    let knocks = runtime
        .pending_knocks(now)
        .context("The list of requests to be trusted could not be read")?
        .into_iter()
        .filter(|knock| knock.identity_hash == identity)
        .count();
    let claims = runtime.memory().claim_count(&identity);
    let memory = store.remembered_envoy_threads(&identity);
    // Memory that cannot be counted, in whole or in one unreadable store, may hold
    // threads, so the sweep is offered all the same.
    let remembered = match &memory {
        Some(Ok(remembered)) => remembered.threads > 0 || remembered.unreadable_stores > 0,
        Some(Err(_)) => true,
        None => false,
    };
    if preview.is_empty() && knocks == 0 && claims == 0 && !remembered {
        bail!("{user}{STRANGER_ALREADY_LEAD}{identity}{STRANGER_ALREADY_TAIL}");
    }
    let expected = format!("forget-{}", short(&identity));
    if let Some(token) = &confirm
        && *token != expected
    {
        bail!(
            "'{token}' is not the token for {user}; run .mesh access forget user {identity} --confirm {expected}"
        );
    }
    let records = store.records();
    let erased = |forgotten: &Forgotten, knocks: usize, claims: usize| -> Vec<String> {
        let mut lines = Vec::new();
        if forgotten.identity_record {
            lines.push(format!("  the record of {user}  {identity}"));
        }
        for hash in &forgotten.instances {
            let record = records.iter().find(|record| record.hash == *hash);
            lines.push(format!(
                "  {}  last seen {}{}  {hash}",
                record.map_or_else(
                    || namer.who(Some(&identity), hash).to_string(),
                    |record| record_label(&namer, record)
                ),
                record.map_or_else(
                    || "-".to_string(),
                    |record| age_text(now, record.last_seen_at)
                ),
                if forgotten.denies.contains(hash) {
                    "  blocked"
                } else {
                    ""
                }
            ));
        }
        for hash in &forgotten.denies {
            if !forgotten.instances.contains(hash) {
                lines.push(format!(
                    "  the block on {}  {hash}",
                    namer.who(Some(&identity), hash)
                ));
            }
        }
        if forgotten.blocked {
            lines.push(format!("  the block on {user}"));
        }
        if forgotten.names {
            lines.push("  the names of this user and their sessions".to_string());
        }
        if knocks > 0 {
            lines.push(format!(
                "  {}",
                plural(knocks, "request to be trusted", "requests to be trusted")
            ));
        }
        if claims > 0 {
            lines.push(format!(
                "  {}{FORGET_CLAIMS_TAIL}",
                plural(claims, FORGET_CLAIMS_ONE, FORGET_CLAIMS_MANY)
            ));
        }
        lines
    };
    match confirm {
        None => {
            let mut lines = vec![format!(
                "{}Forgetting {user} erases:",
                via_session_clause(&namer, &identity, via.as_deref())
            )];
            lines.extend(erased(&preview, knocks, claims));
            match &memory {
                Some(Ok(remembered)) if remembered.threads > 0 => lines.push(format!(
                    "  {}",
                    plural(
                        remembered.threads,
                        "remembered envoy conversation",
                        "remembered envoy conversations"
                    )
                )),
                Some(Err(err)) => lines.push(format!(
                    "  remembered envoy conversations  could not be counted: {}; they are swept all the same",
                    redact_hashes(&err.to_string())
                )),
                _ => {}
            }
            if let Some(Ok(remembered)) = &memory
                && let Some(stores) = unreadable_memory_stores(remembered.unreadable_stores)
            {
                lines.push(format!("  {stores}"));
            }
            lines.push(format!(
                "{DRY_RUN_NOTHING_CHANGED} To erase everything you know of {user}, run: .mesh access forget user {identity} --confirm {expected}"
            ));
            out_text(&lines.join("\n"));
        }
        Some(_) => {
            let forgotten = store.forget_identity(mesh, &identity, false)?;
            let knocks = runtime.forget_knocks_from(&identity);
            let claims = runtime.memory().forget_identity(&identity);
            runtime.forget_card_cadence(&identity);
            let mut lines = vec![format!("{FORGOT_LEAD}{user}{FORGOT_TAIL}")];
            lines.extend(erased(&forgotten, *knocks.as_ref().unwrap_or(&0), claims));
            lines.extend(envoy_memory_sweep_line(
                &identity,
                memory,
                store.remembered_envoy_threads(&identity),
            ));
            out_text(&lines.join("\n"));
            if let Err(err) = knocks {
                err_text(&format!(
                    "The list of requests to be trusted could not be rewritten, so theirs may still be listed: {err:#}; .mesh access forget user {identity} again rewrites it."
                ));
            }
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
    let classify = |reach, args| classify_block(reach, args, "block");
    let Some(arg) = access_arg(ctx, &BLOCK_PICK, rest, classify)? else {
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let mesh: &dyn LiveMesh = ctx.app.mesh.as_ref();
    let now = SystemTime::now();
    let namer = trust_namer(ctx, &store);
    match arg {
        BlockArg::Destination { target, yes, note } => {
            let destination = destination_hash(ctx, &target)?;
            let preview = store.deny_destination(mesh, &destination, None, now, true)?;
            let who = namer.who(preview.identity.as_deref(), &destination);
            // A note is the one thing a repeat block changes; without one there is nothing to ask.
            if preview.already_denied && !preview.record_removed && note.is_none() {
                out_text(&format!("{who} is already blocked."));
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            let disclosure =
                out_text_shown(&block_session_disclosure(&who, preview.identity.is_some()));
            if !confirm_preview_or_flag(
                ctx.prompter.as_ref(),
                &disclosure,
                &format!("Block {who}?"),
                "--yes",
                yes,
            )? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            block_session(ctx, &store, &namer, &destination, note, now)?;
        }
        BlockArg::Identity { target, yes, note } => {
            let (identity, via) = user_target(ctx, &target)?;
            let target = UserTarget {
                identity: &identity,
                via: via.as_deref(),
            };
            let confirm = |preview: &str, question: &str| {
                confirm_preview_or_flag(ctx.prompter.as_ref(), preview, question, "--yes", yes)
            };
            if block_identity(&store, &namer, mesh, target, confirm, note, now)? {
                reset_knock_surfacing(ctx, &identity);
                forget_pending_connect(ctx, &identity);
            }
        }
    }
    Ok(())
}

fn block_session_disclosure(who: &Who, user_known: bool) -> String {
    let user_clause = if user_known {
        format!("; {} is otherwise unchanged", who.user)
    } else {
        String::new()
    };
    format!(
        "This blocks {who}: it is refused and its requests to be trusted are ignored, and any trust you gave it goes{user_clause}."
    )
}

/// Blocks the session at `destination` once the owner has agreed, and reports it.
fn block_session(
    ctx: &RequestContext,
    store: &TrustStore,
    namer: &Namer,
    destination: &str,
    note: Option<String>,
    now: SystemTime,
) -> Result<()> {
    let outcome = store.deny_destination(ctx.app.mesh.as_ref(), destination, note, now, false)?;
    if let Some(identity) = &outcome.identity {
        reset_knock_surfacing(ctx, identity);
    }
    forget_pending_connect(ctx, destination);
    let who = namer.who(outcome.identity.as_deref(), destination);
    let user_clause = outcome.identity.as_ref().map_or_else(String::new, |_| {
        format!(" ({} otherwise unchanged)", who.user)
    });
    let mut lines = vec![format!(
        "Blocked {who}: it is refused and its requests to be trusted are ignored{user_clause}. .mesh access unblock session {destination} lifts it."
    )];
    if outcome.record_removed {
        lines.push("The trust you gave it is gone.".to_string());
    }
    out_text(&lines.join("\n"));
    Ok(())
}

/// Whether the identity was blocked; a repeat block without a note and a declined
/// confirmation change nothing. The person's names stay; only `access forget` erases them.
fn block_identity(
    store: &TrustStore,
    namer: &Namer,
    mesh: &dyn LiveMesh,
    target: UserTarget<'_>,
    confirm: impl FnOnce(&str, &str) -> Result<bool>,
    note: Option<String>,
    now: SystemTime,
) -> Result<bool> {
    let identity = target.identity;
    let words = UserWords::of(namer, identity);
    let UserWords {
        user,
        theirs,
        their,
        ..
    } = &words;
    // A note is the one thing a repeat block changes; without one there is nothing to ask.
    if note.is_none() && store.is_blocked_identity(identity) {
        out_text(&format!("{user} is already blocked."));
        out_text(NOTHING_CHANGED);
        return Ok(false);
    }
    let memory = store.remembered_envoy_threads(identity);
    let mut memory_clause = match &memory {
        Some(Ok(remembered)) if remembered.threads > 0 => format!(
            ", and the {} remembered of it {} forgotten.",
            plural(
                remembered.threads,
                "envoy conversation",
                "envoy conversations"
            ),
            if remembered.threads == 1 { "is" } else { "are" }
        ),
        Some(Err(err)) => format!(
            ". Its remembered envoy conversations could not be counted: {}; they are swept all the same.",
            redact_hashes(&err.to_string())
        ),
        _ => ".".to_string(),
    };
    if let Some(Ok(remembered)) = &memory
        && let Some(stores) = unreadable_memory_stores(remembered.unreadable_stores)
    {
        memory_clause.push_str(&format!(" {stores}."));
    }
    let disclosure = format!(
        "{}This blocks {user}: every session of {theirs}, now and later, is refused, {their} requests to be trusted are dropped without a word, and any trust you gave {} goes{memory_clause}",
        via_session_clause(namer, identity, target.via),
        if namer.is_you(identity) {
            "your sessions"
        } else {
            "them or their sessions"
        }
    );
    let disclosure = out_text_shown(&disclosure);
    if !confirm(
        &disclosure,
        &format!("Block {user} and every session of {theirs}, now and later?"),
    )? {
        out_text(NOTHING_CHANGED);
        return Ok(false);
    }
    let removed = store.block_identity(mesh, identity, note, now)?;
    let mut lines = vec![format!(
        "Blocked {user}: every session of {theirs} is refused. .mesh access unblock user {identity} lifts it."
    )];
    if !removed.is_empty() {
        lines.push(format!(
            "Took back the trust in {} of {theirs}:",
            plural(removed.len(), "session", "sessions")
        ));
        lines.extend(
            removed
                .iter()
                .map(|hash| format!("  {}  {hash}", namer.who(Some(identity), hash))),
        );
    }
    lines.extend(envoy_memory_sweep_line(
        identity,
        memory,
        store.remembered_envoy_threads(identity),
    ));
    out_text(&lines.join("\n"));
    Ok(true)
}

pub(super) fn unblock(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let classify = |reach, args| classify_block(reach, args, "unblock");
    let Some(arg) = access_arg(ctx, &UNBLOCK_PICK, rest, classify)? else {
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let mesh: &dyn LiveMesh = ctx.app.mesh.as_ref();
    let namer = trust_namer(ctx, &store);
    match arg {
        BlockArg::Destination { target, yes, .. } => {
            let destination = destination_hash(ctx, &target)?;
            let preview = store.undeny_destination(mesh, &destination, true)?;
            let who = session_who(ctx, &store, &destination);
            let disclosure = format!(
                "This lifts the block on {who}; afterwards {}",
                unblocked_standing(&namer, &destination, &preview)
            );
            let disclosure = out_text_shown(&disclosure);
            if !confirm_preview_or_flag(
                ctx.prompter.as_ref(),
                &disclosure,
                &format!("Unblock {who}?"),
                "--yes",
                yes,
            )? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            let outcome = store.undeny_destination(mesh, &destination, false)?;
            out_text(&format!(
                "Unblocked {who}; {}",
                unblocked_standing(&namer, &destination, &outcome)
            ));
        }
        BlockArg::Identity { target, yes, .. } => {
            let (identity, via) = user_target(ctx, &target)?;
            let user = namer.user(Some(&identity));
            store.unblock_identity(mesh, &identity, true)?;
            let disclosure = format!(
                "{}This lifts the block on {user}, so {} may ask to be trusted again; trust is not restored.",
                via_session_clause(&namer, &identity, via.as_deref()),
                UserWords::of(&namer, &identity).they
            );
            let disclosure = out_text_shown(&disclosure);
            if !confirm_preview_or_flag(
                ctx.prompter.as_ref(),
                &disclosure,
                &format!("Unblock {user}?"),
                "--yes",
                yes,
            )? {
                out_text(NOTHING_CHANGED);
                return Ok(());
            }
            store.unblock_identity(mesh, &identity, false)?;
            out_text(&format!(
                "Unblocked {user}; nothing is trusted: .mesh access trust user {identity} trusts every session of theirs, .mesh access trust session <who> one of them."
            ));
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
fn trust_store(ctx: &RequestContext) -> Result<Arc<TrustStore>> {
    ctx.app
        .mesh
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

impl Reach {
    fn word(self) -> &'static str {
        match self {
            Reach::User => "user",
            Reach::Session => "session",
        }
    }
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

const PICK_ONE_SESSION: &str = "One session";
const PICK_EVERY_SESSION: &str = "A user and every session of theirs";

/// How a `.mesh access` verb typed without its target asks for one: `only` is the one
/// reach the verb takes, and the two filters pick the sessions and the users it offers.
struct TargetPick {
    verb: &'static str,
    title: &'static str,
    only: Option<Reach>,
    sessions: fn(&SessionStanding) -> bool,
    users: fn(&UserStanding) -> bool,
}

const TRUST_PICK: TargetPick = TargetPick {
    verb: "trust",
    title: "Trust",
    only: None,
    sessions: |session| session.last_seen.is_some() && !session.trusted,
    users: |user| !user.trusted_all,
};

const REVOKE_PICK: TargetPick = TargetPick {
    verb: "revoke",
    title: "Revoke",
    only: None,
    sessions: |session| session.own_grant,
    users: |user| user.trusted_all,
};

const BLOCK_PICK: TargetPick = TargetPick {
    verb: "block",
    title: "Block",
    only: None,
    sessions: |session| session.last_seen.is_some() && !session.blocked,
    users: |user| !user.blocked,
};

const UNBLOCK_PICK: TargetPick = TargetPick {
    verb: "unblock",
    title: "Unblock",
    only: None,
    sessions: |session| session.blocked,
    users: |user| user.blocked,
};

const FORGET_PICK: TargetPick = TargetPick {
    verb: "forget",
    title: "Forget",
    only: Some(Reach::User),
    sessions: |_| false,
    users: |_| true,
};

/// The sessions `.mesh access ask` offers: seen, and neither they nor their user blocked,
/// which the request would be refused for.
fn askable(session: &SessionStanding) -> bool {
    session.last_seen.is_some() && !session.blocked && !session.user_blocked
}

/// The sessions `.mesh messaging send`, `.mesh files request` and `.mesh files fetch`
/// offer: seen, trusted, and neither they nor their user blocked, the ones the contact
/// gate lets those verbs reach.
pub(super) fn contactable(session: &SessionStanding) -> bool {
    session.last_seen.is_some() && session.trusted && !session.blocked && !session.user_blocked
}

/// The argument `rest` gives a `.mesh access` verb. With the target left off and a
/// terminal to ask on, the human picks the reach unless the line or the verb fixes it,
/// then the target, and the line is read again as `<reach> <hash>` ahead of the flags it
/// carried, so a trailing flag never takes the hash as its value. `None` once the usage
/// is printed or a picker is dismissed.
fn access_arg<T>(
    ctx: &RequestContext,
    pick: &TargetPick,
    rest: Option<&str>,
    classify: impl Fn(Option<Reach>, MutationArgs) -> Result<Option<T>>,
) -> Result<Option<T>> {
    let parse = |rest: &str| -> Result<Option<T>> {
        let (reach, tail) = split_reach(rest);
        classify(reach, parse_mutation_args(tail, "access", pick.verb)?)
    };
    let rest = rest.unwrap_or("");
    if let Some(arg) = parse(rest)? {
        return Ok(Some(arg));
    }
    if !can_ask() {
        MeshOutput.usage("access", pick.verb);
        return Ok(None);
    }
    let Some(runtime) = ctx.app.mesh.get() else {
        MeshOutput.usage("access", pick.verb);
        return Ok(None);
    };
    let session_memo = std::cell::OnceCell::new();
    let user_memo = std::cell::OnceCell::new();
    let choices_for = |reach| match reach {
        Reach::Session => session_memo
            .get_or_init(|| {
                session_choices(
                    &runtime.namer(),
                    &session_standings(&runtime),
                    pick.sessions,
                    SystemTime::now(),
                )
            })
            .clone(),
        Reach::User => user_memo
            .get_or_init(|| user_choices(&runtime.namer(), &user_standings(&runtime), pick.users))
            .clone(),
    };
    let (typed, tail) = split_reach(rest);
    let reach = match (typed, pick.only) {
        (Some(typed), Some(only)) if typed != only => {
            MeshOutput.usage("access", pick.verb);
            return Ok(None);
        }
        (Some(reach), _) | (None, Some(reach)) => reach,
        (None, None)
            if choices_for(Reach::Session).is_empty() && choices_for(Reach::User).is_empty() =>
        {
            MeshOutput.usage("access", pick.verb);
            return Ok(None);
        }
        (None, None) => match pick_reach(ctx, pick)? {
            Some(reach) => reach,
            None => return Ok(None),
        },
    };
    let question = format!("{} which {}?", pick.title, reach.word());
    let Some(hash) = pick_target(ctx, "access", pick.verb, &question, choices_for(reach))? else {
        return Ok(None);
    };
    parse(&format!("{} {hash} {tail}", reach.word()))
}

fn pick_reach(ctx: &RequestContext, pick: &TargetPick) -> Result<Option<Reach>> {
    let question = format!("{} whom?", pick.title);
    let choice = pick_one(
        ctx.prompter.as_ref(),
        Pick {
            group: "access",
            verb: pick.verb,
            question: &question,
            options: [PICK_ONE_SESSION, PICK_EVERY_SESSION]
                .map(str::to_string)
                .to_vec(),
            help: None,
        },
    )?;
    Ok(choice.map(|choice| {
        if choice == PICK_EVERY_SESSION {
            Reach::User
        } else {
            Reach::Session
        }
    }))
}

/// Asks which of `choices`, each a label and the full hash it stands for, a verb typed
/// without its target acts on, and returns the hash. With nothing to offer the usage is
/// printed instead; Esc is `None` as well.
pub(super) fn pick_target(
    ctx: &RequestContext,
    group: &str,
    verb: &str,
    question: &str,
    choices: Vec<(String, String)>,
) -> Result<Option<String>> {
    if choices.is_empty() {
        MeshOutput.usage(group, verb);
        return Ok(None);
    }
    let pick = Pick {
        group,
        verb,
        question,
        options: choices.iter().map(|(label, _)| label.clone()).collect(),
        help: None,
    };
    let Some(label) = pick_one(ctx.prompter.as_ref(), pick)? else {
        return Ok(None);
    };
    Ok(choices
        .into_iter()
        .find(|(offered, _)| *offered == label)
        .map(|(_, hash)| hash))
}

/// [`pick_target`] over the choices `choices` builds from the running node. With no
/// terminal to ask on or the mesh off the usage is printed and nothing is asked.
pub(super) fn pick_missing(
    ctx: &RequestContext,
    group: &str,
    verb: &str,
    question: &str,
    choices: impl FnOnce(&MeshRuntime) -> Vec<(String, String)>,
) -> Result<Option<String>> {
    if !can_ask() {
        MeshOutput.usage(group, verb);
        return Ok(None);
    }
    let Some(runtime) = ctx.app.mesh.get() else {
        MeshOutput.usage(group, verb);
        return Ok(None);
    };
    pick_target(ctx, group, verb, question, choices(&runtime))
}

/// The [`contactable`] sessions as [`session_choices`] offers them.
pub(super) fn contactable_choices(runtime: &MeshRuntime) -> Vec<(String, String)> {
    session_choices(
        &runtime.namer(),
        &session_standings(runtime),
        contactable,
        SystemTime::now(),
    )
}

/// What the human types for an argument still missing once the target is picked, trimmed;
/// `None` on Esc or an empty answer, which ends the verb quietly.
pub(super) fn typed_answer(
    ctx: &RequestContext,
    group: &str,
    verb: &str,
    question: &str,
) -> Result<Option<String>> {
    let typed = type_one(
        ctx.prompter.as_ref(),
        Typed {
            group,
            verb,
            question,
            help: None,
        },
    )?;
    Ok(typed
        .map(|typed| typed.trim().to_string())
        .filter(|typed| !typed.is_empty()))
}

/// A session a picker may offer, with what the trust list holds of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionStanding {
    pub(super) identity: Option<String>,
    pub(super) destination: String,
    /// When its peer row was last seen; `None` for a session only the trust list holds.
    pub(super) last_seen: Option<SystemTime>,
    /// Whether it may reach you, by its own grant or by its user's.
    pub(super) trusted: bool,
    /// Whether its own grant stands, the one `.mesh access revoke session` takes back.
    pub(super) own_grant: bool,
    pub(super) blocked: bool,
    pub(super) user_blocked: bool,
}

/// A user a picker may offer, with what the trust list holds of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct UserStanding {
    pub(super) identity: String,
    pub(super) trusted_all: bool,
    pub(super) blocked: bool,
}

/// Every session seen, then every one only the trust list holds.
pub(super) fn session_standings(runtime: &MeshRuntime) -> Vec<SessionStanding> {
    let store = runtime.trust();
    let records: Vec<TrustRecord> = store
        .records()
        .into_iter()
        .filter(|record| record.tier == Tier::Destination)
        .collect();
    let mut sessions: Vec<(Option<String>, String, Option<SystemTime>)> = runtime
        .listed_peers()
        .into_iter()
        .map(|peer| {
            (
                Some(peer.identity_hash),
                peer.destination_hash,
                Some(peer.last_seen),
            )
        })
        .collect();
    for record in &records {
        if !sessions
            .iter()
            .any(|(_, destination, _)| same_hash(destination, &record.hash))
        {
            sessions.push((record.identity.clone(), record.hash.clone(), None));
        }
    }
    sessions
        .into_iter()
        .map(|(identity, destination, last_seen)| {
            let user = identity.as_deref().unwrap_or_default();
            let record = records
                .iter()
                .find(|record| same_hash(&record.hash, &destination));
            SessionStanding {
                trusted: store.authorize(user, &destination).decision == Decision::Allow,
                own_grant: record.is_some_and(|record| !record.denied),
                blocked: record.is_some_and(|record| record.denied),
                user_blocked: store.is_blocked_identity(user),
                identity,
                destination,
                last_seen,
            }
        })
        .collect()
}

/// Every user known: by a session whose user is proven, a record of their own, or a block.
pub(super) fn user_standings(runtime: &MeshRuntime) -> Vec<UserStanding> {
    let store = runtime.trust();
    let mut identities: Vec<String> = runtime
        .known_sessions()
        .into_iter()
        .map(|(identity, _)| identity)
        .collect();
    identities.extend(
        store
            .records()
            .into_iter()
            .filter(|record| record.tier == Tier::Identity)
            .map(|record| record.hash),
    );
    identities.extend(store.blocked().into_iter().map(|record| record.hash));
    identities.sort_unstable();
    identities.dedup();
    standings_of(runtime, identities)
}

/// What the trust list holds of each of `identities`.
pub(super) fn standings_of(runtime: &MeshRuntime, identities: Vec<String>) -> Vec<UserStanding> {
    let store = runtime.trust();
    identities
        .into_iter()
        .map(|identity| UserStanding {
            trusted_all: grants_all(&store, &identity),
            blocked: store.is_blocked_identity(&identity),
            identity,
        })
        .collect()
}

/// The sessions of `sessions` that `offered` keeps, newest first, each labelled
/// `<user> / <session> (<short session address>)` with when it was seen, the address left
/// off when the session part already is it. Yours never.
pub(super) fn session_choices(
    namer: &Namer,
    sessions: &[SessionStanding],
    offered: impl Fn(&SessionStanding) -> bool,
    now: SystemTime,
) -> Vec<(String, String)> {
    let mut kept: Vec<&SessionStanding> = sessions
        .iter()
        .filter(|session| {
            let yours = session
                .identity
                .as_deref()
                .is_some_and(|identity| namer.is_you(identity))
                || namer.own_session(&session.destination).is_some();
            offered(session) && !yours
        })
        .collect();
    kept.sort_by_key(|session| std::cmp::Reverse(session.last_seen));
    distinct_labels(
        kept.into_iter()
            .map(|session| {
                let seen = session.last_seen.map_or_else(
                    || "not seen this run".to_string(),
                    |then| format!("seen {}", age_text(now, then)),
                );
                let who = namer.who(session.identity.as_deref(), &session.destination);
                let address = short(&session.destination);
                let label = if who.session.eq_ignore_ascii_case(address) {
                    format!("{who}, {seen}")
                } else {
                    format!("{who} ({address}), {seen}")
                };
                (label, session.destination.clone())
            })
            .collect(),
    )
}

/// The users of `users` that `offered` keeps, labelled `<user> (<short user ID>)` and in
/// label order. You never.
pub(super) fn user_choices(
    namer: &Namer,
    users: &[UserStanding],
    offered: impl Fn(&UserStanding) -> bool,
) -> Vec<(String, String)> {
    let mut choices: Vec<(String, String)> = users
        .iter()
        .filter(|user| offered(user) && !namer.is_you(&user.identity))
        .map(|user| {
            let label = format!(
                "{} ({})",
                namer.user(Some(&user.identity)),
                short(&user.identity)
            );
            (label, user.identity.clone())
        })
        .collect();
    choices.sort();
    distinct_labels(choices)
}

/// What `.mesh people info` offers: the sessions seen, newest first, then the users known.
pub(super) fn info_choices(
    namer: &Namer,
    sessions: &[SessionStanding],
    users: &[UserStanding],
    now: SystemTime,
) -> Vec<(String, String)> {
    let mut choices = session_choices(namer, sessions, |session| session.last_seen.is_some(), now);
    choices.extend(user_choices(namer, users, |_| true));
    choices
}

/// The picked label is the only way back to its hash, so a label two choices share gets
/// each one's full hash added.
fn distinct_labels(choices: Vec<(String, String)>) -> Vec<(String, String)> {
    let shared = |label: &str| {
        choices
            .iter()
            .filter(|(other, _)| other.as_str() == label)
            .count()
            > 1
    };
    let marked: Vec<bool> = choices.iter().map(|(label, _)| shared(label)).collect();
    choices
        .into_iter()
        .zip(marked)
        .map(|((label, hash), shared)| {
            if shared {
                (format!("{label} {hash}"), hash)
            } else {
                (label, hash)
            }
        })
        .collect()
}

/// The address of a user and, when it named one of their sessions instead, that
/// session's destination.
#[derive(Debug, Clone, Copy)]
struct UserTarget<'a> {
    identity: &'a str,
    via: Option<&'a str>,
}

/// The user `token` names after the `user` word: a user's name, `<user>/<session>`, or a
/// hash or prefix of a user; failing those, a session's address, which names that
/// session's user (returned with the session's destination so the confirmation can say
/// so). A whole hash is a user unless only a session is known by it.
fn user_target(ctx: &RequestContext, token: &str) -> Result<(String, Option<String>)> {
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
    match proven_identity_of_session(ctx, &destination) {
        Some(identity) => Ok((identity, Some(destination))),
        None => as_user.map(|identity| (identity, None)),
    }
}

/// The proven identity of the session at `destination`, the only kind a user-wide verb
/// may act on: a peer row the destination re-derives from, the trust record it is bound
/// to, or one of the sessions `<user>/<session>` picks from.
fn proven_identity_of_session(ctx: &RequestContext, destination: &str) -> Option<String> {
    let runtime = ctx.app.mesh.get()?;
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
fn named_identity_of_session(ctx: &RequestContext, destination: &str) -> Option<String> {
    let runtime = ctx.app.mesh.get()?;
    proven_identity_of_session(ctx, destination)
        .or_else(|| {
            ctx.app
                .mesh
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
fn via_session_clause(namer: &Namer, identity: &str, via: Option<&str>) -> String {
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
pub(super) fn session_who(ctx: &RequestContext, store: &TrustStore, destination: &str) -> Who {
    trust_namer(ctx, store).who(
        named_identity_of_session(ctx, destination).as_deref(),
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
            bail!(
                "`.mesh access revoke --stale` takes `--confirm prune-<N>` from a dry run, not `--yes`."
            );
        }
        if let Some(target) = args.positional.first() {
            return Err(unexpected(target, "access", "revoke"));
        }
        if let Some(reach) = reach {
            return Err(unexpected(reach.word(), "access", "revoke"));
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

/// The `user` form of `access revoke` and `access forget`: a dry run until
/// `--confirm <verb>-<user-short>` comes back, never `--yes`.
fn confirmed_user_arg(
    yes: bool,
    dry_run: bool,
    confirm: Option<String>,
    verb: &str,
) -> Result<Option<String>> {
    if yes {
        bail!(
            "`.mesh access {verb} user` takes `--confirm {verb}-<user-short>` from a dry run, not `--yes`."
        );
    }
    if dry_run && confirm.is_some() {
        return Err(unexpected("--dry-run", "access", verb));
    }
    Ok(confirm)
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
