use super::*;
use crate::mesh::access::ACCESS_REASON_MAX_CHARS;

pub(super) const FETCH_REFUSAL_TAIL: &str = "Nothing is fetched from a session you do not trust.";
pub(super) const LIST_REFUSAL_TAIL: &str = "No listing is asked of a session you do not trust.";
/// Above this many matching files a share pattern is confirmed before it is written.
pub(super) const BROAD_MATCH_LIMIT: usize = 100;
/// The longest one-off grant `.mesh files grant --for` writes; anything longer is a standing
/// allow rule, which `.mesh files list` lists and `.mesh files unshare` takes back.
const GRANT_FOR_MAX: Duration = Duration::from_secs(30 * 24 * 60 * 60);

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
    let destination = destination_hash(ctx, &args.destination)?;
    let runtime = live(ctx)?;
    let Some(contact) = heard_or_asked(
        &runtime,
        &destination,
        &request_refusal_tail(&destination, None),
        abort_signal,
    )
    .await?
    else {
        return Ok(());
    };
    // The unblock is named only for a row this command did not have to ask for: one it
    // asked for may not be the identity the user had in mind.
    let trusted = trusted_or_refused(&runtime, &destination, &contact, |verdict| {
        let blocked = !contact.asked && verdict.rule == Rule::IdentityBlocked;
        request_refusal_tail(
            &destination,
            blocked.then_some(contact.peer.identity_hash.as_str()),
        )
    })?;
    let reason = args.reason.as_deref().unwrap_or("");
    // The id is only for the check; the send mints its own.
    let id = uuid::Uuid::new_v4().simple().to_string();
    let valid = match validate_access(&id, args.paths, reason) {
        Ok(valid) => valid,
        Err("a path is not a wire path") => bail!(REQUEST_NOT_A_WIRE_PATH),
        Err(rule) => bail!(AccessError::Invalid(rule).to_string()),
    };
    let question = format!(
        "Ask {} for {} path(s): {}?",
        short(&destination),
        valid.paths.len(),
        valid.paths.join(", ")
    );
    if !confirm_or_flag(ctx.prompter.as_ref(), &question, "--yes", args.yes)? {
        MeshOutput.say("Nothing was sent.");
        return Ok(());
    }
    send_request(
        ctx,
        abort_signal,
        &runtime,
        trusted,
        contact.asked,
        &valid,
        reason,
    )
    .await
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
/// contact gate; prints the outcome. `asked` says the command just asked the mesh for the
/// unheard peer, which makes the link a first contact.
async fn send_request(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    runtime: &MeshRuntime,
    trusted: TrustedContact,
    asked: bool,
    valid: &ValidAccess,
    reason: &str,
) -> Result<()> {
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
            MeshOutput.say("Request interrupted; nothing was sent.");
            return Ok(());
        }
    };
    let d8 = short(destination);
    MeshOutput.say(format!(
        "{ASKING_LEAD}{}{REQUEST_PROGRESS_FOR}{}{REQUEST_PROGRESS_TAIL}",
        short(destination),
        valid.paths.len()
    ));
    result_follows();
    // The send runs as its own task so a late interrupt ends only the wait: the request
    // may already be with the peer, and the task still settles an inline answer (a grant
    // remembered, a refusal's correlation and claim dropped) or leaves the correlation
    // open for a decision that comes later.
    let mesh = Arc::clone(&ctx.app.mesh);
    let (to, paths, why) = (
        destination.to_string(),
        valid.paths.clone(),
        reason.to_string(),
    );
    // The request runs on its own task, which does not inherit the command's progress
    // or output sink, so it is given both.
    let output = OUTPUT.try_with(Arc::clone).ok();
    let mut handle = tokio::spawn(with_output_of_caller(
        output,
        crate::mesh::with_progress(Arc::new(out_path_text), async move {
            mesh.request_access(&to, &paths, &why, Some((trusted, route)))
                .await
        }),
    ));
    let joined = tokio::select! {
        joined = &mut handle => joined,
        _ = wait_user_interrupt(Some(abort_signal)) => {
            MeshOutput.say(format!(
                "Request interrupted; it may still reach {d8}. If it does, the decision arrives as an idle line; .mesh messaging inbox lists it."
            ));
            return Ok(());
        }
    };
    let Ok(outcome) = joined else {
        bail!(
            "The access request to {d8} stopped before it could finish; nothing more is known about it. `.mesh files requests` and `.mesh messaging inbox` show what reached you; try `.mesh files request` again."
        );
    };
    match outcome {
        Ok(outcome) => out_path_text(&request_outcome_line(
            &outcome,
            destination,
            &valid.paths,
            live_prefix(),
        )),
        Err(err) => {
            return Err(quoted_access_failure(
                err,
                destination,
                &runtime.who_at(destination).to_string(),
            ));
        }
    }
    Ok(())
}

