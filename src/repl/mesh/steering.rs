use super::steering_command::{AUTONOMOUS, EXCLUDE, GRANT, GROUP, INCLUDE, LIST, LOG, REVOKE};
use super::*;
use crate::config::{SteeringSource, refresh_mesh_snapshot};
use crate::mesh::capped_peer_text;
use crate::mesh::message::PEER_LINE_MAX_CHARS;
use crate::mesh::steering::grant_bound_text;
use crate::mesh::steering::review::{ReviewRecord, ReviewStore};
use crate::mesh::trust::{SteeringAct, SteeringGrant};
use crate::utils::create_abort_signal;
use std::collections::BTreeSet;

const MAX_PER_HOUR: &str = "--max-per-hour";
const THIS_SESSION: &str = "--this-session";

pub(super) const GRANT_NEEDS_A_PROMPT: &str = "Standard input is not a terminal, so there is no prompt to answer; steering is granted only at a prompt.";
pub(super) const NO_SESSION_TO_SAVE: &str = "This REPL runs no session to save the exclusion with, so nothing was changed; leave out --this-session to refuse it in every session of yours.";
pub(super) const NO_SESSION_FOR_SETTING: &str = "This REPL runs no session to save the setting with, so nothing was changed; start or load one with .session first.";
/// The `.mesh config show` row of `session_steering_text`, named apart from the
/// `steering.*` setting rows it sits under.
pub(super) const SESSION_STEERING_ROW: &str = "steering in this session";

fn said(text: impl Into<NoticeText>) -> CoreOutcome {
    CoreOutcome {
        text: text.into(),
        warnings: Vec::new(),
    }
}

/// A steering verb's target, after the `user` or `session` word its usage puts first, and
/// the flags it read.
#[derive(Debug, Default, PartialEq, Eq)]
struct SteeringArgs {
    target: String,
    max_per_hour: Option<u32>,
    this_session: bool,
}

/// `<reach> <target>` and the flags in `flags`, in any order. `None` when nothing or no
/// target was typed, for the caller to print the usage.
fn parse_steering_args(
    rest: Option<&str>,
    verb: &str,
    reach: &str,
    flags: &[&str],
) -> Result<Option<SteeringArgs>> {
    let mut tokens = split_tokens(rest.unwrap_or("")).into_iter();
    let Some(first) = tokens.next() else {
        return Ok(None);
    };
    if first != reach {
        return Err(unexpected(&first, GROUP, verb));
    }
    let mut target = None;
    let mut args = SteeringArgs::default();
    while let Some(token) = tokens.next() {
        if !token.starts_with("--") {
            if target.is_some() {
                return Err(unexpected(&token, GROUP, verb));
            }
            target = Some(token);
            continue;
        }
        if !flags.contains(&token.as_str()) {
            return Err(unexpected(&token, GROUP, verb));
        }
        if token == THIS_SESSION {
            args.this_session = true;
            continue;
        }
        let value = tokens
            .next()
            .filter(|value| !value.starts_with("--"))
            .ok_or_else(|| {
                anyhow!(
                    "'{MAX_PER_HOUR}' needs a value. {}",
                    render_verb_help(GROUP, verb)
                )
            })?;
        let bound = value.parse().map_err(|_| {
            anyhow!(
                "'{value}' is not a whole number: {MAX_PER_HOUR} takes how many times an hour, 0 for no limit."
            )
        })?;
        args.max_per_hour = Some(bound);
    }
    Ok(target.map(|target| SteeringArgs { target, ..args }))
}

/// Shows what a steering grant lets the user do and asks; the answer is the only consent,
/// so there is no flag that stands in for it and no prompt means no grant.
pub(super) fn steering_grant(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(args) = parse_steering_args(rest, GRANT, "user", &[MAX_PER_HOUR])? else {
        MeshOutput.usage(GROUP, GRANT);
        return Ok(());
    };
    let store = trust_store(&ctx.app)?;
    let (identity, via) = user_target(ctx, &args.target)?;
    let ask = steering_grant_confirm(
        &ctx.app,
        &store,
        &identity,
        via.as_deref(),
        args.max_per_hour,
    )?;
    let Ask { confirm, question } = match ask {
        Confirmation::Needed(ask) => ask,
        Confirmation::Settled(lines) => {
            for line in lines {
                MeshOutput.say(line);
            }
            return Ok(());
        }
    };
    let preview = out_text_shown(&confirm.text().plain());
    let confirmed = match confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &preview,
        &question,
        "steering grant",
        false,
    ) {
        Err(err) if err.downcast_ref::<NoTerminal>().is_some() => {
            out_text(GRANT_NEEDS_A_PROMPT);
            false
        }
        answer => answer?,
    };
    if !confirmed {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_always(steering_grant_core(
        &cx,
        &identity,
        args.max_per_hour,
        model_steering_hint(ctx),
        Consent::Yes,
    )?);
    Ok(())
}

