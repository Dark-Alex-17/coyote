use super::*;
use crate::mesh::trust::{SteeringAct, SteeringGrant};

const MAX_PER_HOUR: &str = "--max-per-hour";
const THIS_SESSION: &str = "--this-session";

pub(super) const GRANT_NEEDS_A_PROMPT: &str = "Standard input is not a terminal, so there is no prompt to answer; steering is granted only at a prompt.";
pub(super) const NO_SESSION_TO_SAVE: &str = "This REPL runs no session to save the exclusion with, so nothing was changed; leave out --this-session to refuse it in every session of yours.";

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
        return Err(unexpected(&first, "steering", verb));
    }
    let mut target = None;
    let mut args = SteeringArgs::default();
    while let Some(token) = tokens.next() {
        if !token.starts_with("--") {
            if target.is_some() {
                return Err(unexpected(&token, "steering", verb));
            }
            target = Some(token);
            continue;
        }
        if !flags.contains(&token.as_str()) {
            return Err(unexpected(&token, "steering", verb));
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
                    render_verb_help("steering", verb)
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
    let Some(args) = parse_steering_args(rest, "grant", "user", &[MAX_PER_HOUR])? else {
        MeshOutput.usage("steering", "grant");
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let (identity, via) = user_target(ctx, &args.target)?;
    store.check_steerable(&identity, SteeringAct::Grant)?;
    let namer = trust_namer(ctx, &store);
    let user = namer.user(Some(&identity));
    let default = ctx.app.config.mesh.steering.max_per_hour;
    let now = SystemTime::now();
    let bound = bound_text(
        &SteeringGrant {
            granted_at: now,
            max_per_hour: args.max_per_hour,
        },
        default,
    );
    let replaced = store.steering_grant(&identity);
    let mut preview = via_session_clause(&namer, &identity, via.as_deref());
    preview.push_str(&format!(
        "This lets {user} (user ID {identity}) steer your working model. A proposal from any session of {user}, whatever model drives it and however it was prompted, is put to the model working for you here, which answers it and acts on it without asking you first. Your own instructions to that model are the only limit on what it may agree to. The grant's bound is {bound}."
    ));
    if let Some(old) = &replaced {
        preview.push_str(&format!(
            " It replaces the grant {user} holds now, made {}, bound {}.",
            age_text(now, old.granted_at),
            bound_text(old, default)
        ));
    }
    let preview = out_text_shown(&preview);
    let question = format!("Let every session of {user} steer your working model?");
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
    store.grant_steering(&identity, args.max_per_hour, now)?;
    let replaces = if replaced.is_some() {
        "; it replaces the grant they held"
    } else {
        ""
    };
    out_text(&format!(
        "Granted {user} steering, bound {bound}{replaces}. .mesh steering revoke user {identity} takes it back."
    ));
    Ok(())
}

/// Takes back the grant alone and says so; the user's exclusions stay for a later grant.
pub(super) fn steering_revoke(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(args) = parse_steering_args(rest, "revoke", "user", &[])? else {
        MeshOutput.usage("steering", "revoke");
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let (identity, _) = user_target(ctx, &args.target)?;
    let held = store.steering_grant(&identity);
    store.revoke_steering(&identity)?;
    let user = trust_namer(ctx, &store).user(Some(&identity));
    let made = held.map_or_else(String::new, |grant| {
        format!(
            ", made {}, bound {}",
            age_text(SystemTime::now(), grant.granted_at),
            bound_text(&grant, ctx.app.config.mesh.steering.max_per_hour)
        )
    });
    let mut line = format!(
        "Took back the steering grant of {user}{made}: no session of theirs steers your working model now."
    );
    let kept = store
        .steering_records()
        .exclusions
        .get(&identity)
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
    out_text(&line);
    Ok(())
}

/// The user a session address belongs to: the proven one, else the one a trust record
/// binds it to.
fn user_of_session(ctx: &RequestContext, store: &TrustStore, destination: &str) -> Option<String> {
    proven_identity_of_session(ctx, destination).or_else(|| {
        store
            .records()
            .into_iter()
            .find(|record| record.tier == Tier::Destination && record.hash == destination)
            .and_then(|record| record.identity)
    })
}

/// Refuses steering from one session of a user you know: in every session of yours
/// through the trust list, or with `--this-session` in this session only, saved with it.
pub(super) fn steering_exclude(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(args) = parse_steering_args(rest, "exclude", "session", &[THIS_SESSION])? else {
        MeshOutput.usage("steering", "exclude");
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let destination = destination_hash(ctx, &args.target)?;
    let Some(identity) = user_of_session(ctx, &store, &destination) else {
        bail!(
            "No user you know has the session address {destination}, so it cannot be kept out of steering; .mesh people list shows the users and sessions you know."
        );
    };
    let who = trust_namer(ctx, &store).who(Some(&identity), &destination);
    let lift = format!(".mesh steering include session {destination} lifts it.");
    if args.this_session {
        store.check_steerable(&identity, SteeringAct::Exclude)?;
        if store.is_excluded(&identity, &destination) {
            out_text(&format!(
                "{who} is kept out of steering in every session of yours already, this one included. {NOTHING_CHANGED}"
            ));
            return Ok(());
        }
        let mut added = false;
        let saved = ctx.update_session_steering(|steering| {
            added = steering.excluded.insert(destination.clone());
        })?;
        if !saved {
            bail!(NO_SESSION_TO_SAVE);
        }
        out_text(&if added {
            format!(
                "Steering from {who} is refused in this session only; the exclusion is saved with the session. {lift}"
            )
        } else {
            format!("{who} is kept out of steering in this session already. {NOTHING_CHANGED}")
        });
        return Ok(());
    }
    out_text(&if store.exclude_destination(&identity, &destination)? {
        format!(
            "Steering from {who} is refused in every session of yours, now and after a restart. {lift}"
        )
    } else {
        format!(
            "{who} is kept out of steering in every session of yours already. {NOTHING_CHANGED}"
        )
    });
    Ok(())
}

/// Lifts the exclusion of a session address from both scopes, whichever user's list
/// holds it, and says which it lifted.
pub(super) fn steering_include(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(args) = parse_steering_args(rest, "include", "session", &[])? else {
        MeshOutput.usage("steering", "include");
        return Ok(());
    };
    let store = trust_store(ctx)?;
    let destination = destination_hash(ctx, &args.target)?;
    let mut everywhere = false;
    for (identity, excluded) in store.steering_records().exclusions {
        if excluded.contains(&destination) {
            everywhere |= store.include_destination(&identity, &destination)?;
        }
    }
    let here = ctx.session_exclusions().contains(&destination)
        && ctx.update_session_steering(|steering| {
            steering
                .excluded
                .retain(|excluded| !excluded.eq_ignore_ascii_case(&destination));
        })?;
    let who = session_who(ctx, &store, &destination);
    let lifted = match (everywhere, here) {
        (false, false) => {
            out_text(&format!(
                "{who} is not kept out of steering, in every session of yours or in this one. {NOTHING_CHANGED}"
            ));
            return Ok(());
        }
        (true, true) => {
            "the exclusion for every session of yours and the one for this session are lifted"
        }
        (true, false) => "the exclusion for every session of yours is lifted",
        (false, true) => "the exclusion for this session is lifted",
    };
    out_text(&format!(
        "Steering from {who} is no longer refused: {lifted}."
    ));
    Ok(())
}

/// The grants, then the session addresses kept out in every session of yours, then the
/// ones kept out in this session only, each section saying `none` when it is empty.
pub(super) fn steering_list(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], "steering", "list")?;
    let store = trust_store(ctx)?;
    let namer = trust_namer(ctx, &store);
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
            session_who(ctx, &store, destination)
        ));
    }
    out_text(&lines.join("\n"));
    Ok(())
}

#[cfg(test)]
mod tests;
