//! The access verbs' cores and the confirmations shown before them. Nothing here prompts:
//! a confirmation is text, and a core returns what it did. Only `knock_core` prints, its
//! progress lines while it waits, through the `.mesh` output `capture_core` collects. A
//! core that takes a yes takes any `Consent`, since being called with one is the
//! agreement; a core whose consent is a typed token checks the token against the state it
//! reads itself.

use super::*;

/// A confirmation that asks: the text shown, then the question put.
pub(crate) struct Ask {
    pub(crate) confirm: Confirm,
    pub(crate) question: String,
}

/// What a confirmation comes to: `T` to show, or the lines that end the command with
/// nothing to change.
pub(crate) enum Confirmation<T> {
    Needed(T),
    Settled(Vec<NoticeText>),
}

fn said(text: impl Into<NoticeText>) -> CoreOutcome {
    CoreOutcome {
        text: text.into(),
        warnings: Vec::new(),
    }
}

/// The requests to be trusted as `.mesh access requests` lists them. It changes nothing,
/// so it takes no consent.
pub(super) async fn knocks_core(cx: &CoreCx<'_>) -> Result<CoreOutcome> {
    let runtime = live_runtime(cx.app)?;
    let now = SystemTime::now();
    let records = runtime.pending_knocks(now)?;
    let dropped = runtime.dropped_knocks(Instant::now());
    Ok(said(render_knocks(
        &runtime.namer(),
        &records,
        now,
        &dropped,
    )))
}

pub(crate) fn knock_confirm(target: &KnockTarget) -> Ask {
    Ask {
        confirm: Confirm::YesNo(knock_confirmation(
            &target.name,
            &target.destination,
            target.trust,
            target.intro.as_str(),
        )),
        question: "Ask to be trusted?".to_string(),
    }
}

pub(crate) async fn knock_core(
    cx: &CoreCx<'_>,
    target: KnockTarget,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let KnockTarget {
        destination,
        peer,
        asked,
        intro,
        name,
        ..
    } = target;
    let runtime = live_runtime(cx.app)?;
    let route = match route_to(&runtime, &destination, asked, cx.abort).await {
        Ok(route) => route,
        Err(Unrouted::NoAnswer) => {
            let text = format!(
                "{}{} {KNOCK_UNREACHABLE_TAIL}",
                unreachable_head(&destination),
                left_mesh_hint(Some(&peer), SystemTime::now())
            );
            return Err(session_led_or_plain(text, &name, &destination));
        }
        Err(Unrouted::Interrupted) => return Ok(said("Request interrupted.")),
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
        _ = wait_user_interrupt(Some(cx.abort)) => return Ok(said("Request interrupted.")),
    };
    match outcome {
        Ok(outcome) => Ok(said(knock_report(&name, &outcome))),
        Err(err) => Err(QuotingError::wrap(err.notice())),
    }
}

/// `.mesh access ask`: finds the session at `destination`, hands its confirmation to
/// `agree` for the consent, then sends the request. `None` when nothing was sent: Ctrl-C
/// ended the wait, which has been said, or `agree` gave no consent.
pub(crate) async fn ask_core(
    cx: &CoreCx<'_>,
    destination: String,
    intro: &str,
    agree: impl FnOnce(Ask) -> Result<Option<Consent>>,
) -> Result<Option<CoreOutcome>> {
    let Some(target) = knock_target(cx.app, cx.abort, destination, intro).await? else {
        return Ok(None);
    };
    let Some(consent) = agree(knock_confirm(&target))? else {
        return Ok(None);
    };
    knock_core(cx, target, consent).await.map(Some)
}