/// The warning a steering grant to `identity` is put under and the question it asks, or
/// the refusal when `identity` cannot be granted steering. `via` is the session the user
/// was named by, which the warning names first.
pub(crate) fn steering_grant_confirm(
    app: &AppState,
    store: &TrustStore,
    identity: &str,
    via: Option<&str>,
    max_per_hour: Option<u32>,
) -> Result<Confirmation<Ask>> {
    store.check_steerable(identity, SteeringAct::Grant)?;
    let namer = trust_namer(app, store);
    let user = namer.user(Some(identity));
    let default = app.config.mesh.steering.max_per_hour;
    let now = SystemTime::now();
    let bound = grant_bound_text(
        &SteeringGrant {
            granted_at: now,
            max_per_hour,
        },
        default,
    );
    let mut preview = via_session_clause(&namer, identity, via);
    preview.push_str(&format!(
        "This lets {user} (user ID {identity}) steer your working model. A proposal from any session of {user}, whatever model drives it and however it was prompted, is put to the model working for you here, which answers it and acts on it without asking you first. Your own instructions to that model are the only limit on what it may agree to. The grant's bound is {bound}."
    ));
    if let Some(old) = store.steering_grant(identity) {
        preview.push_str(&format!(
            " It replaces the grant {user} holds now, made {}, bound {}.",
            age_text(now, old.granted_at),
            grant_bound_text(&old, default)
        ));
    }
    Ok(Confirmation::Needed(Ask {
        confirm: Confirm::YesNo(preview.into()),
        question: format!("Let every session of {user} steer your working model?"),
    }))
}

/// Writes the steering grant, replacing one `identity` holds. `model_hint` is the
/// `model_steering_hint_text` of the model the caller runs, added to the line it reports.
pub(crate) fn steering_grant_core(
    cx: &CoreCx<'_>,
    identity: &str,
    max_per_hour: Option<u32>,
    model_hint: Option<String>,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let user = trust_namer(cx.app, &store).user(Some(identity));
    let now = SystemTime::now();
    let bound = grant_bound_text(
        &SteeringGrant {
            granted_at: now,
            max_per_hour,
        },
        cx.app.config.mesh.steering.max_per_hour,
    );
    let replaces = if store.steering_grant(identity).is_some() {
        "; it replaces the grant they held"
    } else {
        ""
    };
    store.grant_steering(identity, max_per_hour, now)?;
    let mut line = format!(
        "Granted {user} steering, bound {bound}{replaces}. .mesh steering revoke user {identity} takes it back."
    );
    if !cx.app.config.mesh.steering.enabled {
        line.push_str(
            " (steering is off on this Coyote: set mesh.steering.enabled: true in config.yaml)",
        );
    }
    if let Some(hint) = model_hint {
        line.push_str(&format!(" ({hint})"));
    }
    Ok(said(line))
}

/// `model: not steering-capable (<model>)` when the current model could not take a steer.
fn model_steering_hint(ctx: &RequestContext) -> Option<String> {
    model_steering_hint_text(ctx.model_can_steer(), &ctx.current_model().id())
}

/// `model: not steering-capable (<model_id>)` unless the model can take a steer.
pub(crate) fn model_steering_hint_text(model_can_steer: bool, model_id: &str) -> Option<String> {
    (!model_can_steer).then(|| format!("model: not steering-capable ({model_id})"))
}

/// Takes back the grant alone and says so; the user's exclusions stay for a later grant.
pub(super) fn steering_revoke(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(args) = parse_steering_args(rest, REVOKE, "user", &[])? else {
        MeshOutput.usage(GROUP, REVOKE);
        return Ok(());
    };
    // An off mesh is refused before the target is resolved, not after.
    trust_store(&ctx.app)?;
    let (identity, _) = user_target(ctx, &args.target)?;
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_always(steering_revoke_core(&cx, &identity)?);
    Ok(())
}

