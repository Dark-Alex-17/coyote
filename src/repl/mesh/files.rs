use super::*;
use crate::mesh::access::ACCESS_REASON_MAX_CHARS;

use crate::config::AppState;
use crate::utils::create_abort_signal;

pub(super) const FETCH_REFUSAL_TAIL: &str = "Nothing is fetched from a session you do not trust.";
pub(super) const LIST_REFUSAL_TAIL: &str = "No listing is asked of a session you do not trust.";
/// Above this many matching files a share pattern is confirmed before it is written.
pub(super) const BROAD_MATCH_LIMIT: usize = 100;
/// The longest one-off grant `.mesh files grant --for` writes; anything longer is a standing
/// allow rule, which `.mesh files list` lists and `.mesh files unshare` takes back.
pub(crate) const GRANT_FOR_MAX: Duration = Duration::from_secs(30 * 24 * 60 * 60);

/// The rule a request to a session you do not trust is refused by, naming the command
/// that trusts it. A blocked user outranks a trust record for their session, so they have
/// to be unblocked first.
pub(super) fn request_refusal_tail(destination: &str, blocked_identity: Option<&str>) -> String {
    match blocked_identity {
        Some(identity) => format!(
            "Nothing is asked of a session you do not trust; `.mesh access unblock user {identity}` and then `.mesh access trust session {destination}` trust it."
        ),
        None => format!(
            "Nothing is asked of a session you do not trust; `.mesh access trust session {destination}` trusts it."
        ),
    }
}

/// `.mesh files request <destination> <path>... [--reason "text"] [--yes]`: asks a trusted
/// peer's human for files it does not share yet. The request is held to the rules the
/// peer would refuse it by before the prompt, so a refusal never follows a yes.
pub(super) async fn request(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let rest = rest.unwrap_or("");
    let args = match parse_request_args(rest)? {
        Some(args) => args,
        None if has_positional(rest, &["--reason"]) => {
            MeshOutput.usage("files", "request");
            return Ok(());
        }
        None => match picked_request(ctx, rest)? {
            Some(args) => args,
            None => return Ok(()),
        },
    };
    let yes = args.yes;
    let args = FilesRequestArgs {
        destination: destination_hash(ctx, &args.destination)?,
        paths: args.paths,
        reason: args.reason,
    };
    let Some(pending) = request_confirm(&ctx.app, abort_signal, &args).await? else {
        return Ok(());
    };
    let question = pending.confirm.text().plain();
    if !confirm_or_flag(ctx.prompter.as_ref(), &question, "--yes", yes)? {
        MeshOutput.say("Nothing was sent.");
        return Ok(());
    }
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    warn_then_say_outcome(request_core(&cx, pending, Consent::Yes).await?);
    Ok(())
}

/// The access request a `.mesh files request` sends, its session already resolved.
pub(crate) struct FilesRequestArgs {
    pub(crate) destination: String,
    pub(crate) paths: Vec<String>,
    pub(crate) reason: Option<String>,
}

/// An access request that passed the contact gate and the peer's rules, waiting on the
/// human's answer to `confirm`.
pub(crate) struct PendingRequest {
    pub(crate) confirm: Confirm,
    contact: RequestContact,
    valid: ValidAccess,
    reason: String,
}

/// Runs the checks `.mesh files request` makes before its question, printing their
/// progress, and returns the question with what passed them. `None` when Ctrl-C ended
/// the announce wait, which has been said.
pub(crate) async fn request_confirm(
    app: &AppState,
    abort_signal: &AbortSignal,
    args: &FilesRequestArgs,
) -> Result<Option<PendingRequest>> {
    let Some(contact) = request_contact(app, &args.destination, abort_signal).await? else {
        return Ok(None);
    };
    let valid = valid_request(args)?;
    let who = session_who(app, &contact.runtime.trust(), &args.destination);
    Ok(Some(PendingRequest {
        confirm: Confirm::YesNo(NoticeText::default().peer(request_question(&who, &valid))),
        contact,
        valid,
        reason: args.reason.clone().unwrap_or_default(),
    }))
}

/// Sends the access request the human said yes to.
pub(crate) async fn request_core(
    cx: &CoreCx<'_>,
    pending: PendingRequest,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let PendingRequest {
        contact,
        valid,
        reason,
        ..
    } = pending;
    send_request(
        cx.app,
        cx.abort,
        &contact.runtime,
        contact.trusted,
        contact.asked,
        &valid,
        &reason,
    )
    .await
}

/// The session an access request goes to, judged by the contact gate.
struct RequestContact {
    runtime: Arc<MeshRuntime>,
    trusted: TrustedContact,
    asked: bool,
}

/// The pre-flight of `.mesh files request`: the session asked of the mesh when unheard,
/// then held to the contact gate. `None` when Ctrl-C ended the wait, which has been said.
async fn request_contact(
    app: &AppState,
    destination: &str,
    abort_signal: &AbortSignal,
) -> Result<Option<RequestContact>> {
    let runtime = live_runtime(app)?;
    let Some(contact) = heard_or_asked(
        &runtime,
        destination,
        &request_refusal_tail(destination, None),
        abort_signal,
    )
    .await?
    else {
        return Ok(None);
    };
    // The unblock is named only for a row this command did not have to ask for: one it
    // asked for may not be the identity the user had in mind.
    let trusted = trusted_or_refused(&runtime, destination, &contact, |verdict| {
        let blocked = !contact.asked && verdict.rule == Rule::IdentityBlocked;
        request_refusal_tail(
            destination,
            blocked.then_some(contact.peer.identity_hash.as_str()),
        )
    })?;
    Ok(Some(RequestContact {
        runtime,
        trusted,
        asked: contact.asked,
    }))
}

fn valid_request(args: &FilesRequestArgs) -> Result<ValidAccess> {
    let reason = args.reason.as_deref().unwrap_or("");
    // The id is only for the check; the send mints its own.
    let id = uuid::Uuid::new_v4().simple().to_string();
    match validate_access(&id, args.paths.clone(), reason) {
        Ok(valid) => Ok(valid),
        Err("a path is not a wire path") => bail!(REQUEST_NOT_A_WIRE_PATH),
        Err(rule) => bail!(AccessError::Invalid(rule).to_string()),
    }
}

fn request_question(who: &Who, valid: &ValidAccess) -> String {
    format!(
        "Ask {who} for {} path(s): {}?",
        valid.paths.len(),
        valid.paths.join(", ")
    )
}

/// `.mesh files request` typed with no session: the session is picked and the paths are
/// typed, split as the line splits them, and the line is read again with both in front.
fn picked_request(ctx: &RequestContext, rest: &str) -> Result<Option<RequestArgs>> {
    let Some(target) = pick_missing(
        ctx,
        "files",
        "request",
        "Ask which session for files?",
        contactable_choices,
    )?
    else {
        return Ok(None);
    };
    let Some(paths) = typed_answer(
        ctx,
        "files",
        "request",
        "Paths to ask for (separated by spaces):",
    )?
    else {
        return Ok(None);
    };
    parse_request_args(&format!("{target} {paths} {rest}"))
}

pub(crate) const REQUEST_NOT_A_WIRE_PATH: &str = "The access request was not sent: a path is not a wire path. Spell each path relative to that session's share root, /-separated, as mesh__list shows it or that session's own .mesh files list --effective --all prints it.";

/// Links to the peer `trusted` names and sends the access request on that verdict of the
/// contact gate, printing its progress; returns the outcome. `asked` says the command
/// just asked the mesh for the unheard peer, which makes the link a first contact.
async fn send_request(
    app: &AppState,
    abort_signal: &AbortSignal,
    runtime: &MeshRuntime,
    trusted: TrustedContact,
    asked: bool,
    valid: &ValidAccess,
    reason: &str,
) -> Result<CoreOutcome> {
    // Owned, since `trusted` goes to the task that sends the request.
    let destination = trusted.destination().to_string();
    let destination = destination.as_str();
    // The route is handed to `request_access`, so the destination is resolved (and its
    // path asked for) once.
    let route = match route_to(runtime, destination, asked, abort_signal).await {
        Ok(route) => route,
        Err(Unrouted::NoAnswer) => {
            let text = format!(
                "{}{} {REQUEST_UNREACHABLE_TAIL}",
                unreachable_head(destination),
                left_mesh_hint(runtime.peer_row(destination).as_ref(), SystemTime::now())
            );
            let who = runtime.who_at(destination).to_string();
            return Err(session_led_or_plain(text, &who, destination));
        }
        Err(Unrouted::Interrupted) => {
            return Ok(text_outcome(NoticeText::from(
                "Request interrupted; nothing was sent.",
            )));
        }
    };
    let d8 = short(destination);
    let who = session_who(app, &runtime.trust(), destination).to_string();
    MeshOutput.say(
        NoticeText::default()
            .frame(ASKING_LEAD)
            .peer(who.as_str())
            .frame(format!(
                "{REQUEST_PROGRESS_FOR}{}{REQUEST_PROGRESS_TAIL}",
                valid.paths.len()
            )),
    );
    result_follows();
    // The send runs as its own task so a late interrupt ends only the wait: the request
    // may already be with the peer, and the task still settles an inline answer (a grant
    // remembered, a refusal's correlation and claim dropped) or leaves the correlation
    // open for a decision that comes later.
    let mesh = Arc::clone(&app.mesh);
    let (to, paths, why) = (
        destination.to_string(),
        valid.paths.clone(),
        reason.to_string(),
    );
    // The request runs on its own task, which does not inherit the command's progress
    // or output sink, so it is given both.
    let output = OUTPUT.try_with(Arc::clone).ok();
    let progress = progress_sink_of_caller();
    let mut handle = tokio::spawn(with_output_of_caller(
        output,
        crate::mesh::with_progress(progress, async move {
            mesh.request_access(&to, &paths, &why, Some((trusted, route)), SentBy::Human)
                .await
        }),
    ));
    let joined = tokio::select! {
        joined = &mut handle => joined,
        _ = wait_user_interrupt(Some(abort_signal)) => {
            return Ok(text_outcome(NoticeText::from(format!(
                "Request interrupted; it may still reach {d8}. If it does, the decision arrives as an idle line; .mesh messaging inbox lists it."
            ))));
        }
    };
    let Ok(outcome) = joined else {
        bail!(
            "The access request to {d8} stopped before it could finish; nothing more is known about it. `.mesh files requests` and `.mesh messaging inbox` show what reached you; try `.mesh files request` again."
        );
    };
    match outcome {
        Ok(outcome) => Ok(path_outcome(request_outcome_line(
            &outcome,
            destination,
            &who,
            &valid.paths,
            live_prefix(),
        ))),
        Err(err) => Err(quoted_access_failure(
            err,
            destination,
            &runtime.who_at(destination).to_string(),
        )),
    }
}

pub(crate) const REQUEST_PROGRESS_FOR: &str = " for ";
pub(crate) const REQUEST_PROGRESS_TAIL: &str = " path(s); Ctrl-C cancels...";
pub(crate) const REQUEST_UNREACHABLE_TAIL: &str =
    "Try again in a minute; nothing was sent. `.mesh people list` shows when it was last heard.";

/// The line `.mesh files request` ends with, led by `who`, the session's `<user> /
/// <session>` label. A grant names a path and `who` is peer text, so the line is printed
/// byte for byte and its hints are rendered in `prefix` here.
fn request_outcome_line(
    outcome: &AccessRequestOutcome,
    destination: &str,
    who: &str,
    paths: &[String],
    prefix: CommandPrefix,
) -> String {
    let id8 = short(&outcome.id);
    let d8 = short(destination);
    let decision_arrives = prefix
        .render_hints("(the decision arrives as an idle line; .mesh messaging inbox lists it)");
    match &outcome.status {
        AccessOutcome::Pending => match (outcome.via, outcome.departed) {
            (PeerVia::Direct, _) => format!("request {id8} to {who}: pending {decision_arrives}"),
            (PeerVia::StoreAndForward, Some(departed)) => format!(
                "request {id8} to {who}: pending; {} {decision_arrives}",
                held_sentence(d8, departed, SystemTime::now())
            ),
            (PeerVia::StoreAndForward, None) => format!(
                "request {id8} to {who}: pending; no answer over the connection, so a mailbox server holds it until {d8} fetches it {decision_arrives}"
            ),
        },
        AccessOutcome::Granted { expires } => {
            let until = match grant_expires_at(*expires) {
                Some(at) => format!("granted until {}", rfc3339_utc(at)),
                None => "granted, until a time you cannot read".to_string(),
            };
            let fetch = prefix.render_hints(".mesh files fetch");
            let first = paths.first().map_or("", String::as_str);
            let others = match paths.len() {
                0 | 1 => String::new(),
                n => format!(", then the same for the other {} path(s).", n - 1),
            };
            format!("request {id8} to {who}: {until}: {fetch} {d8} {first}{others}")
        }
        AccessOutcome::Refused(AccessRefusal::Duplicate) => format!(
            "request {id8} to {who}: refused: this request is already waiting with {d8}; wait for its decision (it arrives as an idle line)."
        ),
        AccessOutcome::Refused(AccessRefusal::TooManyPending) => format!(
            "request {id8} to {who}: refused: {d8} holds as many of your requests as it allows; wait for a decision on one, then ask again."
        ),
    }
}