pub(crate) const REQUEST_PROGRESS_FOR: &str = " for ";
pub(crate) const REQUEST_PROGRESS_TAIL: &str = " path(s); Ctrl-C cancels...";
pub(crate) const REQUEST_UNREACHABLE_TAIL: &str =
    "Try again in a minute; nothing was sent. `.mesh people list` shows when it was last heard.";

/// The line `.mesh files request` ends with. A grant names a path, so the line is printed
/// byte for byte and its hints are rendered in `prefix` here.
fn request_outcome_line(
    outcome: &AccessRequestOutcome,
    destination: &str,
    paths: &[String],
    prefix: CommandPrefix,
) -> String {
    let id8 = short(&outcome.id);
    let d8 = short(destination);
    let decision_arrives = prefix
        .render_hints("(the decision arrives as an idle line; .mesh messaging inbox lists it)");
    match &outcome.status {
        AccessOutcome::Pending => match (outcome.via, outcome.departed) {
            (PeerVia::Direct, _) => format!("request {id8} to {d8}: pending {decision_arrives}"),
            (PeerVia::StoreAndForward, Some(departed)) => format!(
                "request {id8} to {d8}: pending; {} {decision_arrives}",
                held_sentence(d8, departed, SystemTime::now())
            ),
            (PeerVia::StoreAndForward, None) => format!(
                "request {id8} to {d8}: pending; no answer over the connection, so a mailbox server holds it until {d8} fetches it {decision_arrives}"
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
            format!("request {id8} to {d8}: {until}: {fetch} {d8} {first}{others}")
        }
        AccessOutcome::Refused(AccessRefusal::Duplicate) => format!(
            "request {id8} to {d8}: refused: this request is already waiting with {d8}; wait for its decision (it arrives as an idle line)."
        ),
        AccessOutcome::Refused(AccessRefusal::TooManyPending) => format!(
            "request {id8} to {d8}: refused: {d8} holds as many of your requests as it allows; wait for a decision on one, then ask again."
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
    let runtime = live(ctx)?;
    let Some(Contact {
        peer: record,
        asked,
    }) = peer_for_contact(&runtime, &destination, FETCH_REFUSAL_TAIL, abort_signal).await?
    else {
        return Ok(());
    };
    let shown = shown_pattern(&args.path);
    let peer = short(&destination);
    let who = runtime.who_at(&destination).to_string();
    let named = with_hash(&who, &destination);
    if let Some(reason) = spent_attachment(
        runtime.memory(),
        &destination,
        &record.identity_hash,
        &args.path,
        SystemTime::now(),
    ) {
        return Err(QuotingError::wrap(
            not_shared_refusal(&named, peer, &shown, &args.path, &reason).then(
                NoticeText::from_template(
                    FETCH_ANSWERED_LOCALLY_TEMPLATE,
                    &[],
                    &[("peer", &named)],
                ),
            ),
        ));
    }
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
            out_path_text(&format!(
                "Fetch of `{shown}` interrupted; nothing was staged."
            ));
            return Ok(());
        }
    };
    out_path_text(&format!(
        "{FETCH_PROGRESS_LEAD}{shown}{FETCH_PROGRESS_FROM}{named}{FETCH_PROGRESS_WAIT}{}{FETCH_PROGRESS_TAIL}",
        FILE_FETCH_REQUEST_TIMEOUT.as_secs()
    ));
    result_follows();
    let outcome = tokio::select! {
        outcome = runtime.fetch_file(route, &args.path, args.if_sha256) => outcome,
        _ = wait_user_interrupt(Some(abort_signal)) => {
            out_path_text(&format!("Fetch of `{shown}` interrupted; nothing was staged."));
            return Ok(());
        }
    };
    match outcome {
        Ok(Fetched::Staged { path, size, sha256 }) => {
            out_path_text(&format!(
                "Staged `{shown}` from {named}: {size} bytes, sha256 {}, at {}.",
                hex_lower(&sha256),
                path.display()
            ));
            MeshOutput.say(
                "The file is that session's; move it into the tree yourself if you want it there.",
            );
        }
        Ok(Fetched::NotModified { .. }) => out_path_text(&format!(
            "That session's copy of `{shown}` still has the sha256 you hold; nothing was fetched."
        )),
        Ok(Fetched::NotShared) => {
            let reason = not_shared_reason(
                runtime.memory(),
                &destination,
                &record.identity_hash,
                &args.path,
                SystemTime::now(),
            );
            return Err(QuotingError::wrap(not_shared_refusal(
                &named, peer, &shown, &args.path, &reason,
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
                &args.path,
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
            return Err(undelivered_refusal(&named, peer, &shown, &args.path, &err));
        }
        Err(FileShareError::Transport(RequestError::LinkDropped)) => {
            return Err(fetch_link_dropped_failure(
                &named,
                &typed_session(&args.destination, &destination),
                &shown,
                &args.path,
            ));
        }
        Err(err) => return Err(quoted_fetch_failure(err, &who)),
    }
    Ok(())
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
    if force && peer.is_some() {
        bail!(
            "`--force` lifts the built-in deny for every user or session whose allow names `{pattern}`, so it cannot be scoped with `--peer`; drop `--peer` (every trusted session with a matching allow will see the file)."
        );
    }
    if let Some(destination) = canonical_hash(&pattern) {
        bail!(
            "`.mesh files allow` takes a file pattern, not a session; to trust the session {} run `.mesh access trust session {destination}`, or scope a share to it with `--peer {destination}`.",
            short(&destination)
        );
    }
    refuse_protected_directory_pattern(ctx, &pattern, "allow")?;
    refuse_directory_pattern(&pattern, "share what is under it with")?;
    validate_pattern(&pattern)?;
    let peer = peer
        .as_deref()
        .map(|peer| peer_hash(ctx, peer))
        .transpose()?;
    if force {
        validate_override(&pattern)?;
    }
    let (root, mut set, case_insensitive) = writable_share_set(ctx)?;
    if let Some(head) = set.protected_head(&pattern) {
        bail!(never_shared_sentence(&pattern, &head, "allow"));
    }
    refuse_link_in_pattern(
        &root,
        &set,
        &pattern,
        case_insensitive,
        "allow",
        "share what is under it with",
    )?;
    refuse_existing_directory(&root, &pattern, "share what is under it with")?;
    let target = ShareTarget::of(&set, scope);
    refuse_symlink(&target.path)?;
    if force {
        if target.layer == Layer::Workspace {
            bail!(
                "Overrides are honoured from the global share file only, so `--force` cannot be written to {}; pass `--global`.",
                set.locations().workspace.display()
            );
        }
        match set.builtin_denies(&pattern, case_insensitive)? {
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
                bail!(dead_link_sentence(&root.join(&pattern), &pattern))
            }
            None => bail!(
                "`{pattern}` is not under the built-in deny, so there is nothing for `--force` to lift; drop `--force`."
            ),
        }
    } else if !pattern.contains(GLOB_METACHARACTERS) {
        match set.builtin_denies(&pattern, case_insensitive)? {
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
                bail!(dead_link_sentence(&root.join(&pattern), &pattern))
            }
            None => {}
        }
    }
    let matches = describe_matches(&set, &pattern, &root, case_insensitive)?;
    let audience = share_audience(peer.as_deref());
    let already = format!(
        "`{pattern}` is already allowed for {audience} in {}; nothing was changed.",
        target.path.display()
    );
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
    if held {
        out_path_text(&already);
        return Ok(());
    }
    let lift = if force {
        ", and an override lifting the built-in deny for it"
    } else {
        ""
    };
    let intent = format!(
        "{} write to {}: allow `{pattern}` for {audience}{lift}.",
        intent_verb(dry_run),
        target.written_to()
    );
    out_path_text(&intent);
    if dry_run {
        out_text(DRY_RUN_NOTHING_CHANGED);
        return Ok(());
    }
    if matches.broad {
        let question = format!(
            "Share {} files matching `{pattern}` with {audience}?",
            matches.words
        );
        if !confirm_preview_or_flag(ctx.prompter.as_ref(), &intent, &question, "--yes", yes)? {
            out_text(NOTHING_CHANGED);
            return Ok(());
        }
        set = loaded_for_writing(ctx)?.1;
    }
    let mut changed = set
        .apply(
            Mutation::Allow {
                pattern: pattern.clone(),
                peer,
            },
            target.write_scope(),
        )
        .map_err(quoted_share_write)?
        .changed;
    if force {
        changed |= set
            .apply(
                Mutation::Override {
                    path: pattern.clone(),
                },
                target.write_scope(),
            )
            .map_err(quoted_share_write)?
            .changed;
    }
    if !changed {
        out_path_text(&already);
        return Ok(());
    }
    out_path_text(&format!(
        "Allowed `{pattern}` for {audience}; written to {}.",
        target.written_to()
    ));
    if force {
        out_path_text(&format!(
            "The built-in deny for `{pattern}` is lifted by an override in the same file."
        ));
    }
    Ok(())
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
    if let Some(destination) = canonical_hash(&pattern) {
        bail!(
            "`.mesh files deny` takes a file pattern, not a session; to refuse the session {} run `.mesh access block session {destination}`.",
            short(&destination)
        );
    }
    refuse_protected_directory_pattern(ctx, &pattern, "deny")?;
    refuse_directory_pattern(&pattern, "keep what is under it back with")?;
    validate_pattern(&pattern)?;
    let (root, mut set, case_insensitive) = writable_share_set(ctx)?;
    if let Some(head) = set.protected_head(&pattern) {
        bail!(never_shared_sentence(&pattern, &head, "deny"));
    }
    refuse_link_in_pattern(
        &root,
        &set,
        &pattern,
        case_insensitive,
        "deny",
        "keep what is under it back with",
    )?;
    refuse_existing_directory(&root, &pattern, "keep what is under it back with")?;
    let target = ShareTarget::of(&set, scope);
    refuse_symlink(&target.path)?;
    let matches = describe_matches(&set, &pattern, &root, case_insensitive)?;
    let already = format!(
        "`{pattern}` is already denied to every session in {}; nothing was changed.",
        target.path.display()
    );
    if layer_holds(
        &set,
        target.layer,
        &RawKind::Deny {
            pattern: pattern.clone(),
        },
    ) {
        out_path_text(&already);
        return Ok(());
    }
    let intent = format!(
        "{} write to {}: deny `{pattern}` to every session.",
        intent_verb(dry_run),
        target.written_to()
    );
    out_path_text(&intent);
    if dry_run {
        out_text(DRY_RUN_NOTHING_CHANGED);
        return Ok(());
    }
    if matches.broad {
        let question = format!(
            "Deny {} files matching `{pattern}` to every session?",
            matches.words
        );
        if !confirm_preview_or_flag(ctx.prompter.as_ref(), &intent, &question, "--yes", yes)? {
            out_text(NOTHING_CHANGED);
            return Ok(());
        }
        set = loaded_for_writing(ctx)?.1;
    }
    let applied = set
        .apply(
            Mutation::Deny {
                pattern: pattern.clone(),
            },
            target.write_scope(),
        )
        .map_err(quoted_share_write)?;
    if applied.changed {
        out_path_text(&format!(
            "Denied `{pattern}` to every session; written to {}.",
            target.written_to()
        ));
    } else {
        out_path_text(&already);
    }
    Ok(())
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
    refuse_directory_pattern(&pattern, "name what is under it with")?;
    validate_pattern(&pattern)?;
    let (root, mut set, case_insensitive) = writable_share_set(ctx)?;
    let locations = set.locations().clone();
    let path_of = |layer: Layer| match layer {
        Layer::Global => locations.global.display(),
        Layer::Workspace => locations.workspace.display(),
    };
    let flag_of = |layer: Layer| match layer {
        Layer::Global => "--global",
        Layer::Workspace => "--workspace",
    };
    let holders = share_holders(&set, &pattern);
    let mut targets: Vec<(Layer, Vec<&ShareHolder>)> = [Layer::Global, Layer::Workspace]
        .into_iter()
        .filter_map(|layer| {
            let held: Vec<&ShareHolder> = holders
                .iter()
                .filter(|holder| holder.layer == layer)
                .collect();
            (!held.is_empty()).then_some((layer, held))
        })
        .collect();
    let Some((first_layer, first_held)) = targets.first().cloned() else {
        return Err(no_share_rule(
            &pattern,
            path_of(Layer::Global),
            path_of(Layer::Workspace),
        ));
    };
    match scope {
        WriteScope::Global | WriteScope::Workspace => {
            let picked = match scope {
                WriteScope::Workspace => Layer::Workspace,
                _ => Layer::Global,
            };
            if !targets.iter().any(|(held, _)| *held == picked) {
                return Err(held_elsewhere(
                    &pattern,
                    &path_of(first_layer).to_string(),
                    &kind_list(&first_held),
                    NoticeText::default()
                        .frame(", not by ")
                        .peer(path_of(picked).to_string()),
                    flag_of(first_layer),
                ));
            }
            targets.retain(|(held, _)| *held == picked);
        }
        WriteScope::Auto => {
            let reach = set.write_target(WriteScope::Auto);
            if !targets.iter().any(|(held, _)| *held == reach) {
                return Err(held_elsewhere(
                    &pattern,
                    &path_of(first_layer).to_string(),
                    &kind_list(&first_held),
                    NoticeText::default()
                        .frame("; without a flag `.mesh files unshare` edits ")
                        .peer(path_of(reach).to_string())
                        .frame(", which does not hold it"),
                    flag_of(first_layer),
                ));
            }
        }
    }
    for (layer, _) in &targets {
        refuse_symlink(match layer {
            Layer::Global => &locations.global,
            Layer::Workspace => &locations.workspace,
        })?;
    }
    let total: usize = targets.iter().map(|(_, held)| held.len()).sum();
    let matches = describe_matches(&set, &pattern, &root, case_insensitive)?;
    let mut shown = Vec::new();
    if total > 1 {
        shown.push(format!("`{pattern}` is held by:"));
        let namer = ctx.app.mesh.namer();
        for (layer, held) in &targets {
            for holder in held {
                let scope = match &holder.peer {
                    None if holder.kind == "allow" => " (every trusted session)".to_string(),
                    None => String::new(),
                    Some(hash) if is_canonical_peer(hash) => {
                        format!(
                            " (only {})",
                            rule_peer_name(&namer, hash, &|hash: &str| {
                                ctx.app.mesh.identity_at(hash)
                            })
                        )
                    }
                    Some(text) => {
                        format!(" (scoped to no user or session: `{}`)", shown_pattern(text))
                    }
                };
                shown.push(format!("  {}{scope} in {}", holder.kind, path_of(*layer)));
            }
        }
    }
    for (layer, held) in &targets {
        shown.push(format!(
            "{} remove the {} for `{pattern}` from {}.",
            intent_verb(dry_run),
            kind_list(held),
            path_of(*layer)
        ));
    }
    let shown = shown.join("\n");
    out_path_text(&shown);
    if dry_run {
        out_text(DRY_RUN_NOTHING_CHANGED);
        return Ok(());
    }
    if total > 1 || matches.broad {
        let breadth = if matches.broad {
            format!(" ({} files)", matches.words)
        } else {
            String::new()
        };
        let question = match targets.as_slice() {
            [(layer, held)] if total == 1 => format!(
                "Remove the {} for `{pattern}`{breadth} from {}?",
                kind_list(held),
                path_of(*layer)
            ),
            _ => format!("Remove all {total} rules for `{pattern}`{breadth}?"),
        };
        if !confirm_preview_or_flag(ctx.prompter.as_ref(), &shown, &question, "--yes", yes)? {
            out_text(NOTHING_CHANGED);
            return Ok(());
        }
        set = loaded_for_writing(ctx)?.1;
        if share_holders(&set, &pattern) != holders {
            bail!(
                "The share list changed while the prompt was open; run `.mesh files unshare` again."
            );
        }
    }
    for (layer, held) in &targets {
        let scope = match layer {
            Layer::Global => WriteScope::Global,
            Layer::Workspace => WriteScope::Workspace,
        };
        set.apply(
            Mutation::Unshare {
                pattern: pattern.clone(),
            },
            scope,
        )
        .map_err(quoted_share_write)?;
        out_path_text(&format!(
            "Removed the {} for `{pattern}` from {}.",
            kind_list(held),
            path_of(*layer)
        ));
    }
    Ok(())
}

/// `.mesh files list`: bare or with `--peer` / `--effective`, your own share rules and
/// what they share; with a session, the files that session shares with you, asked live.
pub(super) async fn files_list(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "files", "list")?;
    let Some(token) = args.positional.first() else {
        if args.prefix.is_some() || args.next.is_some() {
            bail!(
                "`--prefix` and `--next` narrow what a session shares with you: run `.mesh files list <session> --prefix <path>`. Nothing was listed."
            );
        }
        return shares(ctx, &args);
    };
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
    list_remote(
        ctx,
        abort_signal,
        token,
        args.prefix.as_deref(),
        args.next.as_deref(),
    )
    .await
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
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    token: &str,
    prefix: Option<&str>,
    cursor: Option<&str>,
) -> Result<()> {
    let destination = destination_hash(ctx, token)?;
    let runtime = live(ctx)?;
    let Some(Contact {
        peer: record,
        asked,
    }) = peer_for_contact(&runtime, &destination, LIST_REFUSAL_TAIL, abort_signal).await?
    else {
        return Ok(());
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
            out_text("Listing interrupted; nothing was listed.");
            return Ok(());
        }
    };
    let progress = NoticeText::from_template(LIST_PROGRESS_TEMPLATE, &[], &[("named", &named)]);
    MeshOutput.say(progress);
    result_follows();
    let outcome = tokio::select! {
        outcome = runtime.list_shares(route, prefix, cursor) => outcome,
        _ = wait_user_interrupt(Some(abort_signal)) => {
            out_text("Listing interrupted; nothing was listed.");
            return Ok(());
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
            let mut retry = NoticeText::from(format!(
                ".mesh files list {}",
                typed_session(token, &destination)
            ));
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
    let spelled = typed_session(token, &destination);
    MeshOutput.say(listed_page(&page, &named, &spelled, prefix));
    Ok(())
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

/// `.mesh files list` without a session: the rules as the two files hold them, or with
/// `--effective` the files they resolve to under the root with the verdict a fetch of each
/// would get. Inspection only, so it works while the mesh is off and never prints a file's
/// contents. `--all` widens `--effective` to every file under the root, whether an allow
/// names it or not.
pub(super) fn shares(ctx: &RequestContext, args: &MutationArgs) -> Result<()> {
    if args.all && !args.effective {
        bail!("`--all` works with `--effective`: run `.mesh files list --effective --all`.");
    }
    let peer = args
        .peer
        .as_deref()
        .map(|peer| peer_hash(ctx, peer))
        .transpose()?;
    let (root, set) = share_set(ctx)?;
    if let Some(refusal) = set.refusal() {
        err_path_text(&shown_refusal(refusal));
        out_text("Nothing is shared until it is fixed.");
        return Ok(());
    }
    let peer_ref = match peer.as_deref() {
        Some(hash) => PeerRef {
            identity: hash,
            destination: hash,
        },
        None => PeerRef::unscoped(),
    };
    let text = if args.effective {
        let case = root_case(ctx, &root)?;
        if let Err(err) = set.rules(&peer_ref, case.unwrap_or(false)) {
            err_path_text(&shown_refusal(&format!("{err:#}")));
            return Ok(());
        }
        render_effective_shares(
            &set,
            &peer_ref,
            &share_audience(peer.as_deref()),
            &root,
            case,
            args.all,
            DEFAULT_LIST_WALK_BOUND,
        )
    } else {
        render_share_rules(
            &set,
            &peer_ref,
            peer.as_deref(),
            &ctx.app.mesh.namer(),
            &|hash: &str| ctx.app.mesh.identity_at(hash),
            ctx.command_prefix(),
        )
    };
    out_path_text(&text);
    Ok(())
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
        let question = request_question(&who, record, now);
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
            REQUEST_GRANT_ONCE => grant_request(ctx, runtime, record, None, None).await?,
            REQUEST_GRANT_STANDING => {
                grant_request(ctx, runtime, record, Some(WriteScope::Auto), None).await?;
            }
            REQUEST_REFUSE => refuse_request(ctx, record).await?,
            _ => {}
        }
    }
    Ok(())
}

fn request_question(who: &Who, record: &InboundRecord, now: SystemTime) -> String {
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
    let (_, set) = share_set(ctx)?;
    let share_file = ShareTarget::of(&set, WriteScope::Auto).written_to();
    let reason = match peer_line(Some(&record.reason), ACCESS_REASON_MAX_CHARS) {
        Some(reason) => format!("Reason: \"{reason}\""),
        None => "No reason.".to_string(),
    };
    Ok([
        format!("Paths asked for: {}.", listed_paths(&record.paths)),
        reason,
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
    ]
    .join("\n"))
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
    let runtime = live(ctx)?;
    let now = SystemTime::now();
    ctx.app.mesh.sweep_expired_pending(now);
    let record = open_access_request(ctx, id, now)?;
    grant_request(
        ctx,
        &runtime,
        &record,
        args.standing.then_some(scope),
        args.for_,
    )
    .await
}

/// What `.mesh files grant` does once the request is found: `standing` names the share
/// file an allow rule goes to, and `ttl` bounds a one-off grant otherwise.
async fn grant_request(
    ctx: &RequestContext,
    runtime: &MeshRuntime,
    record: &InboundRecord,
    standing: Option<WriteScope>,
    ttl: Option<Duration>,
) -> Result<()> {
    let id = &record.id;
    refuse_unservable(ctx, runtime, id, record)?;
    let target = standing
        .map(|scope| loaded_for_writing(ctx).map(|(_, set)| ShareTarget::of(&set, scope)))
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
            out_path_text(&format!(
                "Paths asked for: {}.",
                listed_paths(&record.paths)
            ));
            GrantKind::OneOff { ttl }
        }
    };
    MeshOutput.say(sending_notice(
        &ctx.app
            .mesh
            .who(&record.peer_identity, &record.peer_destination),
        &record.peer_destination,
    ));
    result_follows();
    let report = ctx
        .app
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
    out_text(&format!(
        "Granted {}: {} for {}{tail} (via {}).",
        short(&report.id),
        plural(report.path_count, "path", "paths"),
        short(&report.peer_destination),
        via_text(report.via)
    ));
    Ok(())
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
    live(ctx)?;
    let now = SystemTime::now();
    ctx.app.mesh.sweep_expired_pending(now);
    let record = open_access_request(ctx, id, now)?;
    refuse_request(ctx, &record).await
}

