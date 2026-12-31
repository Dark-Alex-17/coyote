use super::*;
use crate::mesh::doctor::{
    CheckStatus, DoctorReport, diagnose, diagnose_person, local_facts, person_facts,
};
use crate::utils::create_abort_signal;

const LOCAL_HEADING: &str = "Checking this session's mesh:";

/// This session's checks. `enabled_in_config` comes from the config file, which decides
/// whether the mesh is set to start even after `.mesh off` turned it off for this session.
pub(crate) async fn doctor_local(cx: &CoreCx<'_>, enabled_in_config: bool) -> DoctorReport {
    let runtime = cx.app.mesh.get();
    let wider = match runtime {
        Some(_) => Some(network::wider_network_now(&cx.app.config.mesh.rnsd).await),
        None => None,
    };
    diagnose(&local_facts(runtime.as_deref(), enabled_in_config, wider).await)
}

/// The checks between this session and the one at `destination`. Fails with the mesh off
/// or when `destination` is this session.
pub(crate) async fn doctor_person(cx: &CoreCx<'_>, destination: &str) -> Result<DoctorReport> {
    let runtime = live_runtime(cx.app)?;
    refuse_own_session(&runtime, destination)?;
    let facts = person_facts(&runtime, destination)
        .await
        .ok_or_else(|| anyhow!(own_session_refusal(destination)))?;
    Ok(diagnose_person(&facts))
}

/// `.mesh doctor [<who>]`: this session's checks, or the ones between you and one other
/// session. Nothing is sent to anyone; the one question goes to the local mesh service.
pub(super) async fn doctor(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let tokens = rest.map(split_tokens).unwrap_or_default();
    let who = match tokens.as_slice() {
        [] => None,
        [who] => Some(who.as_str()),
        [_, extra, ..] => return Err(unexpected(extra, "", "doctor")),
    };
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    // With the mesh off no session can be checked, and its own report says how to join.
    let (Some(runtime), Some(who)) = (ctx.app.mesh.get(), who) else {
        let report = doctor_local(&cx, ctx.mesh_enabled_in_config).await;
        MeshOutput.say(render_report(
            NoticeText::from(LOCAL_HEADING),
            &report,
            None,
        ));
        return Ok(());
    };
    let destination = destination_hash(ctx, who)?;
    let report = doctor_person(&cx, &destination).await?;
    let name = runtime.who_at(&destination).to_string();
    let heading = NoticeText::from("Checking ")
        .peer(name.as_str())
        .frame(format!("{}:", hash_after(&name, &destination)));
    MeshOutput.say(render_report(heading, &report, Some(&destination)));
    Ok(())
}

/// The report under `heading`: one line per check with a text mark, its next step under
/// it, then the tally. A step's `<who>` names `session` by its short hash.
pub(super) fn render_report(
    heading: NoticeText,
    report: &DoctorReport,
    session: Option<&str>,
) -> NoticeText {
    let mut lines = vec![heading];
    let (mut failed, mut warned, mut passed) = (0, 0, 0);
    for check in &report.checks {
        let mark = match check.status {
            CheckStatus::Ok => {
                passed += 1;
                "pass"
            }
            CheckStatus::Warn => {
                warned += 1;
                "warn"
            }
            CheckStatus::Fail => {
                failed += 1;
                "FAIL"
            }
        };
        lines.push(format!("  {mark}  {}: {}", check.what, check.detail).into());
        if let Some(step) = check.next_step {
            let step = match session {
                Some(session) => step.replace("<who>", short(session)),
                None => step.to_string(),
            };
            lines.push(format!("        next step: {step}").into());
        }
    }
    lines.push(format!("Summary: {failed} failed, {warned} to look at, {passed} passed.").into());
    joined_text(lines, "\n")
}

#[cfg(test)]
mod tests;
