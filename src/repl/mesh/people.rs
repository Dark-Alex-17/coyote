use super::*;

pub(super) const STATUS_REFUSAL_TAIL: &str = "Status is only requested from sessions you trust.";

pub(super) const INFO_REFUSAL_TAIL: &str = "You are not asking the mesh about a session you blocked and have not heard; `.mesh access unblock session <who>` lifts the block.";

pub(super) async fn peers(ctx: &RequestContext) -> Result<()> {
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome(people_list_core(&cx).await?);
    Ok(())
}

/// `.mesh people list`: every heard session and marked trust record as a table, or, when
/// there is none and nothing can be heard, the note that says why.
async fn people_list_core(cx: &CoreCx<'_>) -> Result<CoreOutcome> {
    let runtime = core_live(cx)?;
    let mut records = runtime.listed_peers();
    records.sort_by_key(|peer| std::cmp::Reverse(peer.last_seen));
    let sessions = runtime.registered_sessions();
    let namer = runtime.namer();
    let hashes: Vec<_> = records.iter().filter_map(listed_destination).collect();
    let routed = runtime.routed(&hashes).await;
    let now = SystemTime::now();
    let trust = runtime.trust();
    let facts: Vec<PeerFacts> = records
        .iter()
        .map(|peer| PeerFacts::of(&runtime, peer, &sessions, &trust, &routed))
        .collect();
    let heard: Vec<String> = records
        .iter()
        .map(|peer| peer.destination_hash.clone())
        .collect();
    let trust_records = trust.records();
    let mut rows: Vec<PeerRow> = records
        .iter()
        .zip(facts)
        .map(|(peer, facts)| {
            let standing = trust.identity_standing(&peer.identity_hash);
            let mark = key_change_mark(peer, &trust_records, standing_grants_all(standing));
            let heard = HeardFacts {
                no_route: !facts.reachable,
                own_gone: facts.own_gone,
                claimed_only: facts.claimed_only,
                hops: facts.hops,
            };
            PeerRow::Heard(peer.clone(), facts.trust_label, mark, heard)
        })
        .collect();
    let successors: Vec<(String, &PeerRecord)> = records
        .iter()
        .filter_map(|peer| {
            let name_hash = decode_name_hash(&peer.name_hash)?;
            Some(
                trust
                    .binding_conflicts(&peer.identity_hash, &name_hash)
                    .into_iter()
                    .map(move |conflict| (conflict.destination_hash, peer)),
            )
        })
        .flatten()
        .collect();
    rows.extend(unheard_rows(
        trust_records,
        &heard,
        &successors,
        |record| unheard_label(&trust, record),
        |identity| grants_all(&trust, identity),
    ));
    let prefix = live_prefix();
    if rows.is_empty()
        && let Some(note) = runtime.silent_lan_note_now(now).await
    {
        // Nobody heard, no peer on disk and no relay: the empty list says why it may be.
        return Ok(outcome_of(note));
    }
    Ok(outcome_of(render_peers(&rows, &namer, now, prefix)))
}

/// Prints what a core reports: its text, then each warning on stderr. An empty text is
/// a core that has nothing to add to what it printed on the way, so no blank line shows.
fn say_outcome(outcome: CoreOutcome) {
    if outcome.text != NoticeText::default() {
        MeshOutput.say(outcome.text);
    }
    for warning in outcome.warnings {
        MeshOutput.warn(warning);
    }
}

fn outcome_of(text: impl Into<NoticeText>) -> CoreOutcome {
    CoreOutcome {
        text: text.into(),
        warnings: Vec::new(),
    }
}

/// The running node a core acts on, refused with `MESH_OFF` as `live` refuses it.
fn core_live(cx: &CoreCx<'_>) -> Result<Arc<MeshRuntime>> {
    match cx.app.mesh.get() {
        Some(runtime) => Ok(runtime),
        None => bail!(MESH_OFF),
    }
}

/// The trust column for a record no heard peer announces from: the store's verdict for the
/// identity it is bound to, so a stale record of a since-blocked identity reads
/// `blocked (user)`.
pub(super) fn unheard_label(trust: &TrustStore, record: &TrustRecord) -> &'static str {
    let identity = record.identity.as_deref().unwrap_or_default();
    trust_label(
        trust.authorize(identity, &record.hash),
        trust.identity_standing(identity),
    )
}

fn key_change_mark(
    peer: &PeerRecord,
    trust_records: &[TrustRecord],
    identity_grants_all: bool,
) -> Option<KeyChangeMark> {
    let record = trust_records
        .iter()
        .find(|record| record.hash == peer.destination_hash)?;
    let change = record.key_changed.clone()?;
    let new_destination = decode_name_hash(&peer.name_hash)
        .zip(parse_hash(&change.seen_identity))
        .map(|(name_hash, seen)| destination_address(&name_hash, &seen).to_hex_string());
    Some(KeyChangeMark {
        change,
        new_destination,
        denied: record.denied,
        identity_grants_all,
    })
}

/// What `.mesh people name` and `.mesh people info` act on: a user, or one session of
/// theirs.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PeopleSubject {
    User(String),
    Session {
        identity: String,
        destination: String,
    },
}

/// The user or session `token` addresses: `<user>/<session>` and a session's name or hash
/// name a session, a user's name or hash names the user. A hash names a session when you
/// know a session there, else a user when you know that user.
fn people_subject(
    ctx: &RequestContext,
    runtime: &MeshRuntime,
    token: &str,
) -> Result<PeopleSubject> {
    if token.contains('/') {
        let destination = destination_hash(ctx, token)?;
        let identity = identity_hash(ctx, token)?;
        return Ok(PeopleSubject::Session {
            identity,
            destination,
        });
    }
    let hash = peer_hash(ctx, token)?;
    let sessions = runtime.known_sessions();
    let session_of = sessions
        .iter()
        .find(|(_, destination)| same_hash(destination, &hash))
        .map(|(identity, _)| identity.clone());
    if let Some(identity) = session_of {
        return Ok(PeopleSubject::Session {
            identity,
            destination: hash,
        });
    }
    let known_user = sessions
        .iter()
        .any(|(identity, _)| same_hash(identity, &hash))
        || runtime
            .trust()
            .records()
            .iter()
            .any(|record| record.tier == Tier::Identity && same_hash(&record.hash, &hash))
        || runtime.trust().people(&[]).person(&hash).is_some();
    if known_user {
        return Ok(PeopleSubject::User(hash));
    }
    Err(QuotingError::wrap(
        NoticeText::default().frame("'").peer(token).frame(
            "' is not a user or session you have heard of, so there is nothing to name yet. `.mesh people list` lists the users and sessions you know.",
        ),
    ))
}

const PEOPLE_NAME_NAMES_USERS: &str = "`.mesh people name` names a user; to label one of their sessions run `.mesh session name <user>/<session> \"label\"`.";