/// `.mesh files fetch <destination> <path> [--if-sha256 <hex>]`: pulls one file a trusted peer
/// shares into the staging inbox and says where it landed. The bytes are never printed.
pub(super) async fn fetch(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let rest = rest.unwrap_or("");
    let args = match parse_fetch_args(rest)? {
        Some(args) => args,
        None if has_positional(rest, &["--if-sha256"]) => {
            MeshOutput.usage("files", "fetch");
            return Ok(());
        }
        None => match picked_fetch(ctx, rest)? {
            Some(args) => args,
            None => return Ok(()),
        },
    };
    let destination = destination_hash(ctx, &args.destination)?;
    let args = FilesFetchArgs {
        session: typed_session(&args.destination, &destination),
        destination,
        path: args.path,
        if_sha256: args.if_sha256,
    };
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    warn_then_say_outcome_lines(fetch_core(&cx, args, Consent::Yes).await?);
    Ok(())
}

/// The file a `.mesh files fetch` pulls: the session's full hash, the session as the
/// retry names it, and the path with an optional sha256 the copy held already has.
pub(crate) struct FilesFetchArgs {
    pub(crate) destination: String,
    pub(crate) session: String,
    pub(crate) path: String,
    pub(crate) if_sha256: Option<[u8; 32]>,
}

/// Fetches one file into the staging inbox, printing the progress lines on the way.
pub(crate) async fn fetch_core(
    cx: &CoreCx<'_>,
    args: FilesFetchArgs,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let FilesFetchArgs {
        destination,
        session,
        path,
        if_sha256,
    } = args;
    let abort_signal = cx.abort;
    let runtime = live_runtime(cx.app)?;
    let Some(Contact {
        peer: record,
        asked,
    }) = peer_for_contact(&runtime, &destination, FETCH_REFUSAL_TAIL, abort_signal).await?
    else {
        return Ok(nothing_more());
    };
    let shown = shown_pattern(&path);
    let peer = short(&destination);
    let who = runtime.who_at(&destination).to_string();
    let named = with_hash(&who, &destination);
    if let Some(reason) = spent_attachment(
        runtime.memory(),
        &destination,
        &record.identity_hash,
        &path,
        SystemTime::now(),
    ) {
        return Err(QuotingError::wrap(
            not_shared_refusal(&named, peer, &shown, &path, &reason).then(
                NoticeText::from_template(
                    FETCH_ANSWERED_LOCALLY_TEMPLATE,
                    &[],
                    &[("peer", &named)],
                ),
            ),
        ));
    }
    let mut refused = false;
    let fetched: Result<CoreOutcome> = async {
        let route = match route_to(&runtime, &destination, asked, abort_signal).await {
            Ok(route) => route,
            Err(Unrouted::NoAnswer) => {
                let text = format!(
                    "{}{} {FETCH_UNREACHABLE_TAIL}",
                    unreachable_head(&destination),
                    left_mesh_hint(Some(&record), SystemTime::now())
                );
                let lead = format!("Session {destination}");
                let refusal = session_led(&text, &lead, "", &who, &destination);
                return Err(refusal.unwrap_or_else(|| anyhow!(text)));
            }
            Err(Unrouted::Interrupted) => {
                return Ok(path_outcome(format!(
                    "Fetch of `{shown}` interrupted; nothing was staged."
                )));
            }
        };
        out_path_text(&format!(
            "{FETCH_PROGRESS_LEAD}{shown}{FETCH_PROGRESS_FROM}{named}{FETCH_PROGRESS_WAIT}{}{FETCH_PROGRESS_TAIL}",
            FILE_FETCH_REQUEST_TIMEOUT.as_secs()
        ));
        result_follows();
        let outcome = tokio::select! {
            outcome = runtime.fetch_file(route, &path, if_sha256) => outcome,
            _ = wait_user_interrupt(Some(abort_signal)) => {
                return Ok(path_outcome(format!("Fetch of `{shown}` interrupted; nothing was staged.")));
            }
        };
        let text = match outcome {
            Ok(Fetched::Staged {
                path: staged,
                size,
                sha256,
            }) => staged_text(&shown, &named, size, &sha256, &staged),
            Ok(Fetched::NotModified { .. }) => NoticeText::default().peer(format!(
                "That session's copy of `{shown}` still has the sha256 you hold; nothing was fetched."
            )),
            Ok(Fetched::NotShared) => {
                let reason = not_shared_reason(
                    runtime.memory(),
                    &destination,
                    &record.identity_hash,
                    &path,
                    SystemTime::now(),
                );
                return Err(QuotingError::wrap(not_shared_refusal(
                    &named, peer, &shown, &path, &reason,
                )));
            }
            Ok(Fetched::InvalidPath { rule }) => {
                return Err(invalid_path_refusal(peer, &shown, &rule));
            }
            Ok(Fetched::TooLarge { limit }) => {
                return Err(too_large_refusal(&named, &shown, limit));
            }
            Err(FileShareError::NotServed) => {
                return Err(QuotingError::wrap(not_shared_sentence(
                    &named,
                    peer,
                    &shown,
                    &path,
                    &NotSharedReason::PeerWithoutFetch,
                )));
            }
            // A reply this Coyote could not read is a fragment that names the fault and
            // nothing else; the other arms already carry a whole sentence of their own.
            Err(
                err @ (FileShareError::Malformed(_)
                | FileShareError::Oversize { .. }
                | FileShareError::Corrupt
                | FileShareError::UnknownStatus),
            ) => {
                return Err(undelivered_refusal(&named, peer, &shown, &path, &err));
            }
            Err(FileShareError::Transport(RequestError::LinkDropped)) => {
                return Err(fetch_link_dropped_failure(&named, &session, &shown, &path));
            }
            Err(err) => {
                refused = matches!(
                    &err,
                    FileShareError::Declined(decline)
                        if decline.kind() == crate::mesh::decline::DeclineKind::Refused
                );
                return Err(quoted_fetch_failure(err, &who));
            }
        };
        Ok(text_outcome(text))
    }
    .await;
    // A failure leaves as an `Err` with no outcome to carry the warning, so it prints here.
    // An answer clears the row; a refusal does not, so it still finds one and says the
    // session turns down what you send.
    let tail = if refused {
        crate::mesh::doctor::reply_code_refused_tail()
    } else {
        crate::mesh::doctor::reply_code_waiting_tail()
    };
    if fetched.is_err()
        && let Some(warning) = reply_code_waiting_warning(&runtime, &destination, &who, tail)
    {
        MeshOutput.warn(warning);
    }
    fetched
}

/// `.mesh files fetch` typed with no session: the session is picked and the path typed,
/// and the line is read again with both in front. The path stays one token as typed.
fn picked_fetch(ctx: &RequestContext, rest: &str) -> Result<Option<FetchArgs>> {
    let Some(target) = pick_missing(
        ctx,
        "files",
        "fetch",
        "Fetch from which session?",
        contactable_choices,
    )?
    else {
        return Ok(None);
    };
    let Some(path) = typed_answer(ctx, "files", "fetch", "Path to fetch:")? else {
        return Ok(None);
    };
    let mut tokens = vec![target, path];
    tokens.extend(split_tokens(rest));
    parse_fetch_tokens(tokens)
}

pub(crate) const FETCH_PROGRESS_LEAD: &str = "Fetching `";
pub(crate) const FETCH_PROGRESS_FROM: &str = "` from ";
pub(crate) const FETCH_PROGRESS_WAIT: &str = " over the mesh (up to ";
pub(crate) const FETCH_PROGRESS_TAIL: &str = " s)...";
/// Follows `unreachable_head` and the left-the-mesh hint when `.mesh files fetch` finds no
/// route.
pub(crate) const FETCH_UNREACHABLE_TAIL: &str = "A fetch runs live or not at all, so nothing was queued; try again in a minute. `.mesh people list` shows when it was last heard.";
/// Follows the not-shared refusal of a spent attachment `.mesh files fetch` answers
/// without asking the session.
pub(crate) const FETCH_ANSWERED_LOCALLY_TEMPLATE: &str = " This was answered from your own records without asking {peer}; if {peer} now shares it some other way, a mesh__list call from the model that lists the path (following its cursor if needed) lets the next fetch ask {peer}.";

/// The two lines a staged fetch ends with: the first carries a path and is printed byte
/// for byte, the second is this node's own and follows the prefix.
fn staged_text(shown: &str, named: &str, size: u64, sha256: &[u8], staged: &Path) -> NoticeText {
    NoticeText::default()
        .peer(format!(
            "Staged `{shown}` from {named}: {size} bytes, sha256 {}, at {}.",
            hex_lower(sha256),
            staged.display()
        ))
        .frame("\n")
        .frame("The file is that session's; move it into the tree yourself if you want it there.")
}

/// The fetched path is quoted as it stands in each fetch refusal, since a `.vault` is a
/// file name there and not a command.
fn invalid_path_refusal(peer: &str, shown: &str, rule: &str) -> anyhow::Error {
    QuotingError::wrap(NoticeText::from_template(
        "`{shown}` is not a path the mesh carries (rule `{rule}`); pass the path exactly as `.mesh files list {peer}` or mesh__list shows it.",
        &[("rule", rule), ("peer", peer)],
        &[("shown", shown)],
    ))
}

/// `session` is the session as the user typed it, for the retry.
pub(super) fn fetch_link_dropped_failure(
    named: &str,
    session: &str,
    shown: &str,
    path: &str,
) -> anyhow::Error {
    link_dropped_failure(
        NoticeText::from("The transfer of `")
            .peer(shown)
            .frame("` from"),
        named,
        NoticeText::from(format!(".mesh files fetch {session} ")).peer(path),
    )
}

fn too_large_refusal(named: &str, shown: &str, limit: u64) -> anyhow::Error {
    QuotingError::wrap(NoticeText::from_template(
        TOO_LARGE_REFUSAL_TEMPLATE,
        &[("limit", &limit.to_string())],
        &[("named", named), ("shown", shown)],
    ))
}

pub(crate) const TOO_LARGE_REFUSAL_TEMPLATE: &str = "{named} serves files of at most {limit} bytes and `{shown}` is larger. Ask the user of {named} for a smaller copy, or for the file another way.";

/// `named` is the session's `<user> / <session> (<dest8>)` name, quoted as peer text;
/// the command names it by `peer`, its short hash.
fn undelivered_refusal(
    named: &str,
    peer: &str,
    shown: &str,
    path: &str,
    err: &FileShareError,
) -> anyhow::Error {
    QuotingError::wrap(NoticeText::from_template(
        "{named} did not deliver `{shown}`: {err}. Try `.mesh files fetch {peer} {path}` again; if it repeats, that session may run a different Coyote.",
        &[("peer", peer), ("err", &err.to_string())],
        &[("named", named), ("shown", shown), ("path", path)],
    ))
}

/// The refusal for a path the peer did not serve, read against what this node knows,
/// with the gone-copy tail when an already fetched copy has since been removed.
fn not_shared_refusal(
    peer: &str,
    dest8: &str,
    shown: &str,
    path: &str,
    reason: &NotSharedReason,
) -> NoticeText {
    let sentence = not_shared_sentence(peer, dest8, shown, path, reason);
    if let NotSharedReason::AlreadyFetched { staged, .. } = reason
        && !staged.is_file()
    {
        return sentence.frame(GONE_COPY_TAIL);
    }
    sentence
}

/// `.mesh files allow <pattern>`: an allow rule for every trusted session or for one. `--force`
/// adds the override that lifts the built-in deny for one exact file, which only the
/// global file may carry.
pub(super) fn allow(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("files", "allow");
        return Ok(());
    };
    let args = parse_mutation_args(rest, "files", "allow")?;
    let Some(args) = classify_share(args, "allow")? else {
        MeshOutput.usage("files", "allow");
        return Ok(());
    };
    let ShareArgs {
        pattern,
        scope,
        yes,
        dry_run,
        peer,
        force,
    } = args;
    let peer = match peer {
        Some(peer) => {
            // The pattern is judged before the peer is resolved, so a bad pattern is
            // refused as such whatever peer was typed.
            allow_pattern_checks(&ctx.app, &pattern, force, true)?;
            Some(peer_hash(ctx, &peer)?)
        }
        None => None,
    };
    let args = FilesAllowArgs {
        pattern,
        scope,
        peer,
        force,
    };
    let preview = allow_confirm(&ctx.app, &args)?;
    if !shown_and_agreed(ctx, &preview, dry_run, yes)? {
        return Ok(());
    }
    let args = FilesAllowArgs {
        scope: preview.scope,
        ..args
    };
    warn_then_say_outcome_lines(allow_apply(
        &ctx.app,
        args,
        preview.confirm.consent_for(None),
    )?);
    Ok(())
}

/// The allow rule `.mesh files allow` writes; `peer` is a resolved user or session hash.
pub(crate) struct FilesAllowArgs {
    pub(crate) pattern: String,
    pub(crate) scope: WriteScope,
    pub(crate) peer: Option<String>,
    pub(crate) force: bool,
}