pub(crate) fn trust_session_confirm(app: &AppState, store: &TrustStore, destination: &str) -> Ask {
    let refused = store.records().iter().any(|record| {
        record.tier == Tier::Destination && record.hash == destination && record.denied
    });
    let who = session_who(app, store, destination);
    let mut preview = format!(
        "This trusts {who}: that session can message you, ask your envoy and fetch the files you share."
    );
    if refused {
        preview.push_str(" This also lifts the block on it.");
    }
    Ask {
        confirm: Confirm::YesNo(preview.into()),
        question: format!("Trust {who}?"),
    }
}

pub(crate) async fn trust_session_core(
    cx: &CoreCx<'_>,
    destination: &str,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let outcome = store.trust_destination(
        mesh,
        destination,
        TrustOptions::default(),
        SystemTime::now(),
    )?;
    reset_knock_surfacing(cx.app, &outcome.identity_hash);
    fetch_cards_after_grant(
        cx.app,
        &outcome.identity_hash,
        Some(&outcome.destination_hash),
    );
    let namer = trust_namer(cx.app, &store);
    let mut lines = vec![trusted_destination_line(&store, &namer, &outcome)];
    if outcome.deny_lifted {
        lines.push("The block on this session is lifted.".to_string());
    }
    lines.extend(
        outcome
            .superseded
            .iter()
            .map(|old| superseded_line(old, grants_all(&store, &old.bound_identity))),
    );
    Ok(said(lines.join("\n")))
}

pub(crate) fn trust_user_confirm(
    app: &AppState,
    store: &TrustStore,
    identity: &str,
    via: Option<&str>,
) -> Result<Confirmation<Ask>> {
    let mesh: &dyn LiveMesh = app.mesh.as_ref();
    let own_identity = live_runtime(app)?.fingerprint() == identity;
    let namer = trust_namer(app, store);
    let words = UserWords::of(&namer, identity);
    let UserWords {
        user,
        every_session,
        theirs,
        ..
    } = &words;
    if own_identity && grants_all(store, identity) {
        return Ok(Confirmation::Settled(vec![
            format!(
                "This is you, and every session of yours is trusted already, so nothing was changed; .mesh access revoke user {identity} takes that back."
            )
            .into(),
        ]));
    }
    let mut preview = via_session_clause(&namer, identity, via);
    preview.push_str(&format!(
        "This trusts {user}, covering {every_session}, now and later: each can message you, ask your envoy and fetch the files you share. Should {user} ever change keys, you are told when a session is seen under the new one, but nothing is marked; .mesh access trust session <who> is the grant that keeps a mark."
    ));
    let refused = store.denied_destinations_of(mesh, identity)?.len();
    if refused > 0 {
        preview.push_str(&format!(
            " {} of {theirs} stay blocked; .mesh access unblock session <who> lifts each.",
            plural(refused, "session", "sessions")
        ));
    }
    Ok(Confirmation::Needed(Ask {
        confirm: Confirm::YesNo(preview.into()),
        question: format!("Trust {every_session}, now and later?"),
    }))
}

pub(crate) async fn trust_user_core(
    cx: &CoreCx<'_>,
    identity: &str,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let own_identity = live_runtime(cx.app)?.fingerprint() == identity;
    let namer = trust_namer(cx.app, &store);
    let words = UserWords::of(&namer, identity);
    let UserWords { user, theirs, .. } = &words;
    let change =
        store.trust_identity(mesh, identity, TrustOptions::default(), SystemTime::now())?;
    reset_knock_surfacing(cx.app, identity);
    fetch_cards_after_grant(cx.app, identity, None);
    let mut lines = vec![format!(
        "Trusted {user}, every session of {theirs}, now and later - {}.",
        change_text(change)
    )];
    if own_identity {
        lines.push(OWN_IDENTITY_TRUSTED.to_string());
    }
    Ok(said(lines.join("\n")))
}