/// The `<who> "name"` or `<who> --clear` a naming verb takes, as the one to name and the
/// name, `None` for `--clear`. Bare, the verb's usage is printed and nothing is returned.
fn naming_args(
    rest: Option<&str>,
    group: &str,
    verb: &str,
    takes: &str,
) -> Result<Option<(String, Option<String>)>> {
    let usage = || NoticeText::from(render_verb_help(group, verb)).render(live_prefix());
    let Some(rest) = rest else {
        out_path_text(&usage());
        return Ok(None);
    };
    let tokens = split_tokens(rest);
    let [who, value] = tokens.as_slice() else {
        bail!("{takes} {}", usage());
    };
    Ok(Some((
        who.clone(),
        (value != "--clear").then(|| value.clone()),
    )))
}

/// `.mesh people name <user> "name"` gives a user the name you call them; `--clear` takes
/// it back. The name stays in the people section of your trust list on this computer: no
/// access decision reads it and nothing sent carries it. A session is refused: `.mesh
/// session name` labels those.
pub(super) fn people_name(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some((who, alias)) = naming_args(
        rest,
        "people",
        "name",
        "`.mesh people name` takes who to name and one name; quote a name with spaces in it.",
    )?
    else {
        return Ok(());
    };
    if who.contains('/') {
        bail!(PEOPLE_NAME_NAMES_USERS);
    }
    let runtime = live(ctx)?;
    let identity = match people_subject(ctx, &runtime, &who)? {
        PeopleSubject::User(identity) => identity,
        PeopleSubject::Session { .. } => bail!(PEOPLE_NAME_NAMES_USERS),
    };
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome(people_name_apply(&cx, &identity, alias.as_deref())?);
    Ok(())
}

/// Names the user `identity`, or with `None` clears their name, and says what they read
/// as now. Your own user is refused. A screen awaits this; the sync REPL arm calls
/// `people_name_apply`, the same body.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1820: contacts names it"))]
async fn people_name_core(
    cx: &CoreCx<'_>,
    identity: &str,
    alias: Option<&str>,
) -> Result<CoreOutcome> {
    people_name_apply(cx, identity, alias)
}

fn people_name_apply(cx: &CoreCx<'_>, identity: &str, alias: Option<&str>) -> Result<CoreOutcome> {
    let runtime = core_live(cx)?;
    if same_hash(identity, runtime.fingerprint()) {
        bail!(
            "That is you: you are always `you`, and `.mesh session name <session> \"label\"` labels one of your sessions; nothing was changed."
        );
    }
    Ok(outcome_of(write_name(&runtime, identity, None, alias)?))
}

/// `.mesh session name <session> "label"` gives one session, another user's or one of
/// yours, the label you call it; `--clear` takes it back. Kept as `people name` keeps a
/// user's name; the label of one of your own sessions shows on every session of yours on
/// this config dir, and goes on that session's status card.
pub(super) fn session_name(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some((who, alias)) = naming_args(
        rest,
        "",
        "session",
        "`.mesh session name` takes the session to label and one label; quote a label with spaces in it.",
    )?
    else {
        return Ok(());
    };
    let runtime = live(ctx)?;
    let (identity, destination) = match people_subject(ctx, &runtime, &who)? {
        PeopleSubject::Session {
            identity,
            destination,
        } => (identity, destination),
        PeopleSubject::User(_) => {
            return Err(QuotingError::wrap(
                NoticeText::default().frame("'").peer(&who).frame(
                    "' names a user, not a session; `.mesh people name <user> \"name\"` names the user, and `.mesh session name <user>/<session> \"label\"` labels one of their sessions.",
                ),
            ));
        }
    };
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome(session_name_apply(
        &cx,
        &identity,
        &destination,
        alias.as_deref(),
    )?);
    Ok(())
}

/// Labels the session `destination` of the user `identity`, or with `None` clears its
/// label, and says what it reads as now. One of your own sessions may not take a label
/// another of yours has. A screen awaits this; the sync REPL arm calls
/// `session_name_apply`, the same body.
#[cfg_attr(not(test), expect(dead_code, reason = "TASK-1824: Me tab names it"))]
async fn session_name_core(
    cx: &CoreCx<'_>,
    identity: &str,
    destination: &str,
    alias: Option<&str>,
) -> Result<CoreOutcome> {
    session_name_apply(cx, identity, destination, alias)
}

fn session_name_apply(
    cx: &CoreCx<'_>,
    identity: &str,
    destination: &str,
    alias: Option<&str>,
) -> Result<CoreOutcome> {
    let runtime = core_live(cx)?;
    if same_hash(identity, runtime.fingerprint())
        && let Some(alias) = alias
        && runtime.own_sessions().iter().any(|(at, session)| {
            !same_hash(at, destination)
                && session.trim().to_lowercase() == alias.trim().to_lowercase()
        })
    {
        bail!(NAME_TAKEN);
    }
    let text = write_name(&runtime, identity, Some(destination), alias)?;
    // The brief's card names this session by its label, so the envoy speaks under the
    // new one before the next turn republishes.
    cx.app.mesh.reassemble_brief();
    Ok(outcome_of(text))
}

/// Sets, or with `None` clears, the name of the user `identity` or, given `destination`,
/// the label of that session of theirs, and returns what it reads as now.
fn write_name(
    runtime: &MeshRuntime,
    identity: &str,
    destination: Option<&str>,
    alias: Option<&str>,
) -> Result<NoticeText> {
    let before = runtime.namer();
    let shown = |namer: &Namer| match destination {
        None => namer.user(Some(identity)),
        Some(destination) => namer.who(Some(identity), destination).to_string(),
    };
    let was = shown(&before);
    let own: Vec<String> = runtime.own_sessions().into_values().collect();
    let own: Vec<&str> = own.iter().map(String::as_str).collect();
    let store = runtime.trust();
    match destination {
        None => store.set_person_alias(identity, alias, &own)?,
        Some(destination) => store.set_session_alias(identity, destination, alias, &own)?,
    }
    let now = shown(&runtime.namer());
    let hash = short(destination.unwrap_or(identity));
    let kept = if before.is_you(identity) {
        "Your sessions on this config dir all show it, and while mesh.share_session_name is on its status card offers it as the session's name."
    } else {
        "The name stays on this computer and is never sent to anyone."
    };
    let noun = if destination.is_some() {
        "label"
    } else {
        "name"
    };
    let text = match alias {
        Some(alias) => NoticeText::default()
            .peer(was)
            .frame(" is now ")
            .peer(now)
            .frame("; type `")
            .peer(alias)
            .frame(format!("` in place of its hash ({hash}). {kept}")),
        None => NoticeText::default()
            .frame(format!("Cleared the {noun} you gave {hash}; it shows as "))
            .peer(now)
            .frame("."),
    };
    Ok(text)
}