/// The preview `.mesh files allow` shows and the question it asks before a broad allow.
pub(crate) fn allow_confirm(app: &AppState, args: &FilesAllowArgs) -> Result<SharePreview> {
    let plan = allow_plan(app, args)?;
    Ok(SharePreview::new(
        &plan.matches,
        plan.held.then(|| plan.already()),
        plan.intent(false),
        plan.intent(true),
        plan.question(),
        plan.token,
        plan.target.write_scope(),
    ))
}

/// Writes the allow rule when `consent` carries the token of the share files as they
/// are now; a stale or missing token writes nothing.
pub(crate) async fn allow_core(
    cx: &CoreCx<'_>,
    args: FilesAllowArgs,
    consent: Consent,
) -> Result<CoreOutcome> {
    allow_apply(cx.app, args, consent)
}

fn allow_apply(app: &AppState, args: FilesAllowArgs, consent: Consent) -> Result<CoreOutcome> {
    let mut plan = allow_plan(app, &args)?;
    refuse_stale_preview(&consent, &plan.token, "allow")?;
    if plan.held {
        return Ok(path_outcome(plan.already()));
    }
    let FilesAllowArgs {
        pattern,
        peer,
        force,
        ..
    } = args;
    let scope = plan.target.write_scope();
    let mut changed = plan
        .set
        .apply(
            Mutation::Allow {
                pattern: pattern.clone(),
                peer,
            },
            scope,
        )
        .map_err(quoted_share_write)?
        .changed;
    if force {
        changed |= plan
            .set
            .apply(
                Mutation::Override {
                    path: pattern.clone(),
                },
                scope,
            )
            .map_err(quoted_share_write)?
            .changed;
    }
    if !changed {
        return Ok(path_outcome(plan.already()));
    }
    let audience = &plan.audience;
    let mut text = NoticeText::default().peer(format!(
        "Allowed `{pattern}` for {audience}; written to {}.",
        plan.target.written_to()
    ));
    if force {
        text = text.frame("\n").peer(format!(
            "The built-in deny for `{pattern}` is lifted by an override in the same file."
        ));
    }
    Ok(text_outcome(text))
}

/// The pattern checks `.mesh files allow` makes before it touches the node or resolves a
/// peer. `scoped` says a `--peer` was given.
fn allow_pattern_checks(app: &AppState, pattern: &str, force: bool, scoped: bool) -> Result<()> {
    if force && scoped {
        bail!(
            "`--force` lifts the built-in deny for every user or session whose allow names `{pattern}`, so it cannot be scoped with `--peer`; drop `--peer` (every trusted session with a matching allow will see the file)."
        );
    }
    if let Some(destination) = canonical_hash(pattern) {
        bail!(
            "`.mesh files allow` takes a file pattern, not a session; to trust the session {} run `.mesh access trust session {destination}`, or scope a share to it with `--peer {destination}`.",
            short(&destination)
        );
    }
    refuse_protected_directory_pattern(app, pattern, "allow")?;
    refuse_directory_pattern(pattern, "share what is under it with")?;
    validate_pattern(pattern)?;
    Ok(())
}

/// What `.mesh files allow` would write and where, with the token naming that state.
struct AllowPlan {
    set: ShareSet,
    target: ShareTarget,
    matches: Breadth,
    pattern: String,
    audience: String,
    force: bool,
    held: bool,
    token: String,
}

impl AllowPlan {
    fn already(&self) -> String {
        let (pattern, audience) = (&self.pattern, &self.audience);
        format!(
            "`{pattern}` is already allowed for {audience} in {}; nothing was changed.",
            self.target.path.display()
        )
    }

    fn intent(&self, dry_run: bool) -> String {
        let (pattern, audience) = (&self.pattern, &self.audience);
        let lift = if self.force {
            ", and an override lifting the built-in deny for it"
        } else {
            ""
        };
        format!(
            "{} write to {}: allow `{pattern}` for {audience}{lift}.",
            intent_verb(dry_run),
            self.target.written_to()
        )
    }

    /// The question a broad allow is confirmed with; `None` for a narrow one.
    fn question(&self) -> Option<String> {
        let (pattern, audience) = (&self.pattern, &self.audience);
        self.matches.broad.then(|| {
            format!(
                "Share {} files matching `{pattern}` with {audience}?",
                self.matches.words
            )
        })
    }
}

/// The token covers what the rule is (pattern, peer, force) and the layer and file it
/// lands in with whether that layer holds it already, as the deny token does.
fn allow_plan(app: &AppState, args: &FilesAllowArgs) -> Result<AllowPlan> {
    let FilesAllowArgs {
        pattern,
        scope,
        peer,
        force,
    } = args;
    let force = *force;
    allow_pattern_checks(app, pattern, force, peer.is_some())?;
    if force {
        validate_override(pattern)?;
    }
    let (root, set, case_insensitive) = writable_share_set(app)?;
    if let Some(head) = set.protected_head(pattern) {
        bail!(never_shared_sentence(pattern, &head, "allow"));
    }
    refuse_link_in_pattern(
        &root,
        &set,
        pattern,
        case_insensitive,
        "allow",
        "share what is under it with",
    )?;
    refuse_existing_directory(&root, pattern, "share what is under it with")?;
    let target = ShareTarget::of(&set, *scope);
    refuse_symlink(&target.path)?;
    if force {
        if target.layer == Layer::Workspace {
            bail!(
                "Overrides are honoured from the global share file only, so `--force` cannot be written to {}; pass `--global`.",
                set.locations().workspace.display()
            );
        }
        match set.builtin_denies(pattern, case_insensitive)? {
            Some(BuiltinHit::ByText) => {}
            Some(BuiltinHit::ByResolution { resolved }) => {
                let resolved = shown_pattern(&resolved);
                bail!(
                    "`{pattern}` resolves to `{resolved}`, which the built-in deny names; `.mesh files allow {resolved} --force --global` lifts that file."
                )
            }
            Some(BuiltinHit::LinkNamedLikeASecret { resolved }) => {
                let resolved = shown_pattern(&resolved);
                bail!(
                    "`{pattern}` is a symlink to `{resolved}`, which the built-in deny does not name, so there is nothing to lift; `.mesh files allow {resolved}` shares that file."
                )
            }
            Some(BuiltinHit::UnresolvableLink) => {
                bail!(dead_link_sentence(&root.join(pattern), pattern))
            }
            None => bail!(
                "`{pattern}` is not under the built-in deny, so there is nothing for `--force` to lift; drop `--force`."
            ),
        }
    } else if !pattern.contains(GLOB_METACHARACTERS) {
        match set.builtin_denies(pattern, case_insensitive)? {
            Some(BuiltinHit::ByText) => bail!(
                "`{pattern}` is under the built-in deny, so an allow alone would share nothing; `.mesh files allow {pattern} --force --global` lifts it for this one file."
            ),
            Some(BuiltinHit::ByResolution { resolved }) => {
                let resolved = shown_pattern(&resolved);
                bail!(
                    "`{pattern}` resolves to `{resolved}`, which the built-in deny names, so an allow alone would share nothing; `.mesh files allow {resolved} --force --global` lifts that file."
                )
            }
            Some(BuiltinHit::LinkNamedLikeASecret { resolved }) => {
                let resolved = shown_pattern(&resolved);
                bail!(
                    "`{pattern}` is a symlink to `{resolved}`, which the built-in deny does not name; `.mesh files allow {resolved}` shares that file."
                )
            }
            Some(BuiltinHit::UnresolvableLink) => {
                bail!(dead_link_sentence(&root.join(pattern), pattern))
            }
            None => {}
        }
    }
    let matches = describe_matches(&set, pattern, &root, case_insensitive)?;
    let held = layer_holds(
        &set,
        target.layer,
        &RawKind::Allow {
            pattern: pattern.clone(),
            peer: peer.clone(),
        },
    ) && (!force
        || layer_holds(
            &set,
            target.layer,
            &RawKind::Override {
                path: pattern.clone(),
            },
        ));
    let token = preview_token(&[
        pattern,
        peer.as_deref().unwrap_or(""),
        &force.to_string(),
        &format!("{:?}", target.layer),
        &target.path.display().to_string(),
        &held.to_string(),
    ]);
    Ok(AllowPlan {
        set,
        target,
        matches,
        pattern: pattern.clone(),
        audience: share_audience(peer.as_deref()),
        force,
        held,
        token,
    })
}

/// `.mesh files deny <pattern>`: a deny rule, which no allow in either file gets past. A hash
/// in the pattern's place is the withdrawn peer verb's spelling and is sent to `access revoke`.
pub(super) fn deny(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("files", "deny");
        return Ok(());
    };
    let args = parse_mutation_args(rest, "files", "deny")?;
    let Some(args) = classify_share(args, "deny")? else {
        MeshOutput.usage("files", "deny");
        return Ok(());
    };
    let ShareArgs {
        pattern,
        scope,
        yes,
        dry_run,
        ..
    } = args;
    let args = FilesDenyArgs { pattern, scope };
    let preview = deny_confirm(&ctx.app, &args)?;
    if !shown_and_agreed(ctx, &preview, dry_run, yes)? {
        return Ok(());
    }
    let args = FilesDenyArgs {
        scope: preview.scope,
        ..args
    };
    warn_then_say_outcome(deny_apply(
        &ctx.app,
        args,
        preview.confirm.consent_for(None),
    )?);
    Ok(())
}

/// The deny rule `.mesh files deny` writes.
pub(crate) struct FilesDenyArgs {
    pub(crate) pattern: String,
    pub(crate) scope: WriteScope,
}

/// The preview `.mesh files deny` shows and the question it asks before a broad deny.
pub(crate) fn deny_confirm(app: &AppState, args: &FilesDenyArgs) -> Result<SharePreview> {
    let plan = deny_plan(app, args)?;
    Ok(SharePreview::new(
        &plan.matches,
        plan.held.then(|| plan.already()),
        plan.intent(false),
        plan.intent(true),
        plan.question(),
        plan.token,
        plan.target.write_scope(),
    ))
}

/// Writes the deny rule when `consent` carries the token of the share files as they are
/// now; a stale or missing token writes nothing.
pub(crate) async fn deny_core(
    cx: &CoreCx<'_>,
    args: FilesDenyArgs,
    consent: Consent,
) -> Result<CoreOutcome> {
    deny_apply(cx.app, args, consent)
}

fn deny_apply(app: &AppState, args: FilesDenyArgs, consent: Consent) -> Result<CoreOutcome> {
    let mut plan = deny_plan(app, &args)?;
    refuse_stale_preview(&consent, &plan.token, "deny")?;
    if plan.held {
        return Ok(path_outcome(plan.already()));
    }
    let pattern = args.pattern;
    let applied = plan
        .set
        .apply(
            Mutation::Deny {
                pattern: pattern.clone(),
            },
            plan.target.write_scope(),
        )
        .map_err(quoted_share_write)?;
    Ok(path_outcome(if applied.changed {
        format!(
            "Denied `{pattern}` to every session; written to {}.",
            plan.target.written_to()
        )
    } else {
        plan.already()
    }))
}

/// What `.mesh files deny` would write and where, with the token naming that state.
struct DenyPlan {
    set: ShareSet,
    target: ShareTarget,
    matches: Breadth,
    pattern: String,
    held: bool,
    token: String,
}

impl DenyPlan {
    fn already(&self) -> String {
        let pattern = &self.pattern;
        format!(
            "`{pattern}` is already denied to every session in {}; nothing was changed.",
            self.target.path.display()
        )
    }

    fn intent(&self, dry_run: bool) -> String {
        let pattern = &self.pattern;
        format!(
            "{} write to {}: deny `{pattern}` to every session.",
            intent_verb(dry_run),
            self.target.written_to()
        )
    }

    /// The question a broad deny is confirmed with; `None` for a narrow one.
    fn question(&self) -> Option<String> {
        let pattern = &self.pattern;
        self.matches.broad.then(|| {
            format!(
                "Deny {} files matching `{pattern}` to every session?",
                self.matches.words
            )
        })
    }
}

/// The token covers the pattern, the layer and file the rule lands in and whether that
/// layer holds it already, rather than the scope flag, so a core handed the layer the
/// preview resolved reads the same state. The match count stays out: files coming and
/// going under the root while the prompt is open do not change the share list.
fn deny_plan(app: &AppState, args: &FilesDenyArgs) -> Result<DenyPlan> {
    let pattern = &args.pattern;
    if let Some(destination) = canonical_hash(pattern) {
        bail!(
            "`.mesh files deny` takes a file pattern, not a session; to refuse the session {} run `.mesh access block session {destination}`.",
            short(&destination)
        );
    }
    refuse_protected_directory_pattern(app, pattern, "deny")?;
    refuse_directory_pattern(pattern, "keep what is under it back with")?;
    validate_pattern(pattern)?;
    let (root, set, case_insensitive) = writable_share_set(app)?;
    if let Some(head) = set.protected_head(pattern) {
        bail!(never_shared_sentence(pattern, &head, "deny"));
    }
    refuse_link_in_pattern(
        &root,
        &set,
        pattern,
        case_insensitive,
        "deny",
        "keep what is under it back with",
    )?;
    refuse_existing_directory(&root, pattern, "keep what is under it back with")?;
    let target = ShareTarget::of(&set, args.scope);
    refuse_symlink(&target.path)?;
    let matches = describe_matches(&set, pattern, &root, case_insensitive)?;
    let held = layer_holds(
        &set,
        target.layer,
        &RawKind::Deny {
            pattern: pattern.clone(),
        },
    );
    let token = preview_token(&[
        pattern,
        &format!("{:?}", target.layer),
        &target.path.display().to_string(),
        &held.to_string(),
    ]);
    Ok(DenyPlan {
        set,
        target,
        matches,
        pattern: pattern.clone(),
        held,
        token,
    })
}