/// Takes back the steering grant of `identity`, saying what it was and how many of the
/// user's exclusions stay.
pub(crate) fn steering_revoke_core(cx: &CoreCx<'_>, identity: &str) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let held = store.steering_grant(identity);
    store.revoke_steering(identity)?;
    let user = trust_namer(cx.app, &store).user(Some(identity));
    let made = held.map_or_else(String::new, |grant| {
        format!(
            ", made {}, bound {}",
            age_text(SystemTime::now(), grant.granted_at),
            grant_bound_text(&grant, cx.app.config.mesh.steering.max_per_hour)
        )
    });
    let mut line = format!(
        "Took back the steering grant of {user}{made}: no session of theirs steers your working model now."
    );
    let kept = store
        .steering_records()
        .exclusions
        .get(identity)
        .map_or(0, |excluded| excluded.len());
    if kept > 0 {
        line.push_str(&format!(
            " Their {} {} for a later grant; .mesh steering list shows them.",
            plural(
                kept,
                "session-address exclusion",
                "session-address exclusions"
            ),
            if kept == 1 { "stays" } else { "stay" }
        ));
    }
    Ok(said(line))
}

/// The user a session address belongs to: the proven one, else the one a trust record
/// binds it to.
fn user_of_session(app: &AppState, store: &TrustStore, destination: &str) -> Option<String> {
    proven_identity_of_session(app, destination).or_else(|| {
        store
            .records()
            .into_iter()
            .find(|record| record.tier == Tier::Destination && record.hash == destination)
            .and_then(|record| record.identity)
    })
}

/// `user_of_session`, or the refusal an exclusion gets for a session of no user you know.
fn excludable_user(app: &AppState, store: &TrustStore, destination: &str) -> Result<String> {
    user_of_session(app, store, destination).ok_or_else(|| {
        anyhow!(
            "No user you know has the session address {destination}, so it cannot be kept out of steering; .mesh people list shows the users and sessions you know."
        )
    })
}

/// Refuses steering from one session of a user you know: in every session of yours
/// through the trust list, or with `--this-session` in this session only, saved with it.
pub(super) fn steering_exclude(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(args) = parse_steering_args(rest, EXCLUDE, "session", &[THIS_SESSION])? else {
        MeshOutput.usage(GROUP, EXCLUDE);
        return Ok(());
    };
    // An off mesh is refused before the target is resolved, not after.
    trust_store(&ctx.app)?;
    let destination = destination_hash(ctx, &args.target)?;
    let outcome = if args.this_session {
        steering_exclude_this_session(ctx, &destination)?
    } else {
        let abort = create_abort_signal();
        let cx = CoreCx {
            app: &ctx.app,
            abort: &abort,
            prompter: ctx.prompter.as_ref(),
        };
        steering_exclude_core(&cx, &destination)?
    };
    say_outcome_always(outcome);
    Ok(())
}

/// Refuses steering from the session at `destination` in every session of yours, through
/// the trust list.
pub(crate) fn steering_exclude_core(cx: &CoreCx<'_>, destination: &str) -> Result<CoreOutcome> {
    let store = trust_store(cx.app)?;
    let identity = excludable_user(cx.app, &store, destination)?;
    let who = trust_namer(cx.app, &store).who(Some(&identity), destination);
    Ok(said(
        if store.exclude_destination(&identity, destination)? {
            format!(
                "Steering from {who} is refused in every session of yours, now and after a restart. .mesh steering include session {destination} lifts it."
            )
        } else {
            format!(
                "{who} is kept out of steering in every session of yours already. {NOTHING_CHANGED}"
            )
        },
    ))
}

/// Refuses steering from the session at `destination` in this session only; the
/// exclusion lives in the session, which only the context can rewrite.
pub(crate) fn steering_exclude_this_session(
    ctx: &mut RequestContext,
    destination: &str,
) -> Result<CoreOutcome> {
    let store = trust_store(&ctx.app)?;
    let identity = excludable_user(&ctx.app, &store, destination)?;
    let who = trust_namer(&ctx.app, &store).who(Some(&identity), destination);
    store.check_steerable(&identity, SteeringAct::Exclude)?;
    if store.is_excluded(&identity, destination) {
        return Ok(said(format!(
            "{who} is kept out of steering in every session of yours already, this one included. {NOTHING_CHANGED}"
        )));
    }
    let mut added = false;
    let saved = ctx.update_session_steering(|steering| {
        added = steering.excluded.insert(destination.to_string());
    })?;
    if !saved {
        bail!(NO_SESSION_TO_SAVE);
    }
    Ok(said(if added {
        format!(
            "Steering from {who} is refused in this session only; the exclusion is saved with the session. .mesh steering include session {destination} lifts it."
        )
    } else {
        format!("{who} is kept out of steering in this session already. {NOTHING_CHANGED}")
    }))
}