/// `.mesh people info <user>`: the user's name and where it comes from, their hash in full,
/// and every session of theirs you know, each as `<user> / <session>` with its hash, trust
/// and when it was last heard.
fn render_user_detail(runtime: &MeshRuntime, identity: &str, now: SystemTime) -> NoticeText {
    let namer = runtime.namer();
    let user = namer.user(Some(identity));
    let source = match namer.people().person(identity) {
        _ if namer.is_you(identity) => "you".to_string(),
        Some(alias) if alias.displayable() => match alias.source {
            AliasSource::Owner => "the name you gave".to_string(),
            AliasSource::Advertised => "the name they advertise".to_string(),
        },
        _ => format!(
            "no name; `.mesh people name {} \"name\"` gives one",
            short(identity)
        ),
    };
    let mut lines = vec![
        NoticeText::from("user: ")
            .peer(user)
            .frame(format!(" ({source})")),
        format!("user hash: {identity}").into(),
    ];
    let store = runtime.trust();
    let standing = store.identity_standing(identity);
    let sessions: Vec<String> = runtime
        .known_sessions()
        .into_iter()
        .filter(|(at, _)| same_hash(at, identity))
        .map(|(_, destination)| destination)
        .collect();
    if sessions.is_empty() {
        lines.push("sessions: none heard yet".into());
    } else {
        lines.push("sessions:".into());
    }
    for destination in &sessions {
        let trust = trust_label(store.authorize(identity, destination), standing);
        let heard = runtime
            .peer_row(destination)
            .map(|peer| format!("last seen {}", age_text(now, peer.last_seen)))
            .unwrap_or_else(|| "not heard this run".to_string());
        lines.push(
            NoticeText::from("  ")
                .peer(namer.who(Some(identity), destination).to_string())
                .frame(format!(" . {destination} . {trust} . {heard}")),
        );
    }
    lines.push(
        "A name a user advertised is their own text; `.mesh people info <user>/<session>` shows one session in full."
            .into(),
    );
    joined_text(lines, "\n")
}

pub(super) async fn info(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("people", "info");
        return Ok(());
    };
    let runtime = live(ctx)?;
    let token = rest.trim();
    let subject = if !token.contains('/')
        && let Ok(PeopleSubject::User(identity)) = people_subject(ctx, &runtime, token)
    {
        InfoSubject::User(identity)
    } else {
        InfoSubject::Session(destination_hash(ctx, token)?)
    };
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome(people_info_core(&cx, &subject).await?);
    Ok(())
}

/// Who `.mesh people info` describes: a user by identity hash, or a session by
/// destination hash.
enum InfoSubject {
    User(String),
    Session(String),
}

/// `.mesh people info`: a user's name and sessions, or one session in full; this
/// session's own hash is refused. A session not heard yet is asked for through
/// `heard_or_asked`, which reports a wait that ends unanswered itself, so the text is
/// then empty. When the list of requests to be trusted cannot be read for a heard
/// session, that is a warning beside the detail.
async fn people_info_core(cx: &CoreCx<'_>, subject: &InfoSubject) -> Result<CoreOutcome> {
    let runtime = core_live(cx)?;
    let destination = match subject {
        InfoSubject::User(identity) => {
            return Ok(outcome_of(render_user_detail(
                &runtime,
                identity,
                SystemTime::now(),
            )));
        }
        InfoSubject::Session(destination) => destination.as_str(),
    };
    refuse_own_session(&runtime, destination)?;
    let now = SystemTime::now();
    let mut peer = runtime.listed_peer(destination);
    let knock = match runtime.pending_knocks(now) {
        Ok(knocks) => match knocks
            .into_iter()
            .find(|knock| knock.destination_hash == destination)
        {
            Some(knock) => KnockLookup::Knocked(knock),
            None => KnockLookup::NotKnocked,
        },
        Err(err) if peer.is_some() => {
            debug!(
                "knock cache unreadable while describing a known peer: {}",
                redact_hashes(&format!("{err:#}"))
            );
            KnockLookup::Unreadable
        }
        Err(err) => return Err(err),
    };
    let identity = match (&peer, &knock) {
        (Some(peer), _) => peer.identity_hash.clone(),
        (None, KnockLookup::Knocked(knock)) => knock.identity_hash.clone(),
        (None, _) => {
            let Some(contact) =
                heard_or_asked(&runtime, destination, INFO_REFUSAL_TAIL, cx.abort).await?
            else {
                return Ok(outcome_of(NoticeText::default()));
            };
            let identity = contact.peer.identity_hash.clone();
            peer = Some(contact.peer);
            identity
        }
    };
    let table = runtime.listed_peers();
    let successor = peer
        .as_ref()
        .and_then(|peer| peer.successor_in(&table, now));
    let hops = match peer.as_ref().and_then(listed_destination) {
        Some(hash) => runtime.routed(&[hash]).await.get(&hash).copied(),
        None => None,
    };
    let store = runtime.trust();
    let trust = trust_label(
        store.authorize(&identity, destination),
        store.identity_standing(&identity),
    );
    let mut outcome = outcome_of(
        NoticeText::from("who: ")
            .peer(
                // Named by the identity the row proves, never the one it only claims.
                runtime.who_at(destination).to_string(),
            )
            .frame("\n")
            .then(render_peer_detail(
                destination,
                peer.as_ref(),
                hops,
                successor,
                &knock,
                trust,
                now,
            )),
    );
    if matches!(knock, KnockLookup::Unreadable) {
        outcome.warnings.push(NoticeText::from(
            "The list of requests to be trusted could not be read, so whether this session asked is unknown; `.mesh access requests` reports the error.",
        ));
    }
    Ok(outcome)
}

/// Only a single unquoted word names a peer; anything `classify_status` reads as this
/// node's own status prints the usage.
pub(super) async fn peer_status(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let StatusArg::Fetch(token) = classify_status(rest) else {
        MeshOutput.usage("people", "status");
        return Ok(());
    };
    live(ctx)?;
    let destination = destination_hash(ctx, token).map_err(|err| {
        if is_hash_prefix(token) {
            err
        } else {
            QuotingError::followed_by(err, quote_status_tail(token))
        }
    })?;
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome(people_status_core(&cx, token, &destination).await?);
    Ok(())
}

/// `.mesh people status`: asks the session `destination`, typed as `token`, for its
/// status card and returns the card. The waits for an announce and a route, and the
/// request itself, print their progress as they go; a Ctrl-C during the route or the
/// request returns that the request was interrupted.
async fn people_status_core(
    cx: &CoreCx<'_>,
    token: &str,
    destination: &str,
) -> Result<CoreOutcome> {
    let runtime = core_live(cx)?;
    if runtime.own_session_ended(destination) {
        return Err(QuotingError::wrap(
            NoticeText::default()
                .peer(runtime.who_at(destination).to_string())
                .frame(" ended (its process on this computer is gone), so it cannot answer; .mesh people list shows your running sessions."),
        ));
    }
    let Some(Contact { peer, asked }) =
        peer_for_contact(&runtime, destination, STATUS_REFUSAL_TAIL, cx.abort).await?
    else {
        return Ok(outcome_of(NoticeText::default()));
    };
    let who = runtime.who_at(destination).to_string();
    let route = match route_to(&runtime, destination, asked, cx.abort).await {
        Ok(route) => route,
        Err(Unrouted::NoAnswer) => {
            let text = format!(
                "{}{} {STATUS_UNREACHABLE_TAIL}",
                unreachable_head(destination),
                left_mesh_hint(Some(&peer), SystemTime::now())
            );
            return Err(session_led_or_plain(text, &who, destination));
        }
        Err(Unrouted::Interrupted) => {
            return Ok(outcome_of("Status request interrupted."));
        }
    };
    say_status_progress(&who, destination);
    result_follows();
    let card = tokio::select! {
        outcome = runtime.request_status(route) => outcome.map_err(|err| match err {
            StatusError::Transport(RequestError::LinkDropped) => link_dropped_failure(
                NoticeText::from("The answer from"),
                &with_hash(&who, destination),
                NoticeText::from(format!(
                    ".mesh people status {}",
                    typed_session(token, destination)
                )),
            ),
            err => quoted_status_failure(err, &who),
        })?,
        _ = wait_user_interrupt(Some(cx.abort)) => {
            return Ok(outcome_of("Status request interrupted."));
        }
    };
    Ok(outcome_of(render_for_human(&card, SystemTime::now())))
}