/// `.mesh files unshare <pattern>`: removes every rule whose text is `pattern`, allow, deny or
/// override alike, from the file that holds it. Under the write rule a pattern held
/// only by the other file is refused with the flag that reaches it; when both files hold
/// it, both are named and the removal confirmed before either is edited.
pub(super) fn unshare(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("files", "unshare");
        return Ok(());
    };
    let args = parse_mutation_args(rest, "files", "unshare")?;
    let Some(args) = classify_share(args, "unshare")? else {
        MeshOutput.usage("files", "unshare");
        return Ok(());
    };
    let ShareArgs {
        pattern,
        scope,
        yes,
        dry_run,
        ..
    } = args;
    let args = FilesUnshareArgs { pattern, scope };
    let preview = unshare_confirm(&ctx.app, &args)?;
    if !shown_and_agreed(ctx, &preview, dry_run, yes)? {
        return Ok(());
    }
    match unshare_apply(&ctx.app, args, preview.confirm.consent_for(None)) {
        Ok(outcome) => {
            warn_then_say_outcome_lines(outcome);
            Ok(())
        }
        Err(err) => match err.downcast::<UnsharePartlyDone>() {
            Ok(partly) => {
                for line in &partly.removed {
                    out_path_text(line);
                }
                Err(partly.err)
            }
            Err(err) => Err(err),
        },
    }
}

/// The pattern `.mesh files unshare` removes, and the file the flag points it at.
pub(crate) struct FilesUnshareArgs {
    pub(crate) pattern: String,
    pub(crate) scope: WriteScope,
}

/// `pattern` written so the share verbs' parser reads it back as one argument: in double
/// quotes, which `split_tokens` strips. `None` when no spelling reaches the parser intact,
/// since it drops every `"` and has no escape, and reads a leading `--` as a flag.
pub(crate) fn quoted_pattern(pattern: &str) -> Option<String> {
    (!pattern.contains('"') && !pattern.starts_with("--")).then(|| format!("\"{pattern}\""))
}

/// The preview `.mesh files unshare` shows and the question it asks before more than one
/// rule or a broad pattern goes.
pub(crate) fn unshare_confirm(app: &AppState, args: &FilesUnshareArgs) -> Result<SharePreview> {
    let plan = unshare_plan(app, args)?;
    Ok(SharePreview::new(
        &plan.matches,
        None,
        plan.preview(false),
        plan.preview(true),
        plan.question(),
        plan.state.token,
        args.scope,
    ))
}

/// Removes the rules when `consent` carries the token of the share files as they are
/// now; a stale or missing token removes nothing.
pub(crate) async fn unshare_core(
    cx: &CoreCx<'_>,
    args: FilesUnshareArgs,
    consent: Consent,
) -> Result<CoreOutcome> {
    unshare_apply(cx.app, args, consent)
}

/// The token is checked before anything else is judged, so a holder that went or came
/// while the prompt was open reads as a changed share list. The rest was judged when
/// the token was handed out, against the same holders. A write that fails after an
/// earlier layer was edited returns `UnsharePartlyDone`.
fn unshare_apply(app: &AppState, args: FilesUnshareArgs, consent: Consent) -> Result<CoreOutcome> {
    let mut state = unshare_state(app, &args)?;
    refuse_stale_preview(&consent, &state.token, "unshare")?;
    let pattern = args.pattern;
    let mut removed: Vec<String> = Vec::new();
    for layer in state.layers.clone() {
        let kinds = kind_list(&state.held_in(layer));
        let file = state.file(layer);
        let scope = match layer {
            Layer::Global => WriteScope::Global,
            Layer::Workspace => WriteScope::Workspace,
        };
        if let Err(err) = state.set.apply(
            Mutation::Unshare {
                pattern: pattern.clone(),
            },
            scope,
        ) {
            let err = quoted_share_write(err);
            if removed.is_empty() {
                return Err(err);
            }
            return Err(anyhow::Error::new(UnsharePartlyDone { removed, err }));
        }
        removed.push(format!("Removed the {kinds} for `{pattern}` from {file}."));
    }
    Ok(path_outcome(removed.join("\n")))
}

/// An unshare that edited one file and failed on the next: `removed` holds the line for
/// each removal already written, which is said before `err`. Display and source pass
/// straight through to `err`.
#[derive(Debug)]
pub(crate) struct UnsharePartlyDone {
    pub(crate) removed: Vec<String>,
    pub(crate) err: anyhow::Error,
}

impl std::fmt::Display for UnsharePartlyDone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.err, f)
    }
}

impl std::error::Error for UnsharePartlyDone {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.err.chain().nth(1)
    }
}

/// The share files as `.mesh files unshare` reads them: every holder of the pattern, the
/// layers it would edit, and the token naming both.
struct UnshareState {
    root: PathBuf,
    set: ShareSet,
    case_insensitive: bool,
    holders: Vec<ShareHolder>,
    layers: Vec<Layer>,
    token: String,
}

impl UnshareState {
    fn held_in(&self, layer: Layer) -> Vec<&ShareHolder> {
        self.holders
            .iter()
            .filter(|holder| holder.layer == layer)
            .collect()
    }

    fn file(&self, layer: Layer) -> String {
        let locations = self.set.locations();
        match layer {
            Layer::Global => locations.global.display().to_string(),
            Layer::Workspace => locations.workspace.display().to_string(),
        }
    }
}

/// Every layer holding the pattern, narrowed to the one a flag names.
fn unshare_state(app: &AppState, args: &FilesUnshareArgs) -> Result<UnshareState> {
    let pattern = &args.pattern;
    refuse_directory_pattern(pattern, "name what is under it with")?;
    validate_pattern(pattern)?;
    let (root, set, case_insensitive) = writable_share_set(app)?;
    let holders = share_holders(&set, pattern);
    let layers: Vec<Layer> = [Layer::Global, Layer::Workspace]
        .into_iter()
        .filter(|layer| holders.iter().any(|holder| holder.layer == *layer))
        .filter(|layer| match args.scope {
            WriteScope::Global => *layer == Layer::Global,
            WriteScope::Workspace => *layer == Layer::Workspace,
            WriteScope::Auto => true,
        })
        .collect();
    let token = preview_token(&[pattern, &format!("{holders:?}"), &format!("{layers:?}")]);
    Ok(UnshareState {
        root,
        set,
        case_insensitive,
        holders,
        layers,
        token,
    })
}

/// What `.mesh files unshare` would remove, judged against the share files as they stand.
struct UnsharePlan {
    state: UnshareState,
    matches: Breadth,
    pattern: String,
    /// The holders listed one per line, when more than one rule would go.
    held_by: Vec<String>,
    /// The kinds each edited file loses, and the file.
    removals: Vec<(String, String)>,
    total: usize,
}

impl UnsharePlan {
    fn preview(&self, dry_run: bool) -> String {
        let pattern = &self.pattern;
        let mut shown = self.held_by.clone();
        for (kinds, file) in &self.removals {
            shown.push(format!(
                "{} remove the {kinds} for `{pattern}` from {file}.",
                intent_verb(dry_run)
            ));
        }
        shown.join("\n")
    }

    /// The question asked before more than one rule or a broad pattern goes; `None` when
    /// one narrow rule goes unasked.
    fn question(&self) -> Option<String> {
        let (pattern, total) = (&self.pattern, self.total);
        if total <= 1 && !self.matches.broad {
            return None;
        }
        let breadth = if self.matches.broad {
            format!(" ({} files)", self.matches.words)
        } else {
            String::new()
        };
        Some(match self.removals.as_slice() {
            [(kinds, file)] if total == 1 => {
                format!("Remove the {kinds} for `{pattern}`{breadth} from {file}?")
            }
            _ => format!("Remove all {total} rules for `{pattern}`{breadth}?"),
        })
    }
}

fn unshare_plan(app: &AppState, args: &FilesUnshareArgs) -> Result<UnsharePlan> {
    let pattern = &args.pattern;
    let state = unshare_state(app, args)?;
    let flag_of = |layer: Layer| match layer {
        Layer::Global => "--global",
        Layer::Workspace => "--workspace",
    };
    let Some(first_layer) = [Layer::Global, Layer::Workspace]
        .into_iter()
        .find(|layer| !state.held_in(*layer).is_empty())
    else {
        return Err(no_share_rule(
            pattern,
            state.file(Layer::Global),
            state.file(Layer::Workspace),
        ));
    };
    let held_by_layer = |layer: Layer| !state.held_in(layer).is_empty();
    match args.scope {
        WriteScope::Global | WriteScope::Workspace => {
            let picked = match args.scope {
                WriteScope::Workspace => Layer::Workspace,
                _ => Layer::Global,
            };
            if !held_by_layer(picked) {
                return Err(held_elsewhere(
                    pattern,
                    &state.file(first_layer),
                    &kind_list(&state.held_in(first_layer)),
                    NoticeText::default()
                        .frame(", not by ")
                        .peer(state.file(picked)),
                    flag_of(first_layer),
                ));
            }
        }
        WriteScope::Auto => {
            let reach = state.set.write_target(WriteScope::Auto);
            if !held_by_layer(reach) {
                return Err(held_elsewhere(
                    pattern,
                    &state.file(first_layer),
                    &kind_list(&state.held_in(first_layer)),
                    NoticeText::default()
                        .frame("; without a flag `.mesh files unshare` edits ")
                        .peer(state.file(reach))
                        .frame(", which does not hold it"),
                    flag_of(first_layer),
                ));
            }
        }
    }
    let locations = state.set.locations();
    for layer in &state.layers {
        refuse_symlink(match layer {
            Layer::Global => &locations.global,
            Layer::Workspace => &locations.workspace,
        })?;
    }
    let total: usize = state
        .layers
        .iter()
        .map(|layer| state.held_in(*layer).len())
        .sum();
    let matches = describe_matches(&state.set, pattern, &state.root, state.case_insensitive)?;
    let mut held_by = Vec::new();
    if total > 1 {
        held_by.push(format!("`{pattern}` is held by:"));
        let namer = app.mesh.namer();
        for layer in &state.layers {
            for holder in state.held_in(*layer) {
                let scope = match &holder.peer {
                    None if holder.kind == "allow" => " (every trusted session)".to_string(),
                    None => String::new(),
                    Some(hash) if is_canonical_peer(hash) => {
                        format!(
                            " (only {})",
                            rule_peer_name(&namer, hash, &|hash: &str| {
                                app.mesh.identity_at(hash)
                            })
                        )
                    }
                    Some(text) => {
                        format!(" (scoped to no user or session: `{}`)", shown_pattern(text))
                    }
                };
                held_by.push(format!(
                    "  {}{scope} in {}",
                    holder.kind,
                    state.file(*layer)
                ));
            }
        }
    }
    let removals = state
        .layers
        .iter()
        .map(|layer| (kind_list(&state.held_in(*layer)), state.file(*layer)))
        .collect();
    Ok(UnsharePlan {
        state,
        matches,
        pattern: pattern.clone(),
        held_by,
        removals,
        total,
    })
}

/// `.mesh files list`: bare or with `--peer` / `--effective`, your own share rules and
/// what they share; with a session, the files that session shares with you, asked live.
pub(super) async fn files_list(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "files", "list")?;
    let listing = match args.positional.first() {
        None => {
            if args.prefix.is_some() || args.next.is_some() {
                bail!(
                    "`--prefix` and `--next` narrow what a session shares with you: run `.mesh files list <session> --prefix <path>`. Nothing was listed."
                );
            }
            if args.all && !args.effective {
                bail!(
                    "`--all` works with `--effective`: run `.mesh files list --effective --all`."
                );
            }
            FilesListArgs::Own {
                peer: args
                    .peer
                    .as_deref()
                    .map(|peer| peer_hash(ctx, peer))
                    .transpose()?,
                effective: args.effective,
                all: args.all,
            }
        }
        Some(token) => {
            if token.contains(GLOB_METACHARACTERS) && names_no_one(ctx, token) {
                return Err(QuotingError::wrap(
                    NoticeText::default().frame("'").peer(token.as_str()).frame(
                        "' is a file pattern, not a session. `.mesh files list` shows what you share; `.mesh files list <session> --prefix <path>` narrows what a session shares with you. Nothing was listed.",
                    ),
                ));
            }
            if args.peer.is_some() || args.effective || args.all {
                bail!(
                    "`.mesh files list <session>` asks that session which files it shares with you; `--peer`, `--effective` and `--all` read your own share rules, so run them without the session, as in `.mesh files list --effective --peer <who>`. Nothing was listed."
                );
            }
            let destination = destination_hash(ctx, token)?;
            FilesListArgs::Remote(RemoteListArgs {
                session: typed_session(token, &destination),
                destination,
                prefix: args.prefix.clone(),
                cursor: args.next.clone(),
            })
        }
    };
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    warn_then_say_outcome(list_core(&cx, listing, Consent::Yes).await?);
    Ok(())
}