/// Lifts the exclusion of a session address from both scopes, whichever user's list
/// holds it, and says which it lifted.
pub(super) fn steering_include(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(args) = parse_steering_args(rest, INCLUDE, "session", &[])? else {
        MeshOutput.usage(GROUP, INCLUDE);
        return Ok(());
    };
    // An off mesh is refused before the target is resolved, not after.
    trust_store(&ctx.app)?;
    let destination = destination_hash(ctx, &args.target)?;
    say_outcome_always(steering_include_apply(ctx, &destination)?);
    Ok(())
}

/// Lifts the exclusion of `destination` in every session of yours and in this one, and
/// says which it lifted; the session's half lives in the session, which only the context
/// can rewrite.
pub(crate) fn steering_include_apply(
    ctx: &mut RequestContext,
    destination: &str,
) -> Result<CoreOutcome> {
    let store = trust_store(&ctx.app)?;
    let is_destination = |excluded: &String| excluded.eq_ignore_ascii_case(destination);
    let mut everywhere = false;
    for (identity, excluded) in store.steering_records().exclusions {
        if excluded.iter().any(is_destination) {
            everywhere |= store.include_destination(&identity, destination)?;
        }
    }
    let here = ctx.session_exclusions().iter().any(is_destination)
        && ctx.update_session_steering(|steering| {
            steering
                .excluded
                .retain(|excluded| !is_destination(excluded));
        })?;
    let who = session_who(&ctx.app, &store, destination);
    let lifted = match (everywhere, here) {
        (false, false) => {
            return Ok(said(format!(
                "{who} is not kept out of steering, in every session of yours or in this one. {NOTHING_CHANGED}"
            )));
        }
        (true, true) => {
            "the exclusion for every session of yours and the one for this session are lifted"
        }
        (true, false) => "the exclusion for every session of yours is lifted",
        (false, true) => "the exclusion for this session is lifted",
    };
    Ok(said(format!(
        "Steering from {who} is no longer refused: {lifted}."
    )))
}

/// The grants, then the session addresses kept out in every session of yours, then the
/// ones kept out in this session only, each section saying `none` when it is empty, and
/// last the steering in effect for this session.
pub(super) fn steering_list(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], GROUP, LIST)?;
    let store = trust_store(&ctx.app)?;
    let listing = steering_listing(&ctx.app, &store, &ctx.session_exclusions());
    let mut here_line = format!("This session: {}", session_steering_text(ctx));
    if let Some(hint) = model_steering_hint(ctx) {
        here_line.push_str(&format!("; {hint}"));
    }
    out_text(&format!(
        "{}\n{here_line}",
        listing.render(SystemTime::now())
    ));
    Ok(())
}

/// A steering grant as `.mesh steering list` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantRow {
    pub(crate) name: String,
    pub(crate) identity: String,
    pub(crate) granted_at: SystemTime,
    /// `grant_bound_text` of the grant against the `mesh.steering.max_per_hour` setting.
    pub(crate) bound: String,
}

/// A session address kept out of steering, and who it belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExclusionRow {
    pub(crate) who: String,
    pub(crate) destination: String,
}

/// The grants and the session addresses kept out of steering, in every session of yours
/// and in this one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SteeringListing {
    pub(crate) grants: Vec<GrantRow>,
    pub(crate) everywhere: Vec<ExclusionRow>,
    pub(crate) this_session: Vec<ExclusionRow>,
}

impl SteeringListing {
    /// The three sections of `.mesh steering list`, each saying `none` when it is empty,
    /// with the grants' ages counted to `now`.
    fn render(&self, now: SystemTime) -> String {
        let none = || "  none".to_string();
        let exclusion = |row: &ExclusionRow| format!("  {}  {}", row.who, row.destination);

        let mut lines = vec!["Steering grants:".to_string()];
        if self.grants.is_empty() {
            lines.push(none());
        }
        for grant in &self.grants {
            lines.push(format!(
                "  {}  user ID {}  granted {}  {}",
                grant.name,
                grant.identity,
                age_text(now, grant.granted_at),
                grant.bound
            ));
        }

        lines.push("Kept out of steering in every session of yours:".to_string());
        if self.everywhere.is_empty() {
            lines.push(none());
        }
        lines.extend(self.everywhere.iter().map(exclusion));

        lines.push("Kept out of steering in this session:".to_string());
        if self.this_session.is_empty() {
            lines.push(none());
        }
        lines.extend(self.this_session.iter().map(exclusion));
        lines.join("\n")
    }
}