async fn refuse_request(ctx: &RequestContext, record: &InboundRecord) -> Result<()> {
    let id = &record.id;
    MeshOutput.say(sending_notice(
        &ctx.app
            .mesh
            .who(&record.peer_identity, &record.peer_destination),
        &record.peer_destination,
    ));
    result_follows();
    let report = ctx.app.mesh.access().refuse(id).await?;
    out_text(&format!(
        "Refused {}: {} for {} (via {}).",
        short(&report.id),
        plural(report.path_count, "path", "paths"),
        short(&report.peer_destination),
        via_text(report.via)
    ));
    Ok(())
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
    let id = &pending_id(ctx, id, now)?;
    let record = match ctx.app.mesh.inbound_store() {
        Some(store) => store.get(id)?,
        None => None,
    };
    match record {
        Some(record) if record.is_expired(now) => Err(no_open_access_request(id)),
        Some(record) if record.kind == InboundKind::Question => {
            Err(question_not_an_access_request(id))
        }
        Some(record) => Ok(record),
        None if ctx.app.mesh.correlations().get(id).is_some() => Err(asked_by_this_node(id)),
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
    ctx: &RequestContext,
    runtime: &MeshRuntime,
    id: &str,
    record: &InboundRecord,
) -> Result<()> {
    let (root, set) = share_set(ctx)?;
    if let Some(refusal) = set.refusal() {
        return Err(refused_at_load(refusal, " Nothing was sent."));
    }
    let case_insensitive = root_case(ctx, &root)?.unwrap_or(false);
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
fn refuse_protected_directory_pattern(
    ctx: &RequestContext,
    pattern: &str,
    verb: &str,
) -> Result<()> {
    if !pattern.ends_with('/') {
        return Ok(());
    }
    let dir = pattern.trim_end_matches('/');
    let protected = match share_locations(ctx) {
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
    ctx.share_locations()
}

/// The share root and the two share files, loaded; the verbs' one way in. Each verb
/// reads `refusal` itself, so the load's warning is not repeated here.
pub(super) fn share_set(ctx: &RequestContext) -> Result<(PathBuf, ShareSet)> {
    let Some((root, locations)) = share_locations(ctx) else {
        bail!(SHARE_ROOT_UNKNOWN);
    };
    let (set, _warning) = ShareSet::load_quietly(locations);
    Ok((root, set))
}

/// `share_set` for a mutation: the mesh gate first, so an unattended verb never prompts
/// about a node that is not there, then a refused file stops everything.
fn writable_share_set(ctx: &RequestContext) -> Result<(PathBuf, ShareSet, bool)> {
    live(ctx)?;
    let (root, set) = loaded_for_writing(ctx)?;
    let case_insensitive = root_case(ctx, &root)?.unwrap_or(false);
    Ok((root, set, case_insensitive))
}

/// `share_set` with a refused file stopping everything. A verb that asked a question
/// reads the files again through this before it writes, since the copy it showed may be
/// stale by the time the human answers; otherwise its write would drop whatever changed
/// while the prompt was open.
fn loaded_for_writing(ctx: &RequestContext) -> Result<(PathBuf, ShareSet)> {
    let (root, set) = share_set(ctx)?;
    if let Some(refusal) = set.refusal() {
        return Err(refused_at_load(refusal, " Nothing was written."));
    }
    Ok((root, set))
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
}

/// Prints how many files `pattern` reaches under the root and says whether that is broad
/// enough to confirm: `**` at the head, more than `BROAD_MATCH_LIMIT` files, or a walk
/// that stopped before it could tell.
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
    out_path_text(&format!(
        "`{pattern}` matches {words} file(s) under {}.",
        root.display()
    ));
    Ok(Breadth {
        broad: is_broad_pattern(pattern) || count.files > BROAD_MATCH_LIMIT || count.truncated,
        words,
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