/// What `.mesh files list` lists: your own share rules, or what a session shares with you.
pub(crate) enum FilesListArgs {
    /// The rules, or with `effective` the files they resolve to; `peer` is a resolved
    /// user or session hash the listing is scoped to.
    Own {
        peer: Option<String>,
        effective: bool,
        all: bool,
    },
    Remote(RemoteListArgs),
}

/// One page of a session's listing: its full hash, the session as the next command
/// names it, and the prefix and cursor that narrow the page.
pub(crate) struct RemoteListArgs {
    pub(crate) destination: String,
    pub(crate) session: String,
    pub(crate) prefix: Option<String>,
    pub(crate) cursor: Option<String>,
}

/// Lists the share rules or a session's files; a live listing prints its progress first.
pub(crate) async fn list_core(
    cx: &CoreCx<'_>,
    args: FilesListArgs,
    _consent: Consent,
) -> Result<CoreOutcome> {
    match args {
        FilesListArgs::Own {
            peer,
            effective,
            all,
        } => shares(cx.app, peer, effective, all),
        FilesListArgs::Remote(remote) => list_remote(cx.app, cx.abort, remote).await,
    }
}

/// Whether `token` resolves to no session and no name you know is spelled so. A name
/// that is known but ambiguous still counts, so its own refusal lists the candidates.
fn names_no_one(ctx: &RequestContext, token: &str) -> bool {
    if destination_hash(ctx, token).is_ok() {
        return false;
    }
    let spelled = token.to_lowercase();
    !ctx.app
        .mesh
        .address_names()
        .iter()
        .any(|name| name.name.to_lowercase() == spelled)
}

/// `.mesh files list <session> [--prefix <path>] [--next <cursor>]`: one page of the files
/// a trusted session shares with you, as mesh__list reads it. The paths are that
/// session's own text, quoted as they stand; nothing is fetched.
async fn list_remote(
    app: &AppState,
    abort_signal: &AbortSignal,
    args: RemoteListArgs,
) -> Result<CoreOutcome> {
    let RemoteListArgs {
        destination,
        session,
        prefix,
        cursor,
    } = args;
    let (prefix, cursor) = (prefix.as_deref(), cursor.as_deref());
    let runtime = live_runtime(app)?;
    let Some(Contact {
        peer: record,
        asked,
    }) = peer_for_contact(&runtime, &destination, LIST_REFUSAL_TAIL, abort_signal).await?
    else {
        return Ok(nothing_more());
    };
    let peer = short(&destination);
    let who = runtime.who_at(&destination).to_string();
    let named = format!("{who}{}", hash_after(&who, &destination));
    let route = match route_to(&runtime, &destination, asked, abort_signal).await {
        Ok(route) => route,
        Err(Unrouted::NoAnswer) => {
            let text = format!(
                "{}{} {LIST_UNREACHABLE_TAIL}",
                unreachable_head(&destination),
                left_mesh_hint(Some(&record), SystemTime::now())
            );
            return Err(session_led_or_plain(text, &who, &destination));
        }
        Err(Unrouted::Interrupted) => {
            return Ok(text_outcome(NoticeText::from(
                "Listing interrupted; nothing was listed.",
            )));
        }
    };
    let progress = NoticeText::from_template(LIST_PROGRESS_TEMPLATE, &[], &[("named", &named)]);
    MeshOutput.say(progress);
    result_follows();
    let outcome = tokio::select! {
        outcome = runtime.list_shares(route, prefix, cursor) => outcome,
        _ = wait_user_interrupt(Some(abort_signal)) => {
            return Ok(text_outcome(NoticeText::from("Listing interrupted; nothing was listed.")));
        }
    };
    let page = match outcome {
        Ok(page) => page,
        Err(FileShareError::NotServed) => {
            return Err(QuotingError::wrap(NoticeText::from_template(
                "{named} does not share files: it may run an older Coyote or have sharing off. Nothing was listed.",
                &[],
                &[("named", &named)],
            )));
        }
        Err(
            err @ (FileShareError::Malformed(_)
            | FileShareError::Oversize { .. }
            | FileShareError::Corrupt
            | FileShareError::UnknownStatus),
        ) => {
            return Err(QuotingError::wrap(NoticeText::from_template(
                "{named} did not list its files: {err}. Try `.mesh files list {peer}` again; if it repeats, that session may run a different Coyote.",
                &[("peer", peer), ("err", &err.to_string())],
                &[("named", &named)],
            )));
        }
        Err(FileShareError::Transport(RequestError::LinkDropped)) => {
            let mut retry = NoticeText::from(format!(".mesh files list {session}"));
            if let Some(prefix) = prefix {
                retry = retry.frame(" --prefix ").peer(shown_pattern(prefix));
            }
            if let Some(cursor) = cursor {
                retry = retry.frame(format!(" --next {cursor}"));
            }
            return Err(link_dropped_failure(
                NoticeText::from("The listing from"),
                &named,
                retry,
            ));
        }
        Err(err) => return Err(quoted_fetch_failure(err, &who)),
    };
    Ok(text_outcome(listed_page(&page, &named, &session, prefix)))
}

pub(crate) const LIST_PROGRESS_TEMPLATE: &str =
    "Asking {named} which files it shares with you; Ctrl-C cancels...";
pub(crate) const LIST_UNREACHABLE_TAIL: &str = "A listing runs live or not at all, so nothing was queued; try again in a minute. `.mesh people list` shows when it was last heard.";

/// One page of a session's listing as the REPL shows it: a line per file, its path quoted
/// as the session sent it, then what to run next.
pub(super) fn listed_page(
    page: &SharesPage,
    named: &str,
    peer: &str,
    prefix: Option<&str>,
) -> NoticeText {
    let under = prefix.map(shown_pattern);
    if page.entries.is_empty() && page.next.is_none() {
        let mut text = NoticeText::default()
            .peer(named)
            .frame(" shares nothing with you");
        if let Some(under) = &under {
            text = text.frame(" under `").peer(under.as_str()).frame("`");
        }
        return text.frame(format!(
            ". `.mesh files request {peer} <path>` asks its user for a path it does not share."
        ));
    }
    let mut text = NoticeText::default()
        .peer(named)
        .frame(format!(" shares {} file(s) with you", page.entries.len()));
    if let Some(under) = &under {
        text = text.frame(" under `").peer(under.as_str()).frame("`");
    }
    text = text.frame(" on this page:");
    for entry in &page.entries {
        text = text
            .frame("\n  `")
            .peer(shown_pattern(&entry.path))
            .frame(format!(
                "` . {} bytes . sha256 {}",
                entry.size,
                hex_lower(&entry.sha256)
            ));
    }
    let narrowed = prefix
        .map(|prefix| format!(" --prefix {}", shown_pattern(prefix)))
        .unwrap_or_default();
    match &page.next {
        Some(next) if is_cursor_shaped(next) => {
            text = text.frame(format!(
                "\nMore files: `.mesh files list {peer}{narrowed} --next {next}` lists the next page."
            ));
        }
        Some(_) => {
            text = text.frame(
                "\nMore files remain, but the page marker that session sent is not one this Coyote passes on; narrow the listing with `--prefix <path>`.",
            );
        }
        None => {}
    }
    text.frame(format!(
        "\n`.mesh files fetch {peer} <path>` fetches one into your session's staging inbox."
    ))
}

/// Your own share rules, or with `effective` the files they resolve to. A share file
/// refused at load is a warning, as is a rule set that cannot be compiled.
fn shares(app: &AppState, peer: Option<String>, effective: bool, all: bool) -> Result<CoreOutcome> {
    let (root, set) = share_set_of(app)?;
    if let Some(refusal) = set.refusal() {
        return Ok(CoreOutcome {
            text: NoticeText::from("Nothing is shared until it is fixed."),
            warnings: vec![NoticeText::default().peer(shown_refusal(refusal))],
        });
    }
    let peer_ref = match peer.as_deref() {
        Some(hash) => PeerRef {
            identity: hash,
            destination: hash,
        },
        None => PeerRef::unscoped(),
    };
    let text = if effective {
        let case = root_case_of(app, &root)?;
        if let Err(err) = set.rules(&peer_ref, case.unwrap_or(false)) {
            return Ok(CoreOutcome {
                text: NoticeText::default(),
                warnings: vec![NoticeText::default().peer(shown_refusal(&format!("{err:#}")))],
            });
        }
        render_effective_shares(
            &set,
            &peer_ref,
            &share_audience(peer.as_deref()),
            &root,
            case,
            all,
            DEFAULT_LIST_WALK_BOUND,
        )
    } else {
        render_share_rules(
            &set,
            &peer_ref,
            peer.as_deref(),
            &app.mesh.namer(),
            &|hash: &str| app.mesh.identity_at(hash),
            app.config.command_prefix,
        )
    };
    Ok(path_outcome(text))
}

pub(super) async fn requests(ctx: &RequestContext) -> Result<()> {
    pending(ctx, PendingList::Access)?;
    if !can_ask() {
        return Ok(());
    }
    let runtime = live(ctx)?;
    let now = SystemTime::now();
    let records: Vec<InboundRecord> = ctx
        .app
        .mesh
        .inbound_store()
        .map(|store| store.list(now))
        .transpose()?
        .unwrap_or_default()
        .into_iter()
        .filter(|record| record.kind == InboundKind::Access)
        .collect();
    walk_requests(ctx, &runtime, &records, now).await
}

const REQUEST_GRANT_ONCE: &str = "Grant once";
const REQUEST_GRANT_STANDING: &str = "Grant standing";
const REQUEST_REFUSE: &str = "Refuse";
const REQUEST_SKIP: &str = "Skip";

/// Asks once about each access request in `records`, in the order the listing printed
/// them. The pick is the consent, as the typed verbs ask nothing either; Esc ends the
/// walk, and Ctrl-C or a failed grant or refusal stops the command.
async fn walk_requests(
    ctx: &RequestContext,
    runtime: &MeshRuntime,
    records: &[InboundRecord],
    now: SystemTime,
) -> Result<()> {
    let namer = runtime.namer();
    for record in records {
        let who = namer.who(Some(&record.peer_identity), &record.peer_destination);
        let question = access_request_question(&who, record, now);
        // A menu on the terminal shows no help, and the listing names no paths, so the
        // two lines that say what is asked come first. The full-screen dialog shows them
        // in its help.
        if !crate::tui::active() {
            for line in request_lines(record) {
                out_path_text(&line);
            }
        }
        let pick = Pick {
            group: "files",
            verb: "requests",
            question: &question,
            options: [
                REQUEST_GRANT_ONCE,
                REQUEST_GRANT_STANDING,
                REQUEST_REFUSE,
                REQUEST_SKIP,
            ]
            .map(str::to_string)
            .to_vec(),
            help: Some(request_help(ctx, record)?),
        };
        let Some(choice) = pick_one(ctx.prompter.as_ref(), pick)? else {
            return Ok(());
        };
        match choice.as_str() {
            REQUEST_GRANT_ONCE => {
                warn_then_say_outcome(
                    grant_request(&ctx.app, runtime, record, None, None, PathsShown::Already)
                        .await?,
                );
            }
            REQUEST_GRANT_STANDING => {
                let standing = Some(WriteScope::Auto);
                warn_then_say_outcome(
                    grant_request(
                        &ctx.app,
                        runtime,
                        record,
                        standing,
                        None,
                        PathsShown::Already,
                    )
                    .await?,
                );
            }
            REQUEST_REFUSE => warn_then_say_outcome(refuse_request(&ctx.app, record).await?),
            _ => {}
        }
    }
    Ok(())
}

fn access_request_question(who: &Who, record: &InboundRecord, now: SystemTime) -> String {
    let age = record
        .received_at
        .time()
        .map(|then| age_text(now, then))
        .unwrap_or_else(|| "unknown".to_string());
    let paths = plural(record.paths.len(), "path", "paths");
    format!("Access request from {who} for {paths} ({age})")
}

/// The full-screen UI shows the listing only once the command returns, so each question
/// carries the paths, the reason and what each answer does. The share file named is the
/// one a typed `--standing` would write to. A shares file refused at load still names it,
/// so Refuse stays answerable; the grants then fail with the refusal as the typed verb does.
fn request_help(ctx: &RequestContext, record: &InboundRecord) -> Result<String> {
    let (_, set) = share_set_of(&ctx.app)?;
    let share_file = ShareTarget::of(&set, WriteScope::Auto).written_to();
    let mut lines = request_lines(record).to_vec();
    lines.extend([
        format!(
            "Grant once lets them fetch each path once in the next {} minutes.",
            DEFAULT_GRANT_TTL.as_secs() / 60
        ),
        format!(
            "Grant standing adds an allow rule for these paths for user {} to {share_file}; it lasts until you unshare it.",
            short(&record.peer_identity)
        ),
        "Refuse tells them no, and nothing is shared.".to_string(),
        "Skip leaves it listed; Esc stops asking.".to_string(),
    ]);
    Ok(lines.join("\n"))
}

