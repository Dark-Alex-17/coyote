use super::steering_command::{AUTONOMOUS, EXCLUDE, GRANT, GROUP, INCLUDE, LIST, LOG, REVOKE};
use super::*;
use crate::config::{SteeringSource, refresh_mesh_snapshot};
use crate::mesh::capped_peer_text;
use crate::mesh::message::PEER_LINE_MAX_CHARS;
use crate::mesh::steering::review::{self, AnsweredBy, ReviewRecord, ReviewStore};
use crate::mesh::trust::{SteeringAct, SteeringGrant};
use crate::utils::create_abort_signal;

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

/// `6 per hour` or `unlimited`, the grant's own bound or else `default`, the
/// `mesh.steering.max_per_hour` setting, which is then named as yours.
fn bound_text(grant: &SteeringGrant, default: u32) -> String {
    let bound = match grant.max_per_hour_or(default) {
        0 => "unlimited".to_string(),
        n => format!("{n} per hour"),
    };
    match grant.max_per_hour {
        Some(_) => bound,
        None => format!("{bound} (your default)"),
    }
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
    let bound = bound_text(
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
            bound_text(&old, default)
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
    let bound = bound_text(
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
    (!model_can_steer).then(|| format!("model: not steering-capable ({})", model_id))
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
            bound_text(&grant, cx.app.config.mesh.steering.max_per_hour)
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
    let namer = trust_namer(&ctx.app, &store);
    let records = store.steering_records();
    let now = SystemTime::now();
    let default = ctx.app.config.mesh.steering.max_per_hour;
    let none = || "  none".to_string();

    let mut lines = vec!["Steering grants:".to_string()];
    if records.grants.is_empty() {
        lines.push(none());
    }
    for (identity, grant) in &records.grants {
        lines.push(format!(
            "  {}  user ID {identity}  granted {}  {}",
            namer.user(Some(identity)),
            age_text(now, grant.granted_at),
            bound_text(grant, default)
        ));
    }

    lines.push("Kept out of steering in every session of yours:".to_string());
    if records.exclusions.is_empty() {
        lines.push(none());
    }
    for (identity, excluded) in &records.exclusions {
        for destination in excluded {
            lines.push(format!(
                "  {}  {destination}",
                namer.who(Some(identity), destination)
            ));
        }
    }

    lines.push("Kept out of steering in this session:".to_string());
    let here = ctx.session_exclusions();
    if here.is_empty() {
        lines.push(none());
    }
    for destination in &here {
        lines.push(format!(
            "  {}  {destination}",
            session_who(&ctx.app, &store, destination)
        ));
    }
    let mut here_line = format!("This session: {}", session_steering_text(ctx));
    if let Some(hint) = model_steering_hint(ctx) {
        here_line.push_str(&format!("; {hint}"));
    }
    lines.push(here_line);
    out_text(&lines.join("\n"));
    Ok(())
}

/// The steers this instance settled that the review store still keeps, oldest first.
pub(super) fn steering_log(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], GROUP, LOG)?;
    let runtime = live(ctx)?;
    let now = SystemTime::now();
    let records =
        ReviewStore::new(runtime.cache_dir(), &runtime.current_instance_id()).list(now)?;
    MeshOutput.say(review_log_text(&records, &runtime.namer(), now));
    Ok(())
}

/// `answered by your model`, `declined by you` and the like.
fn settled_text(record: &ReviewRecord) -> String {
    let settled = match record.disposition {
        review::Disposition::Answered => "answered",
        review::Disposition::Declined => "declined",
        review::Disposition::Dismissed => "dismissed",
    };
    let by = match record.answered_by {
        AnsweredBy::Owner => "you",
        AnsweredBy::Model => "your model",
        AnsweredBy::Envoy => "your envoy",
    };
    format!("{settled} by {by}")
}

/// Each steer as a line naming its sender and when it was settled, then its title, or its
/// question when it has none, cut for one line, then who settled it and the answer whole.
/// What the peer wrote and the answer are quoted as they stand.
fn review_log_text(records: &[ReviewRecord], namer: &Namer, now: SystemTime) -> NoticeText {
    let mut text = NoticeText::from("Steers settled in the last seven days:");
    if records.is_empty() {
        return text.frame("\n  none");
    }
    for record in records {
        let (identity, destination) = (record.handle.identity(), record.handle.destination());
        let settled_at = parse_rfc3339(&record.answered_at)
            .map_or_else(|| record.answered_at.clone(), |at| age_text(now, at));
        text = text
            .frame("\n  ")
            .peer(namer.who(Some(identity), destination).to_string())
            .frame(format!(
                "  user ID {identity}  session address {destination}  settled {settled_at}"
            ));
        let asked = [&record.title, &record.question]
            .into_iter()
            .find_map(|words| capped_peer_text(words, PEER_LINE_MAX_CHARS));
        if let Some(asked) = asked {
            text = text
                .frame("\n    \"")
                .peer(asked.text.replace('"', "'"))
                .frame("\"");
        }
        text = text.frame(format!("\n    {}", settled_text(record)));
        if let Some(answer) = capped_peer_text(&record.answer, usize::MAX) {
            text = text.frame(": ").peer(answer.text);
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
        out_text(&format!(
            "Steering is {} in this session already. {NOTHING_CHANGED}",
            on_off(on)
        ));
        return Ok(());
    }
    refresh_mesh_snapshot(ctx);
    if !on {
        out_text(
            "Steering is off in this session: proposals go to you as ordinary questions, whatever the grants, and the setting is saved with the session. .mesh steering on turns it back on.",
        );
        return Ok(());
    }
    let mut line = "Steering is on in this session again: the users you granted may steer it, and the setting is saved with the session.".to_string();
    if !ctx.app.config.mesh.steering.enabled {
        line.push_str(
            " You have not opted in, so nothing steers it until mesh.steering.enabled is true in config.yaml.",
        );
    }
    out_text(&line);
    Ok(())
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
    let unchanged = ctx.autonomous_turns() == (on, SteeringSource::Session);
    let saved = ctx.update_session_steering(|steering| steering.autonomous = Some(on))?;
    if !saved {
        bail!(NO_SESSION_FOR_SETTING);
    }
    if unchanged {
        out_text(&format!(
            "Autonomous turns are {} in this session already. {NOTHING_CHANGED}",
            on_off(on)
        ));
        return Ok(());
    }
    refresh_mesh_snapshot(ctx);
    let what = if on {
        "a steer may start a turn on its own"
    } else {
        "a steer never starts a turn on its own"
    };
    out_text(&format!(
        "Autonomous turns are {} in this session: {what}. The setting is saved with the session and beats mesh.steering.autonomous_turns; .mesh steering autonomous {} changes it.",
        on_off(on),
        on_off(!on)
    ));
    Ok(())
}

#[cfg(test)]
mod tests;