pub(crate) fn untrust_session_confirm(
    app: &AppState,
    store: &TrustStore,
    destination: &str,
) -> Result<Ask> {
    let mesh: &dyn LiveMesh = app.mesh.as_ref();
    let preview = store.untrust_destination(mesh, destination, true)?;
    let namer = trust_namer(app, store);
    let who = namer.who(Some(&preview.identity), destination);
    let disclosure = format!(
        "{REVOKES_LEAD}{who}{REVOKES_MIDDLE}{}{REVOKES_TAIL}{}",
        who.user,
        untrusted_tail(destination, preview.deny_stays)
    );
    Ok(Ask {
        confirm: Confirm::YesNo(disclosure.into()),
        question: format!("Revoke {who}?"),
    })
}

pub(crate) async fn untrust_session_core(
    cx: &CoreCx<'_>,
    destination: &str,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let namer = trust_namer(cx.app, &store);
    let outcome = store.untrust_destination(mesh, destination, false)?;
    reset_knock_surfacing(cx.app, &outcome.identity);
    let who = namer.who(Some(&outcome.identity), destination);
    Ok(said(format!(
        "Revoked {who}: {} stays known and can ask again. {}",
        who.user,
        untrusted_tail(destination, outcome.deny_stays)
    )))
}

fn revoke_token(identity: &str) -> String {
    format!("revoke-{}", short(identity))
}

/// How a revoked user stands afterwards, in the dry run and in the line that follows the
/// write.
fn revoke_known_tail(namer: &Namer, identity: &str, user: &str) -> String {
    if namer.is_you(identity) {
        "Your other sessions on this config dir can no longer message this one.".to_string()
    } else {
        format!(
            "{user} stays known but not trusted: they cannot message you or use anything you share, and when they ask to be trusted again, .mesh access requests lists it. Their name and what your envoy remembers of them stay; .mesh access forget user {identity} erases those too."
        )
    }
}