/// What an access request asks for: the paths, then the reason or that it gave none.
fn request_lines(record: &InboundRecord) -> [String; 2] {
    let reason = match peer_line(Some(&record.reason), ACCESS_REASON_MAX_CHARS) {
        Some(reason) => format!("Reason: \"{reason}\""),
        None => "No reason.".to_string(),
    };
    [paths_asked_line(&record.paths), reason]
}

fn paths_asked_line(paths: &[String]) -> String {
    format!("Paths asked for: {}.", listed_paths(paths))
}

/// `.mesh files grant <id>`: lets the peer behind an access request read what it asked for,
/// once through a short grant or with `--standing` through an allow rule per path in the
/// share list. The id is the first token whatever it starts with, since a wire id may
/// begin with `-`.
pub(super) async fn grant(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("files", "grant");
        return Ok(());
    };
    let (id, flags) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let args = parse_mutation_args(flags, "files", "grant")?;
    if let Some(token) = args.positional.first() {
        return Err(unexpected(token, "files", "grant"));
    }
    if args.standing && args.for_.is_some() {
        bail!(
            "`--standing` has no end, so `--for` does not apply; drop one of them. {}",
            render_verb_help("files", "grant")
        );
    }
    if args.for_.is_some_and(|ttl| ttl > GRANT_FOR_MAX) {
        bail!("`--for` is capped at 30d; a longer grant is `--standing`.");
    }
    if !args.standing && (args.global || args.workspace) {
        bail!(
            "`--global` and `--workspace` name the share file a standing grant writes to; pass `--standing` or drop them. {}",
            render_verb_help("files", "grant")
        );
    }
    let scope = scope_flag(&args, "grant")?;
    let id = open_request_id(ctx, id)?;
    let args = FilesGrantArgs {
        id,
        standing: args.standing,
        scope,
        ttl: args.for_,
    };
    // The REPL hands `.mesh files grant` no Ctrl-C, and its core never reads one.
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    warn_then_say_outcome(grant_core(&cx, args, Consent::Yes).await?);
    Ok(())
}

/// The grant `.mesh files grant` sends: the request's full id, and either a one-off grant
/// lasting `ttl` (the default length when `None`) or with `standing` an allow rule per
/// path written to the file `scope` names.
pub(crate) struct FilesGrantArgs {
    pub(crate) id: String,
    pub(crate) standing: bool,
    pub(crate) scope: WriteScope,
    pub(crate) ttl: Option<Duration>,
}

/// Grants the access request, printing what it will write or send before the wait.
pub(crate) async fn grant_core(
    cx: &CoreCx<'_>,
    args: FilesGrantArgs,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let app = cx.app;
    let runtime = live_runtime(app)?;
    let now = SystemTime::now();
    app.mesh.sweep_expired_pending(now);
    let record = open_access_request_of(app, &args.id, now)?;
    let standing = args.standing.then_some(args.scope);
    grant_request(
        app,
        &runtime,
        &record,
        standing,
        args.ttl,
        PathsShown::NotYet,
    )
    .await
}

/// Whether the paths of the request being granted were already shown, as the walk shows
/// them before it asks.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PathsShown {
    Already,
    NotYet,
}

/// What `.mesh files grant` does once the request is found: `standing` names the share
/// file an allow rule goes to, and `ttl` bounds a one-off grant otherwise. A one-off
/// grant names the paths first unless `shown` says they were named already.
async fn grant_request(
    app: &AppState,
    runtime: &MeshRuntime,
    record: &InboundRecord,
    standing: Option<WriteScope>,
    ttl: Option<Duration>,
    shown: PathsShown,
) -> Result<CoreOutcome> {
    let id = &record.id;
    refuse_unservable(app, runtime, id, record)?;
    let target = standing
        .map(|scope| loaded_for_writing(app).map(|(_, set)| ShareTarget::of(&set, scope)))
        .transpose()?;
    let kind = match &target {
        Some(target) => {
            out_path_text(&format!(
                "Will write to {}: allow {} for user {}.",
                target.written_to(),
                listed_paths(&record.paths),
                short(&record.peer_identity)
            ));
            GrantKind::Standing {
                scope: target.write_scope(),
            }
        }
        None => {
            if shown == PathsShown::NotYet {
                out_path_text(&paths_asked_line(&record.paths));
            }
            GrantKind::OneOff { ttl }
        }
    };
    MeshOutput.say(sending_notice(
        &app.mesh
            .who(&record.peer_identity, &record.peer_destination),
        &record.peer_destination,
    ));
    result_follows();
    let report = app
        .mesh
        .access()
        .grant(id, kind)
        .await
        .map_err(quoted_share_write)?;
    let tail = match (&target, report.expires) {
        (Some(target), _) => format!(", standing; written to {}", target.written_to()),
        (None, Some(expires)) => format!(" until {}, each fetchable once", rfc3339_utc(expires)),
        (None, None) => String::new(),
    };
    Ok(text_outcome(NoticeText::from(format!(
        "Granted {}: {} for {}{tail} (via {}).",
        short(&report.id),
        plural(report.path_count, "path", "paths"),
        short(&report.peer_destination),
        via_text(report.via)
    ))))
}

/// `.mesh files refuse <id>`: tells the peer no; nothing is written.
pub(super) async fn refuse(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("files", "refuse");
        return Ok(());
    };
    let (id, flags) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    if let Some(token) = split_tokens(flags).first() {
        return Err(unexpected(token, "files", "refuse"));
    }
    let args = FilesRefuseArgs {
        id: open_request_id(ctx, id)?,
    };
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    warn_then_say_outcome(refuse_core(&cx, args, Consent::Yes).await?);
    Ok(())
}

/// The access request `.mesh files refuse` answers, by its full id.
pub(crate) struct FilesRefuseArgs {
    pub(crate) id: String,
}

/// Tells the peer no, printing the sending line before the wait; nothing is written.
pub(crate) async fn refuse_core(
    cx: &CoreCx<'_>,
    args: FilesRefuseArgs,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let app = cx.app;
    live_runtime(app)?;
    let now = SystemTime::now();
    app.mesh.sweep_expired_pending(now);
    let record = open_access_request_of(app, &args.id, now)?;
    refuse_request(app, &record).await
}

async fn refuse_request(app: &AppState, record: &InboundRecord) -> Result<CoreOutcome> {
    let id = &record.id;
    MeshOutput.say(sending_notice(
        &app.mesh
            .who(&record.peer_identity, &record.peer_destination),
        &record.peer_destination,
    ));
    result_follows();
    let report = app.mesh.access().refuse(id).await?;
    Ok(text_outcome(NoticeText::from(format!(
        "Refused {}: {} for {} (via {}).",
        short(&report.id),
        plural(report.path_count, "path", "paths"),
        short(&report.peer_destination),
        via_text(report.via)
    ))))
}

/// The full id of the open access request `id` names, for `.mesh files grant` and
/// `.mesh files refuse`: the mesh gate first, then the sweep of expired requests, then
/// the lookup.
fn open_request_id(ctx: &RequestContext, id: &str) -> Result<String> {
    live_runtime(&ctx.app)?;
    let now = SystemTime::now();
    ctx.app.mesh.sweep_expired_pending(now);
    Ok(open_access_request(ctx, id, now)?.id)
}

/// The access request `id` names, whole or by prefix, or the sentence for a missing one
/// or for a question, which `.mesh envoy answer` takes, or for a question this node asked. A
/// row past its expiry that the sweep has not yet taken out is no request, as the node
/// reads it.
pub(super) fn open_access_request(
    ctx: &RequestContext,
    id: &str,
    now: SystemTime,
) -> Result<InboundRecord> {
    open_access_request_of(&ctx.app, &pending_id(ctx, id, now)?, now)
}

/// `open_access_request` for an id already resolved whole, read from the app's state.
fn open_access_request_of(app: &AppState, id: &str, now: SystemTime) -> Result<InboundRecord> {
    let record = match app.mesh.inbound_store() {
        Some(store) => store.get(id)?,
        None => None,
    };
    match record {
        Some(record) if record.is_expired(now) => Err(no_open_access_request(id)),
        Some(record) if record.kind == InboundKind::Question => {
            Err(question_not_an_access_request(id))
        }
        Some(record) => Ok(record),
        None if app.mesh.correlations().get(id).is_some() => Err(asked_by_this_node(id)),
        None => Err(no_open_access_request(id)),
    }
}

/// The id is quoted as typed, since a peer may have chosen one that reads as a command.
fn no_open_access_request(id: &str) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .frame("No open access request has id ")
            .peer(id)
            .frame(". `.mesh files requests` lists the ones you know about."),
    )
}

/// Refuses a grant that would deliver nothing, judging each requested path as a reference
/// is judged: a path a deny, the built-in deny or a protected directory holds back would
/// be granted and then answered `not_shared`, since no grant lifts those, and a directory
/// or a file above the serving limit would be answered `not_shared` or `too_large`. The
/// human is told before anything is written or sent. A share list refused at load serves
/// nothing, so it stops the grant first. A path that resolves to nothing has no rule to
/// lift and is left to the grant.
fn refuse_unservable(
    app: &AppState,
    runtime: &MeshRuntime,
    id: &str,
    record: &InboundRecord,
) -> Result<()> {
    let (root, set) = share_set_of(app)?;
    if let Some(refusal) = set.refusal() {
        return Err(refused_at_load(refusal, " Nothing was sent."));
    }
    let case_insensitive = root_case_of(app, &root)?.unwrap_or(false);
    let peer = PeerRef {
        identity: &record.peer_identity,
        destination: &record.peer_destination,
    };
    let limit = runtime.serving().serving_limit();
    for path in &record.paths {
        let Some((verdict, canonical)) = set.verdict_for(&peer, path, case_insensitive)? else {
            continue;
        };
        let shown = listed_paths(std::slice::from_ref(path));
        if let Some(reason) = unserved_reason(verdict) {
            return Err(unservable(shown, reason, id));
        }
        let Ok(metadata) = fs::metadata(&canonical) else {
            continue;
        };
        if !metadata.is_file() {
            return Err(unservable(shown, "it is not a regular file", id));
        }
        let size = metadata.len();
        if size > limit {
            return Err(unservable(
                shown,
                format!(
                    "{UNSERVABLE_SIZE_LEAD}{}{UNSERVABLE_SIZE_LIMIT}{limit}{UNSERVABLE_SIZE_TAIL}",
                    human_size(size)
                ),
                id,
            ));
        }
    }
    Ok(())
}

pub(crate) const UNSERVABLE_SIZE_LEAD: &str = "it is ";
pub(crate) const UNSERVABLE_SIZE_LIMIT: &str = " and you serve at most ";
pub(crate) const UNSERVABLE_SIZE_TAIL: &str = " bytes";

/// The requested path is the peer's text, quoted as it wrote it; the remedy is this
/// node's own and follows the prefix.
fn unservable(shown: String, why: impl std::fmt::Display, id: &str) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .peer(shown)
            .frame(format!("{UNSERVABLE_LEAD}{why}{UNSERVABLE_REFUSE}"))
            .peer(id)
            .frame(UNSERVABLE_TAIL),
    )
}

pub(crate) const UNSERVABLE_LEAD: &str = " would not be served even once granted (";
pub(crate) const UNSERVABLE_REFUSE: &str = "); refuse the request with `.mesh files refuse ";
pub(crate) const UNSERVABLE_TAIL: &str = "`, or lift the rule first.";

/// The pattern is the human's own text and the files are paths, both quoted as typed.
fn no_share_rule(
    pattern: &str,
    global: impl std::fmt::Display,
    workspace: impl std::fmt::Display,
) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .frame("No share rule has the pattern `")
            .peer(pattern)
            .frame("` in ")
            .peer(global.to_string())
            .frame(" or ")
            .peer(workspace.to_string())
            .frame("; `.mesh files list` lists them."),
    )
}

/// A pattern held only by the file `.mesh files unshare` was not pointed at. The pattern and
/// the files are quoted as typed; the sentence and the command follow the prefix.
fn held_elsewhere(
    pattern: &str,
    holder: &str,
    kinds: &str,
    not_here: NoticeText,
    flag: &str,
) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .frame("`")
            .peer(pattern)
            .frame("` is held by ")
            .peer(holder)
            .frame(format!(" ({kinds})"))
            .then(not_here)
            .frame(". Run `.mesh files unshare ")
            .peer(pattern)
            .frame(format!(" {flag}` to remove it from "))
            .peer(holder)
            .frame("."),
    )
}