fn say_status_progress(who: &str, destination: &str) {
    MeshOutput.say(NoticeText::from_template(
        STATUS_PROGRESS_TEMPLATE,
        &[("hash", &hash_after(who, destination))],
        &[("who", who)],
    ));
}

pub(crate) const STATUS_PROGRESS_TEMPLATE: &str =
    "Asking {who}{hash} for its status card; Ctrl-C cancels...";
/// Follows `unreachable_head` and the left-the-mesh hint when `.mesh people status` finds
/// no route.
pub(crate) const STATUS_UNREACHABLE_TAIL: &str = "A status request is answered live or not at all, so nothing was queued; try again in a minute. `.mesh people list` shows when it was last heard.";

/// A status failure as the REPL shows it: a peer-side refusal or silence quoted as
/// `quoted_peer_side` quotes it, the session named `who`, its `<user> / <session>`
/// name, as the progress line named it.
pub(super) fn quoted_status_failure(err: StatusError, who: &str) -> anyhow::Error {
    match &err {
        StatusError::Declined(d) => quoted_failure(&err, d, who),
        _ => err.into(),
    }
}

/// What a `.mesh status <word>` refusal adds for a reader who meant the word as their
/// own status rather than a peer to ask.
pub(super) fn quote_status_tail(token: &str) -> NoticeText {
    NoticeText::default()
        .frame(" To set your own status instead, quote it: `.mesh status \"")
        .peer(token)
        .frame("\"`.")
}