/// The dry run of `.mesh access revoke user`, naming the token that consents to it. The
/// store's dry run is the refusal check and names what goes. `via` is the session the user
/// was named by, which the dry run names first.
pub(crate) fn untrust_user_confirm(
    app: &AppState,
    store: &TrustStore,
    identity: &str,
    via: Option<&str>,
) -> Result<Confirm> {
    let mesh: &dyn LiveMesh = app.mesh.as_ref();
    let now = SystemTime::now();
    let preview = store.untrust_identity(mesh, identity, true)?;
    let namer = trust_namer(app, store);
    let words = UserWords::of(&namer, identity);
    let UserWords {
        user,
        every_session,
        theirs,
        their,
        ..
    } = &words;
    let expected = revoke_token(identity);
    let records = store.records();
    let mut lines = vec![format!(
        "{}Revoking {user} takes back:",
        via_session_clause(&namer, identity, via)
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
    if let Some((records, _)) = steering_records(their, &preview.delegations) {
        lines.push(format!("  {records}"));
    }
    lines.push(revoke_known_tail(&namer, identity, user));
    lines.push(format!(
        "{DRY_RUN_NOTHING_CHANGED} To revoke, run: .mesh access revoke user {identity} --confirm {expected}"
    ));
    Ok(Confirm::Typed {
        token: expected,
        text: lines.join("\n").into(),
    })
}

/// Every grant goes, the one for every session and each session's own, while the user
/// stays known but not trusted: their requests to be trusted are still listed, and their
/// names and the envoy memory of them stay for `access forget`.
pub(crate) async fn untrust_user_core(
    cx: &CoreCx<'_>,
    identity: &str,
    consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    // The store's dry run refuses a user with nothing left to revoke.
    store.untrust_identity(mesh, identity, true)?;
    let namer = trust_namer(cx.app, &store);
    let words = UserWords::of(&namer, identity);
    let UserWords {
        user,
        theirs,
        their,
        ..
    } = &words;
    let expected = revoke_token(identity);
    let token = match consent {
        Consent::Token(token) => token,
        Consent::Yes => return Err(user_token_not_yes("revoke")),
    };
    if token != expected {
        bail!(
            "'{token}' is not the token for {user}; run .mesh access revoke user {identity} --confirm {expected}"
        );
    }
    let known_tail = revoke_known_tail(&namer, identity, user);
    let revoked = store.untrust_identity(mesh, identity, false)?;
    reset_knock_surfacing(cx.app, identity);
    let what = match (revoked.was_granting, revoked.removed.len()) {
        (true, 0) => format!("the trust in every session of {theirs} is gone"),
        (true, n) => format!(
            "the trust in every session of {theirs} and in {} is gone",
            plural(n, "session on its own", "sessions on their own")
        ),
        (false, 0) => format!("no session of {theirs} was trusted"),
        (false, n) => format!(
            "the trust in {} of {theirs} is gone",
            plural(n, "session", "sessions")
        ),
    };
    let steering = steering_records_line(their, &revoked.delegations, true);
    Ok(said(format!(
        "Revoked {user}: {what}.{steering} {known_tail} .mesh access trust user {identity} trusts them again."
    )))
}

fn nothing_stale(threshold_text: &str) -> String {
    format!("No trusted session has gone unseen for {threshold_text}; nothing to drop.")
}

/// The dry run of `.mesh access revoke --stale`: what would go, and the token that removes
/// exactly that many.
pub(crate) fn prune_confirm(
    app: &AppState,
    store: &TrustStore,
    older_than: Option<Duration>,
) -> Result<Confirmation<Confirm>> {
    let mesh: &dyn LiveMesh = app.mesh.as_ref();
    let now = SystemTime::now();
    let threshold = older_than.unwrap_or(PRUNE_DEFAULT_OLDER_THAN);
    let threshold_text = older_than_text(threshold);
    let stale = store.prune_destinations(mesh, threshold, now, true)?;
    if stale.is_empty() {
        return Ok(Confirmation::Settled(vec![
            nothing_stale(&threshold_text).into(),
        ]));
    }
    let namer = trust_namer(app, store);
    let records = store.records();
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
    Ok(Confirmation::Needed(Confirm::Typed {
        token: format!("prune-{}", stale.len()),
        text: lines.join("\n").into(),
    }))
}

/// The token, not a yes, is the consent, and it is checked against a fresh count so a
/// list that moved since the dry run is never pruned blind.
pub(crate) async fn prune_core(
    cx: &CoreCx<'_>,
    older_than: Option<Duration>,
    consent: Consent,
) -> Result<CoreOutcome> {
    let token = match consent {
        Consent::Token(token) => token,
        Consent::Yes => return Err(stale_token_not_yes()),
    };
    let expected = prune_token_count(&token)?;
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let now = SystemTime::now();
    let threshold = older_than.unwrap_or(PRUNE_DEFAULT_OLDER_THAN);
    let stale = store.prune_destinations(mesh, threshold, now, true)?;
    if expected != stale.len() {
        bail!(
            "The stale list has changed since the dry run (now {}, token names {expected}); run .mesh access revoke --stale again for a fresh token.",
            stale.len()
        );
    }
    if stale.is_empty() {
        return Ok(said(nothing_stale(&older_than_text(threshold))));
    }
    let namer = trust_namer(cx.app, &store);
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
    let mut warnings = Vec::new();
    match live_runtime(cx.app)?.prune_knocks(now) {
        Ok(0) => {}
        Ok(dropped) => lines.push(format!(
            "Dropped {} that had expired.",
            plural(dropped, "request to be trusted", "requests to be trusted")
        )),
        Err(err) => warnings.push(
            format!("The expired requests to be trusted could not be dropped: {err:#}").into(),
        ),
    }
    Ok(CoreOutcome {
        text: lines.join("\n").into(),
        warnings,
    })
}

fn forget_token(identity: &str) -> String {
    format!("forget-{}", short(identity))
}

/// What `.mesh access forget user` would erase of a user, read before any of it goes: the
/// sweep erases the names these lines are written with.
struct ForgetSurvey {
    namer: Namer,
    user: String,
    records: Vec<TrustRecord>,
    preview: Forgotten,
    knocks: usize,
    claims: usize,
    memory: Option<Result<RememberedOf, EnvoyMemoryError>>,
}

/// Refuses a user of whom nothing is recorded, with nothing to forget.
fn forget_survey(
    runtime: &MeshRuntime,
    mesh: &dyn LiveMesh,
    store: &TrustStore,
    identity: &str,
    now: SystemTime,
) -> Result<ForgetSurvey> {
    let namer = runtime.namer();
    let user = namer.user(Some(identity));
    let preview = store.forget_identity(mesh, identity, true)?;
    let knocks = runtime
        .pending_knocks(now)
        .context("The list of requests to be trusted could not be read")?
        .into_iter()
        .filter(|knock| knock.identity_hash == identity)
        .count();
    let claims = runtime.memory().claim_count(identity);
    let memory = store.remembered_envoy_threads(identity);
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
    Ok(ForgetSurvey {
        records: store.records(),
        namer,
        user,
        preview,
        knocks,
        claims,
        memory,
    })
}

/// One row per thing `forgotten` holds of the user, named as `survey` read them.
fn forget_erased_lines(
    survey: &ForgetSurvey,
    identity: &str,
    now: SystemTime,
    forgotten: &Forgotten,
    knocks: usize,
    claims: usize,
) -> Vec<String> {
    let ForgetSurvey {
        namer,
        user,
        records,
        ..
    } = survey;
    let mut lines = Vec::new();
    if forgotten.identity_record {
        lines.push(format!("  the record of {user}  {identity}"));
    }
    for hash in &forgotten.instances {
        let record = records.iter().find(|record| record.hash == *hash);
        lines.push(format!(
            "  {}  last seen {}{}  {hash}",
            record.map_or_else(
                || namer.who(Some(identity), hash).to_string(),
                |record| record_label(namer, record)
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
                namer.who(Some(identity), hash)
            ));
        }
    }
    if forgotten.blocked {
        lines.push(format!("  the block on {user}"));
    }
    if forgotten.names {
        lines.push("  the names of this user and their sessions".to_string());
    }
    if let Some((records, _)) = steering_records("their", &forgotten.delegations) {
        lines.push(format!("  {records}"));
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
}

/// The dry run of `.mesh access forget user`, naming the token that consents to it. `via`
/// is the session the user was named by, which the dry run names first.
pub(crate) fn forget_confirm(
    app: &AppState,
    store: &TrustStore,
    identity: &str,
    via: Option<&str>,
) -> Result<Confirm> {
    let runtime = live_runtime(app)?;
    let now = SystemTime::now();
    let survey = forget_survey(&runtime, app.mesh.as_ref(), store, identity, now)?;
    let user = &survey.user;
    let expected = forget_token(identity);
    let mut lines = vec![format!(
        "{}Forgetting {user} erases:",
        via_session_clause(&survey.namer, identity, via)
    )];
    lines.extend(forget_erased_lines(
        &survey,
        identity,
        now,
        &survey.preview,
        survey.knocks,
        survey.claims,
    ));
    match &survey.memory {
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
    if let Some(Ok(remembered)) = &survey.memory
        && let Some(stores) = unreadable_memory_stores(remembered.unreadable_stores)
    {
        lines.push(format!("  {stores}"));
    }
    lines.push(format!(
        "{DRY_RUN_NOTHING_CHANGED} To erase everything you know of {user}, run: .mesh access forget user {identity} --confirm {expected}"
    ));
    Ok(Confirm::Typed {
        token: expected,
        text: lines.join("\n").into(),
    })
}

/// The trust store is swept first and the knock gate after it, so a request to be trusted
/// that lands between the two is filed against a stranger and kept. The remembered
/// attachments, grants and access requests are swept third.
pub(crate) async fn forget_core(
    cx: &CoreCx<'_>,
    identity: &str,
    consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let runtime = live_runtime(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let now = SystemTime::now();
    let survey = forget_survey(&runtime, mesh, &store, identity, now)?;
    let user = &survey.user;
    let expected = forget_token(identity);
    let token = match consent {
        Consent::Token(token) => token,
        Consent::Yes => return Err(user_token_not_yes("forget")),
    };
    if token != expected {
        bail!(
            "'{token}' is not the token for {user}; run .mesh access forget user {identity} --confirm {expected}"
        );
    }
    let forgotten = store.forget_identity(mesh, identity, false)?;
    let knocks = runtime.forget_knocks_from(identity);
    let claims = runtime.memory().forget_identity(identity);
    runtime.forget_card_cadence(identity);
    let mut lines = vec![format!("{FORGOT_LEAD}{user}{FORGOT_TAIL}")];
    lines.extend(forget_erased_lines(
        &survey,
        identity,
        now,
        &forgotten,
        *knocks.as_ref().unwrap_or(&0),
        claims,
    ));
    lines.extend(envoy_memory_sweep_line(
        identity,
        survey.memory,
        store.remembered_envoy_threads(identity),
    ));
    let mut warnings = Vec::new();
    if let Err(err) = knocks {
        warnings.push(
            format!(
                "The list of requests to be trusted could not be rewritten, so theirs may still be listed: {err:#}; .mesh access forget user {identity} again rewrites it."
            )
            .into(),
        );
    }
    Ok(CoreOutcome {
        text: lines.join("\n").into(),
        warnings,
    })
}

pub(crate) fn block_session_confirm(
    app: &AppState,
    store: &TrustStore,
    destination: &str,
    note: Option<&str>,
) -> Result<Confirmation<Ask>> {
    let mesh: &dyn LiveMesh = app.mesh.as_ref();
    let preview = store.deny_destination(mesh, destination, None, SystemTime::now(), true)?;
    let namer = trust_namer(app, store);
    let who = namer.who(preview.identity.as_deref(), destination);
    // A note is the one thing a repeat block changes; without one there is nothing to ask.
    if preview.already_denied && !preview.record_removed && note.is_none() {
        return Ok(Confirmation::Settled(vec![
            format!("{who} is already blocked.").into(),
            NOTHING_CHANGED.into(),
        ]));
    }
    let user_clause = preview.identity.as_ref().map_or_else(String::new, |_| {
        format!("; {} is otherwise unchanged", who.user)
    });
    let disclosure = format!(
        "This blocks {who}: it is refused and its requests to be trusted are ignored, and any trust you gave it goes{user_clause}."
    );
    Ok(Confirmation::Needed(Ask {
        confirm: Confirm::YesNo(disclosure.into()),
        question: format!("Block {who}?"),
    }))
}

pub(crate) async fn block_session_core(
    cx: &CoreCx<'_>,
    destination: &str,
    note: Option<String>,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let namer = trust_namer(cx.app, &store);
    let outcome = store.deny_destination(mesh, destination, note, SystemTime::now(), false)?;
    if let Some(identity) = &outcome.identity {
        reset_knock_surfacing(cx.app, identity);
    }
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
    Ok(said(lines.join("\n")))
}

/// A repeat block without a note settles with nothing to ask. The person's names stay;
/// only `access forget` erases them.
pub(crate) fn block_user_confirm(
    app: &AppState,
    store: &TrustStore,
    target: UserTarget<'_>,
    note: Option<&str>,
) -> Confirmation<Ask> {
    let identity = target.identity;
    let namer = trust_namer(app, store);
    let words = UserWords::of(&namer, identity);
    let UserWords {
        user,
        theirs,
        their,
        ..
    } = &words;
    // A note is the one thing a repeat block changes; without one there is nothing to ask.
    if note.is_none() && store.is_blocked_identity(identity) {
        return Confirmation::Settled(vec![
            format!("{user} is already blocked.").into(),
            NOTHING_CHANGED.into(),
        ]);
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
    memory_clause.push_str(&steering_records_line(
        their,
        &store.delegations_of(identity),
        false,
    ));
    let disclosure = format!(
        "{}This blocks {user}: every session of {theirs}, now and later, is refused, {their} requests to be trusted are dropped without a word, and any trust you gave {} goes{memory_clause}",
        via_session_clause(&namer, identity, target.via),
        if namer.is_you(identity) {
            "your sessions"
        } else {
            "them or their sessions"
        }
    );
    Confirmation::Needed(Ask {
        confirm: Confirm::YesNo(disclosure.into()),
        question: format!("Block {user} and every session of {theirs}, now and later?"),
    })
}

pub(crate) async fn block_user_core(
    cx: &CoreCx<'_>,
    identity: &str,
    note: Option<String>,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let namer = trust_namer(cx.app, &store);
    let words = UserWords::of(&namer, identity);
    let UserWords {
        user,
        theirs,
        their,
        ..
    } = &words;
    let memory = store.remembered_envoy_threads(identity);
    let blocked = store.block_identity(mesh, identity, note, SystemTime::now())?;
    let removed = &blocked.removed;
    reset_knock_surfacing(cx.app, identity);
    let mut lines = vec![format!(
        "Blocked {user}: every session of {theirs} is refused.{} .mesh access unblock user {identity} lifts it.",
        steering_records_line(their, &blocked.delegations, true)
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
    Ok(said(lines.join("\n")))
}

pub(crate) fn unblock_session_confirm(
    app: &AppState,
    store: &TrustStore,
    destination: &str,
) -> Result<Ask> {
    let mesh: &dyn LiveMesh = app.mesh.as_ref();
    let preview = store.undeny_destination(mesh, destination, true)?;
    let who = session_who(app, store, destination);
    let disclosure = format!(
        "This lifts the block on {who}; afterwards {}",
        unblocked_standing(&trust_namer(app, store), destination, &preview)
    );
    Ok(Ask {
        confirm: Confirm::YesNo(disclosure.into()),
        question: format!("Unblock {who}?"),
    })
}

pub(crate) async fn unblock_session_core(
    cx: &CoreCx<'_>,
    destination: &str,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let namer = trust_namer(cx.app, &store);
    let who = session_who(cx.app, &store, destination);
    let outcome = store.undeny_destination(mesh, destination, false)?;
    Ok(said(format!(
        "Unblocked {who}; {}",
        unblocked_standing(&namer, destination, &outcome)
    )))
}

pub(crate) fn unblock_user_confirm(
    app: &AppState,
    store: &TrustStore,
    identity: &str,
    via: Option<&str>,
) -> Result<Ask> {
    let mesh: &dyn LiveMesh = app.mesh.as_ref();
    let namer = trust_namer(app, store);
    let user = namer.user(Some(identity));
    store.unblock_identity(mesh, identity, true)?;
    let disclosure = format!(
        "{}This lifts the block on {user}, so {} may ask to be trusted again; trust is not restored.",
        via_session_clause(&namer, identity, via),
        UserWords::of(&namer, identity).they
    );
    Ok(Ask {
        confirm: Confirm::YesNo(disclosure.into()),
        question: format!("Unblock {user}?"),
    })
}

pub(crate) async fn unblock_user_core(
    cx: &CoreCx<'_>,
    identity: &str,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let mesh: &dyn LiveMesh = cx.app.mesh.as_ref();
    let user = trust_namer(cx.app, &store).user(Some(identity));
    store.unblock_identity(mesh, identity, false)?;
    Ok(said(format!(
        "Unblocked {user}; nothing is trusted: .mesh access trust user {identity} trusts every session of theirs, .mesh access trust session <who> one of them."
    )))
}