/// The requested paths in backticks, a backtick inside one made an apostrophe as the
/// notification line does, so peer text cannot pose as the frame.
pub(super) fn listed_paths(paths: &[String]) -> String {
    paths
        .iter()
        .map(|path| format!("`{}`", path.replace('`', "'")))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A share rule's peer as the listings name it: a user hash by the user's name, a session
/// hash by `<user> / <session>` once its user or its own name is known, and the short
/// hash when no name is. `identity_at` is the identity the peer table heard a session
/// under, so a session with no name of its own reads by its named user.
fn rule_peer_name(
    namer: &Namer,
    hash: &str,
    identity_at: &dyn Fn(&str) -> Option<String>,
) -> String {
    let people = namer.people();
    let named = |identity: &str| {
        namer.is_you(identity)
            || people
                .person(identity)
                .is_some_and(|alias| alias.displayable())
    };
    if named(hash) {
        return namer.user(Some(hash));
    }
    match people.identity_of_session(hash) {
        Some(identity) => namer.who(Some(identity), hash).to_string(),
        None if namer.own_session(hash).is_some() => namer.who(None, hash).to_string(),
        None => match identity_at(hash).filter(|identity| named(identity)) {
            Some(identity) => namer.who(Some(&identity), hash).to_string(),
            None => short(hash).to_string(),
        },
    }
}

/// The listing is printed byte for byte for its patterns' sake, so the two hints it can
/// carry are rendered in `prefix` here.
pub(super) fn render_share_rules(
    set: &ShareSet,
    peer: &PeerRef<'_>,
    scoped_to: Option<&str>,
    namer: &Namer,
    identity_at: &dyn Fn(&str) -> Option<String>,
    prefix: CommandPrefix,
) -> String {
    let locations = set.locations();
    let effective = scoped_to.is_some().then(|| set.effective(peer));
    let rows: Vec<[String; 4]> = set
        .entries()
        .into_iter()
        .filter_map(|entry| {
            let layer = match entry.layer {
                Layer::Global => "global",
                Layer::Workspace => "workspace",
            };
            let (kind, pattern, note) = match entry.kind {
                RawKind::Allow { pattern, peer } => {
                    if let Some(effective) = &effective
                        && !effective.iter().any(|applied| {
                            applied.pattern == pattern
                                && applied.layer == entry.layer
                                && applied.peer == peer
                        })
                    {
                        return None;
                    }
                    let note = match &peer {
                        None => "every trusted session".to_string(),
                        Some(hash) if is_canonical_peer(hash) => {
                            format!("only {}", rule_peer_name(namer, hash, identity_at))
                        }
                        Some(text) => format!(
                            "scoped to no user or session (`{}` is not a user ID or session address)",
                            shown_pattern(text)
                        ),
                    };
                    ("allow", pattern, note)
                }
                RawKind::Deny { pattern } => ("deny", pattern, String::new()),
                RawKind::Override { path } => {
                    let note = match entry.layer {
                        Layer::Global => "lifts the built-in deny for this file",
                        Layer::Workspace => {
                            "ignored: overrides are honoured from the global file only"
                        }
                    };
                    ("override", path, note.to_string())
                }
            };
            Some([
                kind.to_string(),
                shown_pattern(&pattern),
                layer.to_string(),
                note,
            ])
        })
        .collect();
    if rows.is_empty() {
        if let Some(hash) = scoped_to {
            return format!(
                "No share rule applies to user or session {}; {}",
                short(hash),
                prefix.render_hints("`.mesh files list` lists every rule.")
            );
        }
        return format!(
            "No share rules in {} or {}. {}",
            locations.global.display(),
            locations.workspace.display(),
            prefix.render_hints(
                "`.mesh files allow docs/**` shares docs/ with every trusted session."
            )
        );
    }
    let presence = |path: &Path| if path.exists() { "" } else { " (absent)" };
    let for_peer = scoped_to
        .map(|hash| format!(" for user or session {}", short(hash)))
        .unwrap_or_default();
    let mut table = mesh_table(&SHARE_RULES_TABLE_HEADER);
    table.add_rows(rows);
    let header = format!(
        "Share rules (global {}{}; workspace {}{}){for_peer}:",
        locations.global.display(),
        presence(&locations.global),
        locations.workspace.display(),
        presence(&locations.workspace)
    );
    [header, table.to_string()].join("\n")
}

pub(crate) const SHARE_RULES_TABLE_HEADER: [&str; 4] = ["kind", "pattern", "layer", "note"];

fn render_effective_shares(
    set: &ShareSet,
    peer: &PeerRef<'_>,
    audience: &str,
    root: &Path,
    case: Option<bool>,
    all: bool,
    walk_bound: usize,
) -> String {
    let case_insensitive = case.unwrap_or(false);
    let resolved = if all {
        set.resolve_all(peer, case_insensitive, walk_bound, ALL_LIST_ROWS)
    } else {
        set.resolve(peer, case_insensitive, walk_bound, LIST_PAGE_SIZE)
    };
    let mut lines = Vec::new();
    if case.is_none() {
        lines.push(
            "The share root's case folding could not be read; patterns were matched case-sensitively."
                .to_string(),
        );
    }
    if resolved.entries.is_empty() && !all {
        lines.push(format!(
            "Nothing resolves: no allow rule names an existing file under {}.",
            root.display()
        ));
        return lines.join("\n");
    }
    lines.push(if all {
        format!(
            "Every file under {} and what it is to {audience}:",
            root.display()
        )
    } else {
        format!("Files {audience} can fetch from {}:", root.display())
    });
    let mut table = mesh_table(&EFFECTIVE_SHARES_TABLE_HEADER);
    for entry in &resolved.entries {
        let verdict = match entry.verdict {
            ShareVerdict::Shared => SHARE_VERDICT_SHARED,
            ShareVerdict::BuiltinDenied => SHARE_VERDICT_BUILTIN_DENY,
            ShareVerdict::Denied => SHARE_VERDICT_DENIED,
            ShareVerdict::Protected => SHARE_VERDICT_PROTECTED,
            ShareVerdict::NotAllowed => SHARE_VERDICT_NOT_ALLOWED,
        };
        table.add_row([entry.path.as_str(), verdict]);
    }
    lines.push(table.to_string());
    if resolved.capped && !all {
        lines.push(format!(
            "listing capped at {LIST_PAGE_SIZE} entries; narrow the patterns, or pass `--peer <who>` to see what one user or session can fetch."
        ));
    }
    if all && resolved.capped {
        let at_least = if resolved.truncated { "at least " } else { "" };
        let more = resolved.total - resolved.entries.len();
        lines.push(format!(
            "... and {at_least}{more} more rows not shown (--all stops at {ALL_LIST_ROWS} rows); drop --all to see only the files an allow rule names."
        ));
    }
    if resolved.truncated {
        lines.push("The walk stopped at its bound, so files may be missing.".to_string());
    }
    if all {
        lines.push(
            live_prefix()
                .render_hints(&help_pointer("files", "the verdicts"))
                .into_owned(),
        );
    }
    lines.join("\n")
}

pub(crate) const EFFECTIVE_SHARES_TABLE_HEADER: [&str; 2] = ["path", "verdict"];
pub(crate) const SHARE_VERDICT_SHARED: &str = "shared";
pub(crate) const SHARE_VERDICT_BUILTIN_DENY: &str = "built-in deny";
pub(crate) const SHARE_VERDICT_DENIED: &str = "denied";
pub(crate) const SHARE_VERDICT_PROTECTED: &str = "protected";
pub(crate) const SHARE_VERDICT_NOT_ALLOWED: &str = "not allowed";

struct ShareArgs {
    pattern: String,
    scope: WriteScope,
    yes: bool,
    dry_run: bool,
    peer: Option<String>,
    force: bool,
}

/// `None` when the pattern is missing, which the verb answers with its usage.
fn classify_share(args: MutationArgs, verb: &str) -> Result<Option<ShareArgs>> {
    refuse_yes_with_dry_run(args.yes, args.dry_run, "files", verb)?;
    let scope = scope_flag(&args, verb)?;
    Ok(args.positional.into_iter().next().map(|pattern| ShareArgs {
        pattern,
        scope,
        yes: args.yes,
        dry_run: args.dry_run,
        peer: args.peer,
        force: args.force,
    }))
}

fn scope_flag(args: &MutationArgs, verb: &str) -> Result<WriteScope> {
    Ok(match (args.global, args.workspace) {
        (true, true) => bail!(
            "`--global` and `--workspace` name different files; pass one. {}",
            render_verb_help("files", verb)
        ),
        (true, false) => WriteScope::Global,
        (false, true) => WriteScope::Workspace,
        (false, false) => WriteScope::Auto,
    })
}

/// The completer offers a directory as `docs/`, which no share rule can hold, so the
/// human hears what to type rather than that the pattern has an empty segment. Slashes
/// alone name the filesystem root, which `validate_pattern` has the sentence for.
fn refuse_directory_pattern(pattern: &str, does: &str) -> Result<()> {
    if pattern.ends_with('/') && !pattern.starts_with('/') {
        bail!(directory_sentence(pattern, does));
    }
    Ok(())
}

/// A directory the walk never enters, spelled the directory way, is refused outright
/// rather than taught `<dir>/**`: the verb would refuse that glob the same way. Judged
/// against the root when a snapshot has named one, so a configured inbox counts, and by
/// `.git` and the workspace config directory's names otherwise, so it fires before the
/// mesh gate. `files unshare` keeps the teaching, since a rule under such a directory an older
/// file holds can still be removed.
fn refuse_protected_directory_pattern(app: &AppState, pattern: &str, verb: &str) -> Result<()> {
    if !pattern.ends_with('/') {
        return Ok(());
    }
    let dir = pattern.trim_end_matches('/');
    let protected = match share_locations_of(app) {
        Some((_, locations)) => ShareSet::load_quietly(locations).0.protected_head(dir),
        None => protected_segment(dir, &paths::workspace_config_dirs()).map(str::to_string),
    };
    if let Some(head) = protected {
        bail!(never_shared_sentence(pattern, &head, verb));
    }
    Ok(())
}

/// A bare directory name passes every pattern check, matches no file and would write a
/// rule that can never serve one; the root is known only once the share set is loaded.
fn refuse_existing_directory(root: &Path, pattern: &str, does: &str) -> Result<()> {
    if !pattern.contains(GLOB_METACHARACTERS)
        && fs::symlink_metadata(root.join(pattern)).is_ok_and(|meta| meta.is_dir())
    {
        bail!(directory_sentence(pattern, does));
    }
    Ok(())
}

fn directory_sentence(pattern: &str, does: &str) -> String {
    format!(
        "`{pattern}` names a directory; {does} `{}/**`, or one file by its path.",
        pattern.trim_end_matches('/')
    )
}

/// Refuses `pattern` for landing in `head`, a directory nothing serves out of. A pattern
/// that spells that directory itself by name (bare or with a trailing slash), or a glob
/// under it, is answered with the directory alone, so no glob under it is ever echoed
/// where a remedy would stand. Anything else under it, or a path that lands there only by
/// resolution, is echoed so the human sees what was judged.
fn never_shared_sentence(pattern: &str, head: &str, verb: &str) -> String {
    let reason = if verb == "deny" {
        "so no deny is needed"
    } else {
        "not even with `--force`"
    };
    never_shared_with(pattern, head, reason, "nothing was written.")
}

/// Allow and the walk judge a file by the path it resolves to and never enter a linked
/// directory, so a pattern that spells a link (whole, or as a literal leading segment) can
/// serve nothing; the human is told the resolved path to name instead. A link to a file
/// the built-in deny has a say over is left to `files allow`'s `builtin_denies` arms, which teach
/// it; `files deny` has none, so it refuses here. Nothing resolving into a protected directory
/// is ever taught, since the verb would refuse the remedy.
fn refuse_link_in_pattern(
    root: &Path,
    set: &ShareSet,
    pattern: &str,
    case_insensitive: bool,
    verb: &str,
    does: &str,
) -> Result<()> {
    let Ok(canonical_root) = canonicalize(root) else {
        return Ok(());
    };
    let mut end = 0;
    for segment in pattern.split('/') {
        if segment.contains(GLOB_METACHARACTERS) {
            break;
        }
        end += segment.len();
        let prefix = &pattern[..end];
        end += '/'.len_utf8();
        let link = root.join(prefix);
        if !fs::symlink_metadata(&link).is_ok_and(|meta| meta.file_type().is_symlink()) {
            continue;
        }
        let Some(canonical) = canonicalize(&link)
            .ok()
            .filter(|canonical| canonical.starts_with(&canonical_root))
        else {
            bail!(dead_link_sentence(&link, prefix));
        };
        let relative = canonical.strip_prefix(&canonical_root)?;
        let rest = &pattern[prefix.len()..];
        if relative.as_os_str().is_empty() {
            bail!(
                "`{prefix}` is a symlink to the share root; leave it off the pattern, or name everything with `**`."
            );
        }
        let relative = relative_text(relative);
        if let Some(head) = set.protected_head(&relative) {
            bail!(never_shared_sentence(pattern, &head, verb));
        }
        let resolved = shown_pattern(&relative);
        if canonical.is_dir() {
            if rest.is_empty() {
                bail!(
                    "`{prefix}` is a symlink to `{resolved}`; {does} `{resolved}/**`, or one file by its path."
                );
            }
            bail!(
                "`{prefix}` is a symlink to `{resolved}`; name the path through it as `{resolved}{rest}`."
            );
        }
        if !rest.is_empty() {
            bail!(
                "`{prefix}` is a symlink to the file `{resolved}`, so nothing is under it; nothing was written."
            );
        }
        match set.builtin_denies(pattern, case_insensitive)? {
            None => bail!(
                "`{prefix}` is a symlink to `{resolved}`; `.mesh files {verb} {resolved}` names that file."
            ),
            Some(_) if verb != "deny" => {}
            Some(BuiltinHit::ByText | BuiltinHit::ByResolution { .. }) => bail!(
                "`{prefix}` is a symlink to `{resolved}`, which the built-in deny already holds back; nothing to deny."
            ),
            Some(BuiltinHit::LinkNamedLikeASecret { .. }) => bail!(
                "`{prefix}` is a symlink to `{resolved}`; `.mesh files deny {resolved}` keeps that file back."
            ),
            Some(BuiltinHit::UnresolvableLink) => bail!(dead_link_sentence(&link, prefix)),
        }
    }
    Ok(())
}

/// A link that resolves to nothing under the root can serve no fetch, so no rule through
/// it can either: it dangles, or it lands outside the root.
fn dead_link_sentence(link: &Path, prefix: &str) -> String {
    if link.exists() {
        format!(
            "`{prefix}` is a symlink that leaves the share root, so no rule through it can share a file; nothing was written."
        )
    } else {
        format!(
            "`{prefix}` is a symlink to nothing, so no rule through it can share a file; nothing was written."
        )
    }
}

fn relative_text(relative: &Path) -> String {
    relative
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// The share root and where its two files live, with the configured inbox protected
/// whether or not a node is running; `None` before a snapshot names the root.
pub(super) fn share_locations(ctx: &RequestContext) -> Option<(PathBuf, ShareLocations)> {
    share_locations_of(&ctx.app)
}

/// `share_locations` read from the app's state, for a core.
pub(super) fn share_locations_of(app: &AppState) -> Option<(PathBuf, ShareLocations)> {
    app.mesh.share_locations(
        || app.config.mesh.fetch.inbox_dir(),
        |cache_dir| app.config.mesh.worker.work_root_in(cache_dir),
    )
}

/// The share root and the two share files, loaded; the verbs' one way in. Each verb
/// reads `refusal` itself, so the load's warning is not repeated here.
fn share_set_of(app: &AppState) -> Result<(PathBuf, ShareSet)> {
    let Some((root, locations)) = share_locations_of(app) else {
        bail!(SHARE_ROOT_UNKNOWN);
    };
    let (set, _warning) = ShareSet::load_quietly(locations);
    Ok((root, set))
}

/// `share_set_of` for a test that holds a request context.
#[cfg(all(test, unix))]
pub(super) fn share_set(ctx: &RequestContext) -> Result<(PathBuf, ShareSet)> {
    share_set_of(&ctx.app)
}

/// `share_set_of` for a mutation: the mesh gate first, so an unattended verb never prompts
/// about a node that is not there, then a refused file stops everything.
fn writable_share_set(app: &AppState) -> Result<(PathBuf, ShareSet, bool)> {
    live_runtime(app)?;
    let (root, set) = loaded_for_writing(app)?;
    let case_insensitive = root_case_of(app, &root)?.unwrap_or(false);
    Ok((root, set, case_insensitive))
}

/// `share_set_of` with a refused file stopping everything. A verb's core reads the files
/// again through this before it writes, since the copy a preview showed may be stale by
/// the time the human answers; otherwise its write would drop whatever changed while the
/// prompt was open.
fn loaded_for_writing(app: &AppState) -> Result<(PathBuf, ShareSet)> {
    let (root, set) = share_set_of(app)?;
    if let Some(refusal) = set.refusal() {
        return Err(refused_at_load(refusal, " Nothing was written."));
    }
    Ok((root, set))
}

/// Whether the share root folds case, as the rules must be judged: the node's memoised
/// probe while the mesh is on, which is an error when the probe failed, since the node
/// then serves nothing from the root and a verb that guessed would describe shares that
/// do not exist. While the mesh is off, the read-only hint, since the probe writes a
/// temp file into the root and nothing may touch the tree before the user consents to
/// serving it; `Ok(None)` when the hint cannot tell, for the caller to say so.
pub(super) fn root_case_of(app: &AppState, root: &Path) -> Result<Option<bool>> {
    match app.mesh.get() {
        Some(runtime) => runtime
            .serving()
            .case_insensitive_for(root)
            .map(Some)
            .ok_or_else(|| {
                anyhow!(
                    "The share root {} could not be probed, so you serve nothing from it; fix the directory's permissions and run `.mesh off` then `.mesh on`.",
                    root.display()
                )
            }),
        None => Ok(case_folding_hint(root)),
    }
}

/// A digest of `parts`, each prefixed with its length so no two lists of parts collide.
fn preview_token(parts: &[&str]) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.len().to_le_bytes());
        digest.update(part.as_bytes());
    }
    hex_lower(&digest.finalize())
}