/// One `.mesh people list` line: a node heard on the mesh with its trust label and the key-change
/// mark on its trust record; a denied destination nothing has announced from yet, listed
/// so the deny (and any mark it carries) is visible; or a marked record whose destination
/// has aged out of the peer table, listed so the mark outlives the row it was first shown on.
pub(super) enum PeerRow {
    Heard(PeerRecord, &'static str, Option<KeyChangeMark>, HeardFacts),
    DenyOnly(TrustRecord, Option<KeyChangeMark>),
    MarkedOnly(TrustRecord, &'static str, KeyChangeMark),
}

/// What you know about a heard row beyond its record: whether it has no route, as a row
/// the transport holds no path to (from the cached path table alone), one that said it
/// left (rendered as left instead) or one of your sessions that has ended reads; whether
/// it is one of your own sessions that the instance registry keeps as ended; and the hop
/// count of the path held to it, `None` when none is. Its user and session names come
/// from the `Namer` the table is rendered with, under the row's identity only when the
/// destination re-derives from it: `claimed_only` marks a row whose identity column is
/// the peer's word alone, which then names no user.
#[derive(Debug, Default, Clone)]
pub(super) struct HeardFacts {
    pub(super) no_route: bool,
    pub(super) own_gone: bool,
    pub(super) claimed_only: bool,
    pub(super) hops: Option<u8>,
}

/// A hop count as the listings show it: `-` when no path is held.
fn hops_cell(hops: Option<u8>) -> String {
    hops.map_or_else(|| "-".to_string(), |hops| hops.to_string())
}

/// A trust record's key-change mark with, when the peer table has heard it, the destination
/// the same instance announces under the new identity, so the marker can name what to trust,
/// whether the marked record is denied, so it says what stays with the old key, and whether
/// the bound identity is granted every destination, so it names the verb that can take the
/// old key away.
pub(super) struct KeyChangeMark {
    change: KeyChange,
    new_destination: Option<String>,
    denied: bool,
    identity_grants_all: bool,
}

/// The rows for trust records no heard peer announces from, at most one per record: a
/// denied destination, with its mark when it carries one, else a marked record labelled by
/// `label_of`. `successors` pairs a superseded trusted destination with the peer now
/// announcing the same instance under another identity; `grants_all` is the standing of
/// the identity a marked record is bound to.
pub(super) fn unheard_rows(
    records: Vec<TrustRecord>,
    heard: &[String],
    successors: &[(String, &PeerRecord)],
    label_of: impl Fn(&TrustRecord) -> &'static str,
    grants_all: impl Fn(&str) -> bool,
) -> Vec<PeerRow> {
    records
        .into_iter()
        .filter(|record| !heard.contains(&record.hash))
        .filter_map(|record| {
            let mark = record.key_changed.clone().map(|change| {
                let new_destination = successors
                    .iter()
                    .find(|(superseded, peer)| {
                        *superseded == record.hash && peer.identity_hash == change.seen_identity
                    })
                    .map(|(_, peer)| peer.destination_hash.clone());
                KeyChangeMark {
                    change,
                    new_destination,
                    denied: record.denied,
                    identity_grants_all: record.identity.as_deref().is_some_and(&grants_all),
                }
            });
            if record.denied && record.tier == Tier::Destination {
                return Some(PeerRow::DenyOnly(record, mark));
            }
            let mark = mark?;
            let label = label_of(&record);
            Some(PeerRow::MarkedOnly(record, label, mark))
        })
        .collect()
}

/// The table is quoted as it stands, since its name cells hold names peers advertised and
/// your own names, so the one hint a cell carries, the command in the `no route` state, is
/// spelled in `prefix` before it is quoted; the lines under it follow the prefix. Rows
/// are grouped by user: you first, then the users with a name in name order, then the
/// rest; within a user the rows keep the order they came in (newest heard first). Every
/// row reads `<user>`, `<session>` as `namer` names them, with both short hashes last.
pub(super) fn render_peers(
    rows: &[PeerRow],
    namer: &Namer,
    now: SystemTime,
    prefix: CommandPrefix,
) -> NoticeText {
    if rows.is_empty() {
        return "No users or sessions heard yet. Sessions appear here as their announces arrive."
            .into();
    }
    let heard: Vec<&PeerRecord> = rows
        .iter()
        .filter_map(|row| match row {
            PeerRow::Heard(peer, ..) => Some(peer),
            PeerRow::DenyOnly(..) | PeerRow::MarkedOnly(..) => None,
        })
        .collect();
    let mut table = mesh_table(&PEERS_TABLE_HEADER);
    if let Some(hops) = table.column_mut(3) {
        hops.set_cell_alignment(comfy_table::CellAlignment::Right);
    }
    let mut key_changes = Vec::new();
    let mut built: Vec<(Option<String>, Who, [String; 5])> = Vec::with_capacity(rows.len());
    let no_route = prefix.render_hints(NO_ROUTE_STATE).into_owned();
    for row in rows {
        let (identity, destination, cells) = match row {
            PeerRow::Heard(peer, trust, key_changed, facts) => {
                let successor = peer.successor_in(heard.iter().copied(), now);
                if let Some(mark) = key_changed {
                    key_changes.push(key_change_footer_line(
                        mark,
                        &peer.identity_hash,
                        &peer.destination_hash,
                        now,
                    ));
                }
                let marker = match successor {
                    None if facts.own_gone => Some(no_route.clone()),
                    None if peer.left_at.is_some() => {
                        peer.left_at.map(|left_at| left_state(now, left_at))
                    }
                    None if facts.no_route => Some(no_route.clone()),
                    _ => row_state(peer, successor, now),
                };
                let state = [marker, peer.compatibility_line()];
                let state: Vec<String> = state.into_iter().flatten().collect();
                (
                    Some(peer.identity_hash.clone()),
                    &peer.destination_hash,
                    [
                        trust.to_string(),
                        hops_cell(facts.hops),
                        age_text(now, peer.last_seen),
                        state.join("\n"),
                        String::new(),
                    ],
                )
            }
            PeerRow::DenyOnly(record, key_changed) => {
                let bound = record.identity.as_deref().unwrap_or("-");
                if let Some(mark) = key_changed {
                    key_changes.push(key_change_footer_line(mark, bound, &record.hash, now));
                }
                (
                    record.identity.clone(),
                    &record.hash,
                    [
                        deny_only_label().to_string(),
                        "-".to_string(),
                        "never".to_string(),
                        String::new(),
                        String::new(),
                    ],
                )
            }
            PeerRow::MarkedOnly(record, trust, mark) => {
                let bound = record.identity.as_deref().unwrap_or("-");
                key_changes.push(key_change_footer_line(mark, bound, &record.hash, now));
                (
                    record.identity.clone(),
                    &record.hash,
                    [
                        trust.to_string(),
                        "-".to_string(),
                        age_text(now, record.last_seen_at),
                        NOT_HEARD_STATE.to_string(),
                        String::new(),
                    ],
                )
            }
        };
        // A heard row's identity column is what the peer sent: it names the row only when
        // the destination re-derives from it, so a row cannot borrow another user's name.
        let (proven, mut who) = match row {
            PeerRow::Heard(.., facts) if facts.claimed_only => {
                (None, namer.who_claimed(identity.as_deref(), destination))
            }
            _ => (
                identity.clone(),
                namer.who(identity.as_deref(), destination),
            ),
        };
        if matches!(row, PeerRow::Heard(.., facts) if facts.own_gone) {
            who.session.push_str(ENDED_SESSION_MARK);
        }
        let mut cells = cells;
        cells[4] = format!(
            "{} / {}",
            identity.as_deref().map_or("-", short),
            short(destination)
        );
        built.push((proven, who, cells));
    }
    let mut first_seen: Vec<&str> = Vec::new();
    for (_, who, _) in &built {
        if !first_seen.contains(&who.user.as_str()) {
            first_seen.push(&who.user);
        }
    }
    let group = |identity: &Option<String>, who: &Who| {
        let named = identity.as_deref().is_some_and(|identity| {
            namer
                .people()
                .person(identity)
                .is_some_and(|alias| alias.displayable())
        });
        let rank = match identity.as_deref() {
            Some(identity) if namer.is_you(identity) => 0,
            _ if named => 1,
            _ => 2,
        };
        let order = if rank == 1 {
            who.user.to_lowercase()
        } else {
            String::new()
        };
        let at = first_seen.iter().position(|user| *user == who.user);
        (rank, order, at)
    };
    let mut order: Vec<usize> = (0..built.len()).collect();
    order.sort_by_key(|&at| group(&built[at].0, &built[at].1));
    let users = first_seen.len();
    for at in order {
        let (_, who, cells) = &built[at];
        let mut row = vec![who.user.clone(), who.session.clone()];
        row.extend(cells.iter().cloned());
        table.add_row(row);
    }
    let mut lines = key_changes;
    lines.push(format!(
        "{} and {}.",
        plural(users, "user", "users"),
        plural(rows.len(), SESSION_WORD, SESSIONS_WORD)
    ));
    lines.push(PEOPLE_HELP_POINTER.to_string());
    NoticeText::default()
        .peer(table.to_string())
        .frame(format!("\n{}", lines.join("\n")))
}

pub(crate) const PEERS_TABLE_HEADER: [&str; 7] = [
    "user",
    "session",
    "trust",
    "hops",
    "last seen",
    "state",
    "hashes",
];
/// The singular the people list's count line ends on for one session.
pub(crate) const SESSION_WORD: &str = "session";
/// The plural the people list's count line ends on, before its full stop.
pub(crate) const SESSIONS_WORD: &str = "sessions";
/// The sentence `help_pointer("people", "the columns, states and names")` renders;
/// `peers_prints_every_key_change_as_a_plain_line_under_the_table_led_by_its_dest` holds
/// the two together.
pub(crate) const PEOPLE_HELP_POINTER: &str =
    "`.mesh people help` says what the columns, states and names mean.";

/// What `people help` says `word` means.
#[cfg(test)]
pub(super) fn people_meaning(word: &str) -> String {
    people_concepts()
        .into_iter()
        .find(|(name, _)| name == word)
        .map(|(_, meaning)| meaning)
        .unwrap_or_else(|| panic!("people help has no `{word}` row"))
}

#[cfg(test)]
mod peers_route_tests {
    use super::*;
    use crate::repl::mesh::tests::{peer, table_rows};

    const NO_PATH: HeardFacts = HeardFacts {
        no_route: true,
        own_gone: false,
        claimed_only: false,
        hops: None,
    };

    fn heard(peer: PeerRecord, facts: HeardFacts) -> PeerRow {
        PeerRow::Heard(peer, "trusted", None, facts)
    }

    fn render_peers(rows: &[PeerRow], now: SystemTime) -> NoticeText {
        super::render_peers(rows, &Namer::default(), now, CommandPrefix::Dot)
    }

    fn at(destination_byte: &str, seen_secs_ago: u64, now: SystemTime) -> PeerRecord {
        PeerRecord {
            destination_hash: destination_byte.repeat(16),
            ..peer(Some("Ann"), seen_secs_ago, now)
        }
    }

    /// Under the slash prefix the `no route` state spells its command `/mesh`, though the
    /// table around it is quoted as it stands.
    #[test]
    fn the_no_route_state_spells_its_commands_in_the_live_prefix() {
        let now = SystemTime::now();
        let rows = [heard(at("11", 5, now), NO_PATH)];

        let text = super::render_peers(&rows, &Namer::default(), now, CommandPrefix::Slash)
            .render(CommandPrefix::Slash);

        assert!(NO_ROUTE_STATE.contains(" .mesh people list "));
        assert_eq!(
            table_rows(&text)[0][5],
            NO_ROUTE_STATE.replace(" .mesh ", " /mesh "),
            "{text}"
        );
    }

    /// A current row the transport holds no path to reads `no route`, and the legend says
    /// what that means; a current row with a path keeps an empty state.
    #[test]
    fn a_current_row_with_no_path_reads_no_route_and_the_legend_explains_it() {
        let now = SystemTime::now();
        let rows = vec![
            heard(at("11", 5, now), NO_PATH),
            heard(at("22", 5, now), HeardFacts::default()),
        ];

        let text = render_peers(&rows, now).plain();

        let cells = table_rows(&text);
        assert_eq!(cells[0][5], NO_ROUTE_STATE, "{text}");
        assert_eq!(cells[1][5], "", "{text}");
        assert!(
            people_meaning("no route").contains(
                "You have no path to it (a relay that restarted has none until the session announces again, and a link that failed drops it until a new one is found), or the session has ended; it may have left the mesh, so wait for its next announce and run .mesh people list again."
            ),
            "{text}"
        );
        assert!(
            render_group_help("people").contains(&people_meaning("no route")),
            "the people help explains no route"
        );
        assert!(
            text.ends_with("\n`.mesh people help` says what the columns, states and names mean."),
            "{text}"
        );
    }

    /// A stale row with no path shows `no route` alone: the missing path is the stronger
    /// sign that the peer has gone, and two markers in one cell would say it twice.
    #[test]
    fn a_stale_row_with_no_path_reads_no_route_alone() {
        let now = SystemTime::now();
        let rows = vec![heard(at("11", PEER_STALE_AFTER.as_secs(), now), NO_PATH)];

        let text = render_peers(&rows, now).plain();

        assert_eq!(table_rows(&text)[0][5], NO_ROUTE_STATE, "{text}");
        assert!(!text.contains("(stale:"), "{text}");
    }

    /// A superseded row says where its identity went whether or not a path to it is held.
    #[test]
    fn superseded_outranks_no_route() {
        let now = SystemTime::now();
        let rows = vec![
            heard(at("11", 5, now), HeardFacts::default()),
            heard(at("22", PEER_STALE_AFTER.as_secs(), now), NO_PATH),
        ];

        let text = render_peers(&rows, now).plain();

        let state = &table_rows(&text)[1][5];
        assert!(state.starts_with("(superseded by 11111111"), "{text}");
        assert!(!state.contains("no route"), "{text}");
    }

    /// A superseded session of yours that has ended says where its identity went, not
    /// `no route`.
    #[test]
    fn superseded_outranks_an_ended_session_of_yours() {
        let now = SystemTime::now();
        let rows = vec![
            heard(at("11", 5, now), HeardFacts::default()),
            heard(
                at("22", PEER_STALE_AFTER.as_secs(), now),
                HeardFacts {
                    no_route: true,
                    own_gone: true,
                    claimed_only: false,
                    hops: None,
                },
            ),
        ];

        let text = render_peers(&rows, now).plain();

        let state = &table_rows(&text)[1][5];
        assert!(state.starts_with("(superseded by 11111111"), "{text}");
        assert!(!state.contains("no route"), "{text}");
    }

    /// A row whose instance said goodbye reads `left <age>` by its receive time, in place
    /// of `no route` and `stale`; a superseded row still says where its identity went;
    /// the legend says what `left` means.
    #[test]
    fn a_row_that_said_goodbye_reads_left_with_its_age_over_no_route_and_stale() {
        let now = SystemTime::now();
        let left = |row: PeerRecord, secs_ago: u64| PeerRecord {
            left_at: Some(now - Duration::from_secs(secs_ago)),
            ..row
        };
        let rows = vec![
            heard(left(at("11", 30, now), 3), HeardFacts::default()),
            heard(left(at("22", 30, now), 7_200), NO_PATH),
            heard(
                PeerRecord {
                    identity_hash: "ef".repeat(16),
                    ..left(at("33", PEER_STALE_AFTER.as_secs(), now), 60)
                },
                HeardFacts::default(),
            ),
        ];

        let text = render_peers(&rows, now).plain();

        let cells = table_rows(&text);
        assert_eq!(
            cells[0][5], "(left 3s ago: it said it was leaving the mesh)",
            "{text}"
        );
        assert_eq!(
            cells[1][5], "(left 2h ago: it said it was leaving the mesh)",
            "{text}"
        );
        assert_eq!(
            cells[2][5], "(left 1m ago: it said it was leaving the mesh)",
            "{text}"
        );
        assert!(
            people_meaning("left").contains(
                "The session said it was leaving the mesh, until it announces again or is heard over a link"
            ),
            "{text}"
        );

        let superseded = vec![
            heard(at("44", 5, now), HeardFacts::default()),
            heard(
                left(at("55", PEER_STALE_AFTER.as_secs(), now), 60),
                HeardFacts::default(),
            ),
        ];
        let text = render_peers(&superseded, now).plain();
        assert!(
            table_rows(&text)[1][5].starts_with("(superseded by 44444444"),
            "{text}"
        );

        let own_gone = vec![heard(
            left(at("66", 5, now), 1),
            HeardFacts {
                no_route: true,
                own_gone: true,
                claimed_only: false,
                hops: None,
            },
        )];
        let text = render_peers(&own_gone, now).plain();
        assert_eq!(
            table_rows(&text)[0][5],
            NO_ROUTE_STATE,
            "a session of yours that has ended reads no route, farewell or not: {text}"
        );
    }
}

#[cfg(test)]
mod peers_you_tests {
    use super::*;
    use crate::repl::mesh::tests::{peer, table_rows};

    /// Your identity, as `peer` hears every row by default, with your session `temp`
    /// running at 1212... and your session `laptop` ended at abab....
    fn namer() -> Namer {
        let own = [
            ("12".repeat(16), "temp".to_string()),
            ("ab".repeat(16), "laptop".to_string()),
        ]
        .into_iter()
        .collect();
        Namer::new(Default::default(), Some(&"cd".repeat(16)), own)
    }

    /// A row announcing your own identity reads `you` whatever name it announces, with
    /// its session name when it is one of yours here, else its short hash, and the legend
    /// says what that means.
    #[test]
    fn a_row_of_the_own_identity_is_named_you() {
        let now = SystemTime::now();
        let rows = vec![
            PeerRow::Heard(
                PeerRecord {
                    destination_hash: "12".repeat(16),
                    ..peer(Some("Laptop"), 5, now)
                },
                "trusted",
                None,
                HeardFacts::default(),
            ),
            PeerRow::Heard(
                PeerRecord {
                    destination_hash: "34".repeat(16),
                    ..peer(None, 5, now)
                },
                "trusted",
                None,
                HeardFacts::default(),
            ),
            PeerRow::Heard(
                PeerRecord {
                    destination_hash: "56".repeat(16),
                    identity_hash: "ef".repeat(16),
                    ..peer(Some("Ann"), 5, now)
                },
                "trusted",
                None,
                HeardFacts::default(),
            ),
        ];

        let text = render_peers(&rows, &namer(), now, CommandPrefix::Dot).plain();

        let names: Vec<(String, String)> = table_rows(&text)
            .into_iter()
            .map(|row| (row[0].clone(), row[1].clone()))
            .collect();
        assert_eq!(
            names,
            [
                ("you".to_string(), "temp".to_string()),
                ("you".to_string(), "34343434".to_string()),
                ("efefefef".to_string(), "56565656".to_string()),
            ],
            "an announced name is not a user's name: {text}"
        );
        assert!(
            people_meaning("you").starts_with("Your own sessions on this config dir"),
            "{text}"
        );
    }

    /// A session of yours the registry keeps as ended reads its name and `(ended)` with
    /// `no route`; a running one keeps its name, and the legend says what both mean.
    #[test]
    fn an_ended_session_of_yours_is_marked_ended_with_no_route() {
        let now = SystemTime::now();
        let rows = vec![
            PeerRow::Heard(
                peer(Some("Laptop"), 5, now),
                "trusted",
                None,
                HeardFacts {
                    no_route: true,
                    own_gone: true,
                    claimed_only: false,
                    hops: None,
                },
            ),
            PeerRow::Heard(
                PeerRecord {
                    destination_hash: "12".repeat(16),
                    ..peer(None, 5, now)
                },
                "trusted",
                None,
                HeardFacts::default(),
            ),
        ];

        let text = render_peers(&rows, &namer(), now, CommandPrefix::Dot).plain();

        let cells = table_rows(&text);
        assert_eq!(
            (cells[0][0].as_str(), cells[0][1].as_str()),
            ("you", "laptop (ended)"),
            "{text}"
        );
        assert_eq!(cells[0][5], NO_ROUTE_STATE, "{text}");
        assert_eq!(
            (cells[1][0].as_str(), cells[1][1].as_str()),
            ("you", "temp"),
            "{text}"
        );
        assert_eq!(cells[1][5], "", "{text}");
        let you = people_meaning("you");
        assert!(
            you.contains(
                "Your own sessions on this config dir, by session name when it runs on this computer, (ended) once it has stopped"
            ),
            "{you}"
        );
        let no_route = people_meaning("no route");
        assert!(
            no_route.contains("You have no path to it (a relay that restarted has none until the session announces again, and a link that failed drops it until a new one is found), or the session has ended; it may have left the mesh, so wait for its next announce and run .mesh people list again."),
            "{no_route}"
        );
    }
}

/// Why a heard row is not current, if it is not. A successor is only ever found for a
/// stale row, and a later row of the same identity at another destination says where the
/// identity went, which is more useful than how long this row has been silent, so a
/// superseded row is never also called stale. `.mesh people list` puts the marker in the
/// `state` column, where it is joined by the compatibility line and nothing else;
/// `.mesh people info <dest>` appends it to the `last seen` line.
fn row_state(peer: &PeerRecord, successor: Option<&PeerRecord>, now: SystemTime) -> Option<String> {
    if let Some(successor) = successor {
        return Some(format!(
            "{SUPERSEDED_STATE_LEAD}{}{SUPERSEDED_STATE_TAIL}",
            short(&successor.destination_hash)
        ));
    }
    peer.is_stale(now).then(|| {
        format!(
            "{STALE_STATE_LEAD}{}{STALE_STATE_FORGOTTEN}{}{STALE_STATE_TAIL}",
            PEER_STALE_AFTER.as_secs() / HEARTBEAT_PERIOD_SECS,
            period_text(PEER_TTL)
        )
    })
}

pub(crate) const SUPERSEDED_STATE_LEAD: &str = "(superseded by ";
pub(crate) const SUPERSEDED_STATE_TAIL: &str = ": same user announced a new session)";
pub(crate) const STALE_STATE_LEAD: &str = "(stale: no announce for ";
pub(crate) const STALE_STATE_FORGOTTEN: &str = " heartbeats; forgotten after ";
pub(crate) const STALE_STATE_TAIL: &str = ")";

/// The `state` of a heard row with no route: the transport holds no path to it, or it is
/// a session of yours that has gone. It outranks `stale`, which only says how long the
/// row has been silent, and yields to `superseded`, which says where the identity went. A
/// relay that restarted holds no path to a peer until that peer announces again, so the
/// marker does not claim the peer has left.
pub(super) const NO_ROUTE_STATE: &str = "(no route: no path or its session ended; a restarted relay has none until the session announces; it may have left; run .mesh people list after its next announce)";

/// The `state` of a heard row whose instance said it was leaving the mesh, `left_at` by
/// this node's clock. It outranks `no route` and `stale`, being the peer's own word, and
/// yields to `superseded`, which says where the identity went, and to a session of yours
/// that has ended, which the registry already names gone and reads `no route`. The row's
/// next announce lifts it, and so does any other request the instance makes over a link.
fn left_state(now: SystemTime, left_at: SystemTime) -> String {
    format!(
        "{LEFT_STATE_LEAD}{}{LEFT_STATE_TAIL}",
        age_text(now, left_at)
    )
}

pub(crate) const LEFT_STATE_LEAD: &str = "(left ";
pub(crate) const LEFT_STATE_TAIL: &str = ": it said it was leaving the mesh)";

/// What `.mesh people list` puts after a session of yours on this computer that has
/// stopped or whose process has gone, while the instance registry still keeps its row.
pub(super) const ENDED_SESSION_MARK: &str = " (ended)";

/// The `state` of a marked trust record no heard row announces from.
pub(super) const NOT_HEARD_STATE: &str = "(not heard)";

/// The standing of a deny-only record: a block with no heard peer to judge is the
/// `DestinationDenied` verdict whatever the identity's standing.
fn deny_only_label() -> &'static str {
    trust_label(
        Verdict {
            decision: Decision::Refuse,
            rule: Rule::DestinationDenied,
        },
        IdentityStanding::Unknown,
    )
}

/// A key-changed row's line under the `.mesh people list` table: the row's `dest`, then
/// `key_change_line`. The remedy is kept out of the `state` cell because it runs to some
/// 300 characters with two full hashes; a table column that narrow splits the hashes
/// across lines, while plain text soft-wraps and stays copyable.
fn key_change_footer_line(
    mark: &KeyChangeMark,
    bound_identity: &str,
    old_destination: &str,
    now: SystemTime,
) -> String {
    format!(
        "{} {}",
        short(old_destination),
        key_change_line(mark, bound_identity, old_destination, now)
    )
}

/// The remedy for a row whose trust record was marked `key_changed`, ending with the same
/// exits as the notification: trust the instance under its new key if the peer rotated,
/// otherwise block the identity that announced it; and what to do with the old key. A
/// denied record keeps its refusal rather than a grant (`denied_remedy`); a grant goes
/// with the verb `trusted_remedy` names.
fn key_change_line(
    mark: &KeyChangeMark,
    bound_identity: &str,
    old_destination: &str,
    now: SystemTime,
) -> String {
    let trust = match &mark.new_destination {
        Some(destination) => format!(".mesh access trust session {destination}"),
        None => ".mesh access trust session <its new session once heard>".to_string(),
    };
    let (standing, old_key) = if mark.denied {
        (
            "the old key stays refused under user",
            denied_remedy(old_destination, bound_identity),
        )
    } else {
        (
            "the grant stays with user",
            trusted_remedy(old_destination, bound_identity, mark.identity_grants_all),
        )
    };
    format!(
        "{KEY_CHANGED_LEAD}{} {}; {standing} {}. If they changed their key, verify out of band, then {trust}; otherwise .mesh access block user {}; {old_key}",
        short(&mark.change.seen_identity),
        age_text(now, mark.change.at),
        short(bound_identity),
        mark.change.seen_identity,
    )
}

/// What `.mesh people info` found in the knock cache for a destination.
pub(super) enum KnockLookup {
    Knocked(KnockRecord),
    NotKnocked,
    Unreadable,
}

pub(super) fn render_peer_detail(
    destination: &str,
    peer: Option<&PeerRecord>,
    hops: Option<u8>,
    successor: Option<&PeerRecord>,
    knock: &KnockLookup,
    trust: &str,
    now: SystemTime,
) -> NoticeText {
    let mut lines = vec![NoticeText::from(format!("session hash: {destination}"))];
    let name_row = |name: Option<&str>| NoticeText::from("name: ").peer(name_label(name));
    if let Some(peer) = peer {
        lines.push(format!("user hash: {}", peer.identity_hash).into());
        lines.push(name_row(peer.display_name.as_deref()));
        lines.push(format!("trust: {trust}").into());
        lines.push(format!("protocol: {}", peer.protocol_version).into());
        if let Some(line) = peer.compatibility_line() {
            lines.push(line.into());
        }
        lines.push(format!("hops: {}", hops_cell(hops)).into());
        let mut line = format!("last seen: {}", age_text(now, peer.last_seen));
        // A farewell outranks `stale` here as in `.mesh people list`; `superseded` outranks both.
        let state = match (successor, peer.left_at) {
            (None, Some(left_at)) => Some(left_state(now, left_at)),
            _ => row_state(peer, successor, now),
        };
        if let Some(state) = state {
            line.push(' ');
            line.push_str(&state);
        }
        lines.push(line.into());
    }
    match knock {
        KnockLookup::Knocked(knock) => {
            if peer.is_none() {
                lines.push(format!("user hash: {}", knock.identity_hash).into());
                lines.push(name_row(knock.display_name.as_deref()));
                lines.push(
                    format!("trust: {trust} (seen only in its request to be trusted)").into(),
                );
            }
            let age = knock
                .received_at
                .time()
                .map(|then| age_text(now, then))
                .unwrap_or_else(|| "unknown".to_string());
            lines.push(
                NoticeText::from(format!("asked to be trusted: {age}, intro: ")).peer(
                    peer_line(knock.intro.as_deref(), KNOCK_INTRO_MAX_CHARS)
                        .unwrap_or_else(|| "(none)".to_string()),
                ),
            );
        }
        KnockLookup::NotKnocked => lines.push("asked to be trusted: no".into()),
        KnockLookup::Unreadable => lines.push(
            "asked to be trusted: unknown (the list of requests to be trusted is unreadable)"
                .into(),
        ),
    }
    lines.push("Names and intros are those sessions' own text.".into());
    joined_text(lines, "\n")
}

/// Every line that names a session `<user> / <session>` puts its short hash after the
/// name once, and only when the name does not already end on it. The expected lines are
/// spelled out, never built by the code under test.
#[cfg(test)]
mod session_hash_once_tests {
    use super::*;
    use crate::mesh::decline::PeerDecline;
    use crate::mesh::message::{RecipientReport, SendOutcome};