/// The steering grants and exclusions the trust list holds, and `session_exclusions`, the
/// session addresses this session keeps out.
pub(crate) fn steering_listing(
    app: &AppState,
    store: &TrustStore,
    session_exclusions: &BTreeSet<String>,
) -> SteeringListing {
    let namer = trust_namer(app, store);
    let records = store.steering_records();
    let default = app.config.mesh.steering.max_per_hour;
    let grants = records
        .grants
        .iter()
        .map(|(identity, grant)| GrantRow {
            name: namer.user(Some(identity)),
            identity: identity.clone(),
            granted_at: grant.granted_at,
            bound: grant_bound_text(grant, default),
        })
        .collect();
    let everywhere = records
        .exclusions
        .iter()
        .flat_map(|(identity, excluded)| {
            excluded.iter().map(|destination| ExclusionRow {
                who: namer.who(Some(identity), destination).to_string(),
                destination: destination.clone(),
            })
        })
        .collect();
    let this_session = session_exclusions
        .iter()
        .map(|destination| ExclusionRow {
            who: session_who(app, store, destination).to_string(),
            destination: destination.clone(),
        })
        .collect();
    SteeringListing {
        grants,
        everywhere,
        this_session,
    }
}

/// The steers this instance settled that the review store still keeps, oldest first.
pub(super) fn steering_log(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], GROUP, LOG)?;
    let rows = steering_log_rows(&ctx.app, SystemTime::now())?;
    MeshOutput.say(settled_steers_text(&rows));
    Ok(())
}

/// A settled steer as `.mesh steering log` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SettledSteer {
    pub(crate) who: String,
    pub(crate) identity: String,
    pub(crate) destination: String,
    /// The steer's title, or its question when it has none, cleaned and cut for one line.
    pub(crate) asked: Option<String>,
    /// The answer, cleaned to one line but whole.
    pub(crate) answer: Option<String>,
    /// How long ago it was settled, or the stored stamp as it stands when that does not
    /// parse.
    pub(crate) settled_at: String,
    /// `ReviewRecord::settled_text`: how the steer was settled and by whom.
    pub(crate) settled: String,
}

/// The steers this instance settled that the review store still keeps, oldest first, their
/// settled times counted to `now`.
pub(crate) fn steering_log_rows(app: &AppState, now: SystemTime) -> Result<Vec<SettledSteer>> {
    let runtime = live_runtime(app)?;
    let records =
        ReviewStore::new(runtime.cache_dir(), &runtime.current_instance_id()).list(now)?;
    Ok(settled_steers(&records, &runtime.namer(), now))
}

fn settled_steers(records: &[ReviewRecord], namer: &Namer, now: SystemTime) -> Vec<SettledSteer> {
    records
        .iter()
        .map(|record| {
            let (identity, destination) = (record.handle.identity(), record.handle.destination());
            SettledSteer {
                who: namer.who(Some(identity), destination).to_string(),
                identity: identity.to_string(),
                destination: destination.to_string(),
                asked: [&record.title, &record.question]
                    .into_iter()
                    .find_map(|words| capped_peer_text(words, PEER_LINE_MAX_CHARS))
                    .map(|asked| asked.text),
                answer: capped_peer_text(&record.answer, usize::MAX).map(|answer| answer.text),
                settled_at: parse_rfc3339(&record.answered_at)
                    .map_or_else(|| record.answered_at.clone(), |at| age_text(now, at)),
                settled: record.settled_text(),
            }
        })
        .collect()
}