/// Refuses a share-list change unless `consent` carries `token`, the digest of the share
/// files as they are now; one from an older preview means they changed since.
fn refuse_stale_preview(consent: &Consent, token: &str, verb: &str) -> Result<()> {
    match consent {
        Consent::Token(given) if given == token => Ok(()),
        _ => bail!(
            "The share list changed while the prompt was open; run `.mesh files {verb}` again."
        ),
    }
}

/// What `.mesh files allow`, `deny` and `unshare` show before they write: `confirm` for
/// a screen, and the lines the REPL prints one by one around its prompt.
pub(crate) struct SharePreview {
    pub(crate) confirm: Confirm,
    /// Asked before the change; `None` when it goes unasked.
    pub(crate) question: Option<String>,
    /// The scope the core is handed: the layer the intent named, so a workspace file
    /// that appears or goes while the prompt stands does not move the write.
    pub(crate) scope: WriteScope,
    matches_line: String,
    /// Said instead of the intent when the rule is in place already.
    held: Option<String>,
    intent: String,
    dry_run_intent: String,
}

impl SharePreview {
    fn new(
        matches: &Breadth,
        held: Option<String>,
        intent: String,
        dry_run_intent: String,
        question: Option<String>,
        token: String,
        scope: WriteScope,
    ) -> Self {
        let shown = held.as_deref().unwrap_or(&intent);
        Self {
            confirm: Confirm::Preview {
                text: NoticeText::default().peer(format!("{}\n{shown}", matches.line)),
                token,
            },
            question: question.filter(|_| held.is_none()),
            scope,
            matches_line: matches.line.clone(),
            held,
            intent,
            dry_run_intent,
        }
    }
}

/// Prints a share change's preview and asks its question; false when the change stops
/// there, as a rule already held, a dry run or a no does.
fn shown_and_agreed(
    ctx: &RequestContext,
    preview: &SharePreview,
    dry_run: bool,
    yes: bool,
) -> Result<bool> {
    out_path_text(&preview.matches_line);
    if let Some(held) = &preview.held {
        out_path_text(held);
        return Ok(false);
    }
    if dry_run {
        out_path_text(&preview.dry_run_intent);
        out_text(DRY_RUN_NOTHING_CHANGED);
        return Ok(false);
    }
    out_path_text(&preview.intent);
    if let Some(question) = &preview.question
        && !confirm_preview_or_flag(
            ctx.prompter.as_ref(),
            &preview.intent,
            question,
            "--yes",
            yes,
        )?
    {
        out_text(NOTHING_CHANGED);
        return Ok(false);
    }
    Ok(true)
}

fn text_outcome(text: NoticeText) -> CoreOutcome {
    CoreOutcome {
        text,
        warnings: Vec::new(),
    }
}

/// A result line printed byte for byte, since it carries a path or a share pattern.
fn path_outcome(line: String) -> CoreOutcome {
    text_outcome(NoticeText::default().peer(line))
}

/// What a core returns when the line that ended it is printed already, as a Ctrl-C
/// during the announce wait is.
fn nothing_more() -> CoreOutcome {
    text_outcome(NoticeText::default())
}

/// Where a mutation lands, taken before it is applied so `created` is truthful.
struct ShareTarget {
    layer: Layer,
    path: PathBuf,
    created: bool,
}

impl ShareTarget {
    fn of(set: &ShareSet, scope: WriteScope) -> Self {
        let layer = set.write_target(scope);
        let path = match layer {
            Layer::Global => set.locations().global.clone(),
            Layer::Workspace => set.locations().workspace.clone(),
        };
        Self {
            layer,
            path,
            created: layer == Layer::Workspace && !set.workspace_exists(),
        }
    }

    /// The announced layer as a scope `apply` cannot re-resolve, so a workspace file
    /// that appears while the prompt stands does not move the write.
    fn write_scope(&self) -> WriteScope {
        match self.layer {
            Layer::Global => WriteScope::Global,
            Layer::Workspace => WriteScope::Workspace,
        }
    }

    fn written_to(&self) -> String {
        let created = if self.created { " (created)" } else { "" };
        format!("{}{created}", self.path.display())
    }
}

struct Breadth {
    words: String,
    broad: bool,
    /// The line the verbs print before their intent.
    line: String,
}

/// How many files `pattern` reaches under the root, and whether that is broad enough to
/// confirm: `**` at the head, more than `BROAD_MATCH_LIMIT` files, or a walk that
/// stopped before it could tell.
fn describe_matches(
    set: &ShareSet,
    pattern: &str,
    root: &Path,
    case_insensitive: bool,
) -> Result<Breadth> {
    let count = set.count_matches(
        pattern,
        case_insensitive,
        DEFAULT_LIST_WALK_BOUND,
        BROAD_MATCH_LIMIT + 1,
    )?;
    let words = breadth_words(&count);
    Ok(Breadth {
        broad: is_broad_pattern(pattern) || count.files > BROAD_MATCH_LIMIT || count.truncated,
        line: format!(
            "`{pattern}` matches {words} file(s) under {}.",
            root.display()
        ),
        words,
    })
}

/// What a share pattern reaches under the root, counted as `.mesh files allow` counts
/// it, and the first of the files it reaches in path order.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ShareMatches {
    pub(crate) count: usize,
    pub(crate) bound: MatchBound,
    pub(crate) paths: Vec<String>,
}

/// How far a match count can be trusted, as `breadth_words` words it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MatchBound {
    Exact,
    /// At least `count`: the walk stopped at its bound before the cap.
    AtLeast,
    /// More than `count`, where the count stopped.
    MoreThan,
}

/// `pattern`'s matches with up to `sample` of their paths, read without writing anything.
/// A walk of the share root, so a screen loads it apart from the rest of its view.
pub(crate) fn share_matches(app: &AppState, pattern: &str, sample: usize) -> Result<ShareMatches> {
    let (root, set) = loaded_for_writing(app)?;
    let case_insensitive = root_case_of(app, &root)?.unwrap_or(false);
    let (count, paths) = set.sample_matches(
        pattern,
        case_insensitive,
        DEFAULT_LIST_WALK_BOUND,
        BROAD_MATCH_LIMIT + 1,
        sample,
    )?;
    let (count, bound) = if count.capped {
        (BROAD_MATCH_LIMIT, MatchBound::MoreThan)
    } else if count.truncated {
        (count.files, MatchBound::AtLeast)
    } else {
        (count.files, MatchBound::Exact)
    };
    Ok(ShareMatches {
        count,
        bound,
        paths,
    })
}

/// A walk that stopped at its bound before reaching the cap has seen a floor, not a
/// count, and must not claim the limit was passed.
pub(super) fn breadth_words(count: &MatchCount) -> String {
    if count.capped {
        format!("more than {BROAD_MATCH_LIMIT}")
    } else if count.truncated {
        format!("at least {}", count.files)
    } else {
        count.files.to_string()
    }
}

/// One entry whose text is exactly the pattern `files unshare` was given; `peer` is the allow
/// row's scope, so two allows for the same pattern read as distinct rows.
#[derive(Debug, PartialEq, Eq)]
struct ShareHolder {
    layer: Layer,
    kind: &'static str,
    peer: Option<String>,
}

/// Every entry whose text is exactly `pattern`, global first, in file order.
fn share_holders(set: &ShareSet, pattern: &str) -> Vec<ShareHolder> {
    set.entries()
        .into_iter()
        .filter_map(|entry| {
            let (kind, peer) = match entry.kind {
                RawKind::Allow {
                    pattern: held,
                    peer,
                } if held == pattern => ("allow", peer),
                RawKind::Deny { pattern: held } if held == pattern => ("deny", None),
                RawKind::Override { path } if path == pattern => ("override", None),
                _ => return None,
            };
            Some(ShareHolder {
                layer: entry.layer,
                kind,
                peer,
            })
        })
        .collect()
}

fn layer_holds(set: &ShareSet, layer: Layer, kind: &RawKind) -> bool {
    set.entries()
        .iter()
        .any(|entry| entry.layer == layer && entry.kind == *kind)
}

/// `allow`, `allow and override`, `allow, deny and override`; a kind held twice is
/// named once.
fn kind_list(holders: &[&ShareHolder]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for holder in holders {
        if !names.contains(&holder.kind) {
            names.push(holder.kind);
        }
    }
    match names.split_last() {
        None => String::new(),
        Some((last, [])) => (*last).to_string(),
        Some((last, head)) => format!("{} and {last}", head.join(", ")),
    }
}

fn intent_verb(dry_run: bool) -> &'static str {
    if dry_run { "Would" } else { "Will" }
}

fn share_audience(peer: Option<&str>) -> String {
    match peer {
        None => "every trusted session".to_string(),
        Some(peer) => format!("user or session {}", short(peer)),
    }
}

#[cfg(test)]
mod tests;