    const DEST: &str = "5e6f7a8b5e6f7a8b5e6f7a8b5e6f7a8b";
    const UNNAMED: &str = "ab12cd34 / 5e6f7a8b";
    const NAMED: &str = "Ann / laptop";

    fn outcome() -> SendOutcome {
        SendOutcome {
            id: "0123456789abcdef0123456789abcdef".to_string(),
            via: PeerVia::Direct,
            departed: None,
        }
    }

    #[test]
    fn each_line_names_an_unnamed_session_by_its_hash_once_and_a_named_one_with_it() {
        let now = SystemTime::now();
        let cases: Vec<(String, &str)> = vec![
            (
                sending_notice(UNNAMED, DEST).plain(),
                "Sending your answer to ab12cd34 / 5e6f7a8b over the mesh...",
            ),
            (
                sending_notice(NAMED, DEST).plain(),
                "Sending your answer to Ann / laptop (5e6f7a8b) over the mesh...",
            ),
            (
                follow_up_notice(UNNAMED, DEST).plain(),
                "Sending your follow-up to ab12cd34 / 5e6f7a8b over the mesh...",
            ),
            (
                follow_up_notice(NAMED, DEST).plain(),
                "Sending your follow-up to Ann / laptop (5e6f7a8b) over the mesh...",
            ),
            (
                sent_line(&outcome(), DEST, UNNAMED, "ab12cd34", now).plain(),
                "Sent 01234567 to ab12cd34 / 5e6f7a8b (via direct).",
            ),
            (
                sent_line(&outcome(), DEST, NAMED, "Ann", now).plain(),
                "Sent 01234567 to Ann / laptop (5e6f7a8b, via direct).",
            ),
            (
                reply_sent_line("0123456789abcdef", DEST, UNNAMED, "q1", "direct").plain(),
                "Sent 01234567 to ab12cd34 / 5e6f7a8b as a reply to q1 (via direct).",
            ),
            (
                thread_follow_up_line(&outcome(), DEST, NAMED, "fedcba9876543210", now).plain(),
                "Sent 01234567 to Ann / laptop (5e6f7a8b) in thread fedcba98 (via direct); its reply lands in that thread, and `.mesh messaging inbox` shows it.",
            ),
            (
                dismiss_all_row("q1", UNNAMED, DEST, "2m ago").plain(),
                "  q1 . ab12cd34 / 5e6f7a8b . asked 2m ago",
            ),
            (
                send_confirmation(UNNAMED, DEST, "trusted").plain(),
                "This sends your text to ab12cd34 / 5e6f7a8b (trust: trusted) over the mesh.",
            ),
            (
                send_confirmation(NAMED, DEST, "trusted").plain(),
                "This sends your text to Ann / laptop (5e6f7a8b, trust: trusted) over the mesh.",
            ),
            (with_hash(UNNAMED, DEST), "ab12cd34 / 5e6f7a8b"),
            (with_hash(NAMED, DEST), "Ann / laptop (5e6f7a8b)"),
        ];
        for (shown, expected) in cases {
            assert_eq!(shown, expected);
        }
    }

    /// A bulletin row names the session once, and the refusal or silence after it says
    /// what happened without naming the session again.
    #[test]
    fn a_broadcast_row_names_the_session_once() {
        let own = "cd".repeat(16);
        let row = |outcome: RecipientOutcome| RecipientReport {
            destination: DEST.to_string(),
            display_name: None,
            outcome,
        };
        let outcome = BroadcastOutcome {
            id: "b1".repeat(16),
            recipients: vec![
                row(RecipientOutcome::NotTrustedByPeer(PeerDecline::refused(
                    DEST,
                    Some(UNNAMED),
                    own.clone(),
                ))),
                row(RecipientOutcome::NoAnswer(
                    PeerDecline::silent(DEST, own.clone()).named(Some(UNNAMED)),
                )),
            ],
        };

        let text = render_broadcast(&outcome, |_| UNNAMED.to_string()).plain();

        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines[0],
            format!(
                "  ab12cd34 / 5e6f7a8b: refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
            )
        );
        assert_eq!(
            lines[1],
            format!(
                "  ab12cd34 / 5e6f7a8b: no answer: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
            )
        );
    }
}

#[cfg(test)]
mod tests;