/// Each steer as a line naming its sender and when it was settled, then what it asked,
/// then who settled it and the answer. What the peer wrote and the answer are quoted as
/// they stand.
fn settled_steers_text(rows: &[SettledSteer]) -> NoticeText {
    let mut text = NoticeText::from("Steers settled in the last seven days:");
    if rows.is_empty() {
        return text.frame("\n  none");
    }
    for row in rows {
        text = text.frame("\n  ").peer(row.who.clone()).frame(format!(
            "  user ID {}  session address {}  settled {}",
            row.identity, row.destination, row.settled_at
        ));
        if let Some(asked) = &row.asked {
            text = text
                .frame("\n    \"")
                .peer(asked.replace('"', "'"))
                .frame("\"");
        }
        text = text.frame(format!("\n    {}", row.settled));
        if let Some(answer) = &row.answer {
            text = text.frame(": ").peer(answer.clone());
        }
    }
    text
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

/// The `mesh.steering.enabled` opt-in, this session's switch, and the autonomous-turn
/// value in effect with where it came from. `list` and `.mesh config show` both print
/// it, so a session's effective value never shows under a config setting's name.
pub(super) fn session_steering_text(ctx: &RequestContext) -> String {
    let (autonomous, source) = ctx.autonomous_turns();
    let source = match source {
        SteeringSource::Session => "session",
        SteeringSource::Config => "config",
    };
    format!(
        "opt-in: {}; switch: {}; autonomous: {} ({source})",
        on_off(ctx.app.config.mesh.steering.enabled),
        on_off(ctx.steering_switch()),
        on_off(autonomous)
    )
}

/// Turns steering on or off for this session alone, saved with it; the grants and
/// exclusions stay as they are.
pub(super) fn steering_set_switch(
    ctx: &mut RequestContext,
    rest: Option<&str>,
    on: bool,
) -> Result<()> {
    live(ctx)?;
    parse_args(rest, &[], GROUP, on_off(on))?;
    say_outcome_always(steering_switch_apply(ctx, on)?);
    Ok(())
}

/// Turns steering on or off for this session and saves it with the session, refusing
/// when there is no session to save it with.
pub(crate) fn steering_switch_apply(ctx: &mut RequestContext, on: bool) -> Result<CoreOutcome> {
    live(ctx)?;
    let changed = ctx.steering_switch() != on;
    let saved = ctx.update_session_steering(|steering| {
        if changed {
            steering.switch = Some(on);
        }
    })?;
    if !saved {
        bail!(NO_SESSION_FOR_SETTING);
    }
    if !changed {
        return Ok(said(format!(
            "Steering is {} in this session already. {NOTHING_CHANGED}",
            on_off(on)
        )));
    }
    refresh_mesh_snapshot(ctx);
    if !on {
        return Ok(said(
            "Steering is off in this session: proposals go to you as ordinary questions, whatever the grants, and the setting is saved with the session. .mesh steering on turns it back on.",
        ));
    }
    let mut line = "Steering is on in this session again: the users you granted may steer it, and the setting is saved with the session.".to_string();
    if !ctx.app.config.mesh.steering.enabled {
        line.push_str(
            " You have not opted in, so nothing steers it until mesh.steering.enabled is true in config.yaml.",
        );
    }
    Ok(said(line))
}

/// Saves whether a steer may start a turn in this session on its own, which beats the
/// `mesh.steering.autonomous_turns` setting for it from then on.
pub(super) fn steering_autonomous(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    live(ctx)?;
    let mut tokens = split_tokens(rest.unwrap_or("")).into_iter();
    let on = match tokens.next().as_deref() {
        None => {
            MeshOutput.usage(GROUP, AUTONOMOUS);
            return Ok(());
        }
        Some("on") => true,
        Some("off") => false,
        Some(other) => return Err(unexpected(other, GROUP, AUTONOMOUS)),
    };
    if let Some(extra) = tokens.next() {
        return Err(unexpected(&extra, GROUP, AUTONOMOUS));
    }
    say_outcome_always(steering_autonomous_apply(ctx, on)?);
    Ok(())
}

/// Saves whether a steer may start a turn in this session on its own, refusing when there
/// is no session to save it with.
pub(crate) fn steering_autonomous_apply(ctx: &mut RequestContext, on: bool) -> Result<CoreOutcome> {
    live(ctx)?;
    let unchanged = ctx.autonomous_turns() == (on, SteeringSource::Session);
    let saved = ctx.update_session_steering(|steering| steering.autonomous = Some(on))?;
    if !saved {
        bail!(NO_SESSION_FOR_SETTING);
    }
    if unchanged {
        return Ok(said(format!(
            "Autonomous turns are {} in this session already. {NOTHING_CHANGED}",
            on_off(on)
        )));
    }
    refresh_mesh_snapshot(ctx);
    let what = if on {
        "a steer may start a turn on its own"
    } else {
        "a steer never starts a turn on its own"
    };
    Ok(said(format!(
        "Autonomous turns are {} in this session: {what}. The setting is saved with the session and beats mesh.steering.autonomous_turns; .mesh steering autonomous {} changes it.",
        on_off(on),
        on_off(!on)
    )))
}

#[cfg(test)]
mod tests;
