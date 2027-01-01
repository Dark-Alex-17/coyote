use super::*;
use crate::mesh::CorrelationOpen;
use crate::mesh::message::PeekedEntry;
use crate::mesh::notify::work_notice_of;
use crate::mesh::pending::{Answered, DEFAULT_COLLECT_TIMEOUT, SentBy};
use crate::mesh::work::constants::WORK_PROFILE_MAX_CHARS;
use crate::mesh::work::fields::{
    FailureReason, FieldsRefusal, ParamDescriptor, ParamType, unix_secs,
};
use crate::mesh::work::requester::{
    CANCEL_TEXT, CancelDraft, DraftError, TaskDraft, described_params,
};
use crate::utils::create_abort_signal;
use serde_json::{Map, Value};

const TASKS_TABLE_HEADER: [&str; 5] = ["task", "worker", "profile", "state", "last notice"];

/// A refusal reason this session does not know is the worker's own text, shown cut to this.
const REFUSAL_SHOWN_MAX_CHARS: usize = 64;

const TASK_REFUSAL_TAIL: &str = "A task goes only to a session you trust.";

pub(crate) const NOTHING_SENT: &str = "Nothing was sent.";

pub(crate) const TASK_SEND_QUESTION: &str = "Send the task?";

/// Where a task this session sent stands, as `.mesh task list` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TaskState {
    Sent,
    Accepted,
    /// The worker asked something back. Only a sent or accepted task can be cancelled.
    Escalated,
    Answered,
    /// The result came back failed, refused or over budget.
    Failed,
}

impl TaskState {
    #[cfg(test)]
    const ALL: [TaskState; 5] = [
        Self::Sent,
        Self::Accepted,
        Self::Escalated,
        Self::Answered,
        Self::Failed,
    ];

    fn of(correlation: &Correlation) -> Self {
        match correlation.record.state {
            PendingState::Open => Self::Sent,
            PendingState::Accepted => Self::Accepted,
            PendingState::Escalated => Self::Escalated,
            PendingState::Answered => {
                match correlation.reply.as_ref().map(PeerMessage::disposition) {
                    Some(
                        Disposition::Failed | Disposition::Refused | Disposition::BudgetExhausted,
                    ) => Self::Failed,
                    _ => Self::Answered,
                }
            }
        }
    }

    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Accepted => "accepted",
            Self::Escalated => "escalated",
            Self::Answered => "answered",
            Self::Failed => "failed",
        }
    }
}

pub(super) async fn task_send(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let args = parse_task_send_args(rest.unwrap_or(""))?;
    let yes = args.yes;
    let input = TaskSendInput::from(args);
    // A node that is off says so before the session's name is looked up.
    live(ctx)?;
    let destination = destination_hash(ctx, &input.destination)?;
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    let Some((ask, mut task)) = task_send_prepare(&cx, input, &destination).await? else {
        return Ok(());
    };
    for line in std::mem::take(&mut task.preview) {
        MeshOutput.say(line);
    }
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &ask.confirm.text().render(live_prefix()),
        &ask.question,
        "--yes",
        yes,
    )? {
        MeshOutput.say(NOTHING_SENT);
        return Ok(());
    }
    warn_then_say_outcome_lines(task_send_core(&cx, task, Consent::Yes).await?);
    Ok(())
}

/// A `.mesh task send` as typed, less the `--yes` that only the REPL reads.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct TaskSendInput {
    pub(crate) destination: String,
    pub(crate) text: String,
    pub(crate) profile: Option<String>,
    pub(crate) params: Vec<(String, String)>,
    pub(crate) files: Vec<String>,
    pub(crate) expires_in_secs: Option<u64>,
    pub(crate) thread: Option<String>,
}

impl From<TaskSendArgs> for TaskSendInput {
    fn from(args: TaskSendArgs) -> Self {
        let TaskSendArgs {
            destination,
            text,
            profile,
            params,
            files,
            expires_in_secs,
            thread,
            yes: _,
        } = args;
        Self {
            destination,
            text,
            profile,
            params,
            files,
            expires_in_secs,
            thread,
        }
    }
}

/// A task `task_send_prepare` built and checked, for `task_send_core` once the human
/// agrees.
pub(crate) struct PreparedTask {
    out: OutboundPeer,
    destination: String,
    identity: String,
    who: Who,
    first_contact: bool,
    text: String,
    profile: Option<String>,
    /// The lines the question is made of, for a caller that prints them before it asks.
    preview: Vec<NoticeText>,
}

/// What `.mesh task send` runs before it asks: the pre-flight on the session at
/// `destination` (typed as `input.destination`), the task checked against its last card,
/// then the question. `None` when Ctrl-C ended the wait for an unheard session.
pub(crate) async fn task_send_prepare(
    cx: &CoreCx<'_>,
    input: TaskSendInput,
    destination: &str,
) -> Result<Option<(Ask, PreparedTask)>> {
    let runtime = live_runtime(cx.app)?;
    let Some(Contact { asked, .. }) =
        peer_for_contact(&runtime, destination, TASK_REFUSAL_TAIL, cx.abort).await?
    else {
        return Ok(None);
    };
    let who = runtime.who_at(destination);
    let name = who.to_string();
    let Some(identity) = runtime.identity_at(destination) else {
        bail!(
            "The user behind {} is not known yet, so the result of a task could not be matched to it; nothing was sent. `.mesh people info {}` shows what is known of it.",
            with_hash(&name, destination),
            input.destination
        );
    };
    let card = runtime.last_card(destination);
    let declared = card
        .as_ref()
        .and_then(|card| described_params(card, input.profile.as_deref()));
    let attachments = input
        .files
        .iter()
        .map(|path| {
            attachment(
                cx.app,
                path,
                false,
                &runtime.part_limits(),
                runtime.serving().serving_limit(),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let mut preview = vec![task_confirmation(
        &name,
        destination,
        input.profile.as_deref(),
    )];
    preview.extend(
        attachments.iter().map(|attachment| {
            NoticeText::default().peer(attaching_notice(attachment, destination))
        }),
    );
    let now = unix_secs(SystemTime::now());
    let out = TaskDraft {
        profile: input.profile.as_deref(),
        params: typed_params(&input.params, declared),
        expires_in_secs: input.expires_in_secs,
        thread: input.thread,
        files: attachments
            .into_iter()
            .map(|attachment| attachment.part)
            .collect(),
        title: None,
        text: &input.text,
    }
    .build(card.as_ref(), now)
    .map_err(|err| draft_refusal(err, &name, destination, &input.destination))?;
    if let Err(SendError::UnknownThread(thread)) = cx.app.mesh.refuse_unseen_thread(&out) {
        bail!(
            "\"{thread}\" is not a thread this session sent or received; leave `--thread` out to start a new one. Nothing was sent."
        );
    }
    let ask = Ask {
        confirm: Confirm::YesNo(joined_text(preview.iter().cloned(), "\n")),
        question: TASK_SEND_QUESTION.to_string(),
    };
    let task = PreparedTask {
        out,
        destination: destination.to_string(),
        identity,
        who,
        first_contact: asked,
        text: input.text,
        profile: input.profile,
        preview,
    };
    Ok(Some((ask, task)))
}

/// Sends the prepared task and opens its correlation. It returns the sent line and the
/// line naming the commands that follow and stop the task, in that order, one per line.
pub(crate) async fn task_send_core(
    cx: &CoreCx<'_>,
    task: PreparedTask,
    consent: Consent,
) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let runtime = live_runtime(cx.app)?;
    let PreparedTask {
        out,
        destination,
        identity,
        who,
        first_contact,
        text,
        profile,
        ..
    } = task;
    let name = who.to_string();
    let thread = out.thread.as_deref().unwrap_or(&out.id);
    let (sent, ()) = cx
        .app
        .mesh
        .send_tracked(
            &runtime,
            ForegroundLending { first_contact },
            TrackedSend {
                open: Some(TrackedOpen::Required(CorrelationOpen {
                    kind: CorrelationKind::Task,
                    destination: &destination,
                    identity: &identity,
                    id: &out.id,
                    thread,
                    question: &text,
                    now: SystemTime::now(),
                    timeout: DEFAULT_COLLECT_TIMEOUT,
                    profile: profile.as_deref(),
                    sent_by: SentBy::Human,
                })),
                to: &destination,
                out: &out,
                thread: Some(thread),
                sent_by: SentBy::Human,
            },
            |_| (),
            |()| None,
        )
        .await?;
    let outcome = sent.map_err(|err| quoted_send_failure(err, &name))?;
    let follow_up = NoticeText::from(format!(
        "Task {}: `.mesh task list` follows it and `.mesh task cancel {}` stops it.",
        outcome.id, outcome.id
    ));
    Ok(CoreOutcome {
        text: joined_text(
            [
                sent_line(&outcome, &destination, &name, &who.user, SystemTime::now()),
                follow_up,
            ],
            "\n",
        ),
        warnings: Vec::new(),
    })
}

/// The bare `.mesh task send` line for `input`, each value spelled so the verb's parser
/// reads it back whole. The parser has no escape, so a value holding a `"` or opening
/// with `--` is shown but does not read back.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "TASK-2001: the task send dialog calls it")
)]
pub(crate) fn task_command_line(input: &TaskSendInput) -> String {
    let quoted = |value: &str| quoted_pattern(value).unwrap_or_else(|| format!("\"{value}\""));
    let word = |value: &str| {
        if value.is_empty() || value.contains(|c: char| c.is_whitespace() || c == '"') {
            quoted(value)
        } else {
            value.to_string()
        }
    };
    let mut line = format!(
        ".mesh task send {} {}",
        word(&input.destination),
        quoted(&input.text)
    );
    if let Some(profile) = &input.profile {
        line.push_str(&format!(" --profile {}", word(profile)));
    }
    for (key, value) in &input.params {
        line.push_str(&format!(" --param {}", word(&format!("{key}={value}"))));
    }
    for file in &input.files {
        line.push_str(&format!(" --file {}", word(file)));
    }
    if let Some(secs) = input.expires_in_secs {
        line.push_str(&format!(" --expires-in {secs}"));
    }
    if let Some(thread) = &input.thread {
        line.push_str(&format!(" --thread {}", word(thread)));
    }
    line
}

/// Each typed value as the card's descriptor types it. A value that does not read as its
/// type, or a param the card does not describe, goes as a string, so the draft's check
/// names the param that is wrong.
pub(crate) fn typed_params(
    params: &[(String, String)],
    declared: Option<&[ParamDescriptor]>,
) -> Map<String, Value> {
    params
        .iter()
        .map(|(name, text)| {
            let kind = declared
                .and_then(|declared| declared.iter().find(|descriptor| descriptor.name == *name))
                .map(|descriptor| descriptor.kind);
            let value = match kind {
                Some(ParamType::Uint) => text.parse::<u64>().map(Value::from).ok(),
                Some(ParamType::Bool) => text.parse::<bool>().map(Value::from).ok(),
                Some(ParamType::Str) | None => None,
            };
            (
                name.clone(),
                value.unwrap_or_else(|| Value::from(text.as_str())),
            )
        })
        .collect()
}

/// A task the draft refused, worded for the REPL: the remedy names REPL commands and
/// flags where the draft's own text names the tool's.
fn draft_refusal(err: DraftError, name: &str, destination: &str, typed: &str) -> anyhow::Error {
    match err {
        DraftError::NoWorkCap => anyhow!(
            "{}'s last status card does not list `work`, or no card from it is known, so it is not known to take tasks from you; nothing was sent. `.mesh people status {typed}` fetches its card.",
            with_hash(name, destination)
        ),
        DraftError::BadExpiry => anyhow!(
            "`--expires-in` takes a whole number of seconds, at least 1. {}",
            render_verb_help("task", "send")
        ),
        other => anyhow!(
            "The task was not sent: {}.",
            other.to_string().trim_end_matches('.')
        ),
    }
}

/// The line `.mesh task send` shows before it asks, with the name the session goes by
/// here quoted as it stands.
fn task_confirmation(name: &str, destination: &str, profile: Option<&str>) -> NoticeText {
    NoticeText::from_template(
        "This sends a task to {name} ({hash}profile: {profile}) over the mesh.",
        &[
            (
                "hash",
                &if hash_after(name, destination).is_empty() {
                    String::new()
                } else {
                    format!("{}, ", short(destination))
                },
            ),
            ("profile", profile.unwrap_or("the worker's default")),
        ],
        &[("name", name)],
    )
}

pub(super) async fn task_cancel(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "task", "cancel")?;
    let id = match args.positional.first() {
        Some(id) if !id.is_empty() => id,
        _ => bail!(
            "Name the task to cancel by its id; `.mesh task list` lists them. {}",
            render_verb_help("task", "cancel")
        ),
    };
    let Ask { confirm, question } = task_cancel_confirm(&ctx.app, id)?;
    let disclosure = out_text_shown(&confirm.text().plain());
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &disclosure,
        &question,
        "--yes",
        args.yes,
    )? {
        MeshOutput.say(NOTHING_SENT);
        return Ok(());
    }
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_always(task_cancel_core(&cx, id, Consent::Yes).await?);
    Ok(())
}

/// What `.mesh task cancel` shows before it asks. Refuses, with nothing sent, a task
/// that is not still sent or accepted.
pub(crate) fn task_cancel_confirm(app: &AppState, id: &str) -> Result<Ask> {
    let runtime = live_runtime(app)?;
    let task = open_task(app, id)?;
    let name = worker_name(&runtime, &task);
    cancel_message(app, id)?;
    Ok(Ask {
        confirm: Confirm::YesNo(
            cancel_disclosure(&with_hash(&name, &task.record.peer_destination), id).into(),
        ),
        question: format!("Cancel task {id}?"),
    })
}

/// Asks the worker to stop task `id`. The task is read afresh, so one that finished
/// or escalated since the confirmation is refused unsent.
pub(crate) async fn task_cancel_core(
    cx: &CoreCx<'_>,
    id: &str,
    _consent: Consent,
) -> Result<CoreOutcome> {
    let runtime = live_runtime(cx.app)?;
    let task = open_task(cx.app, id)?;
    let name = worker_name(&runtime, &task);
    let destination = task.record.peer_destination;
    let out = cancel_message(cx.app, id)?;
    let (sent, ()) = cx
        .app
        .mesh
        .send_tracked(
            &runtime,
            ForegroundLending {
                first_contact: false,
            },
            TrackedSend {
                open: None,
                to: &destination,
                out: &out,
                thread: out.thread.as_deref(),
                sent_by: SentBy::Human,
            },
            |_| (),
            |()| None,
        )
        .await?;
    sent.map_err(|err| quoted_send_failure(err, &name))?;
    Ok(CoreOutcome {
        text: format!(
            "Asked {} to stop task {id}. `.mesh task list` shows it failed once the worker stops it, or answered if the cancel came too late.",
            with_hash(&name, &destination)
        )
        .into(),
        warnings: Vec::new(),
    })
}

fn open_task(app: &AppState, id: &str) -> Result<Correlation> {
    match app.mesh.correlations().open_task(id) {
        Some(task) => Ok(task),
        None => bail!(
            "No task {} that this session sent is still sent or accepted, so there is nothing to cancel; `.mesh task list` lists the tasks.",
            id.escape_debug()
        ),
    }
}

fn worker_name(runtime: &MeshRuntime, task: &Correlation) -> String {
    runtime
        .namer()
        .who(
            Some(&task.record.peer_identity),
            &task.record.peer_destination,
        )
        .to_string()
}

fn cancel_message(app: &AppState, id: &str) -> Result<OutboundPeer> {
    Ok(app.mesh.inherit_reply_thread(
        CancelDraft {
            task_id: id,
            text: CANCEL_TEXT,
            title: None,
            thread: None,
        }
        .build()?,
    )?)
}

fn cancel_disclosure(worker: &str, id: &str) -> String {
    format!("This asks {worker} to stop task {id}; the task stays listed until its result arrives.")
}

pub(super) fn task_list(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], "task", "list")?;
    let runtime = live(ctx)?;
    MeshOutput.say(render_tasks(&runtime.namer(), &sent_tasks(&ctx.app)));
    Ok(())
}

/// A task this session sent, as a screen lists it. Every text is the record's or the
/// worker's own, unsanitised.
pub(crate) struct SentTask {
    pub(crate) id: String,
    pub(crate) worker_identity: String,
    pub(crate) worker_destination: String,
    pub(crate) profile: Option<String>,
    pub(crate) state: TaskState,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TASK-1999: the Tasks Sent tab reads it")
    )]
    pub(crate) sent_by: SentBy,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TASK-1999: the Tasks Sent tab reads it")
    )]
    pub(crate) sent_at: Rfc3339,
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TASK-1999: the Tasks Sent tab reads it")
    )]
    pub(crate) question: String,
    pub(crate) reply: Option<PeerMessage>,
    /// The work notice for the worker's newest word on the task, else for the result it holds, else `-`.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "TASK-1999: the Tasks Sent tab reads it")
    )]
    pub(crate) last_notice: String,
}

impl SentTask {
    fn of(correlation: Correlation, last_notice: String) -> Self {
        let state = TaskState::of(&correlation);
        let Correlation { record, reply } = correlation;
        Self {
            id: record.id,
            worker_identity: record.peer_identity,
            worker_destination: record.peer_destination,
            profile: record.profile,
            state,
            sent_by: record.sent_by,
            sent_at: record.sent_at,
            question: record.question,
            reply,
            last_notice,
        }
    }
}

/// The tasks this session sent, newest first, each with the work notice for the newest
/// inbox entry its worker sent about it.
pub(crate) fn sent_tasks(app: &AppState) -> Vec<SentTask> {
    let inbox = app.mesh.peer_inbox().peek();
    app.mesh
        .correlations()
        .list()
        .into_iter()
        .filter(|correlation| correlation.record.kind == CorrelationKind::Task)
        .map(|correlation| {
            let notice = newest_work_notice(app, &inbox, &correlation);
            SentTask::of(correlation, notice)
        })
        .collect()
}

/// The work notice of the newest inbox entry from the task's worker that names it, with
/// its reply read as `Correlations::answer` reads one. An entry that makes no notice
/// falls back to the result the task holds, then to `last_notice`.
fn newest_work_notice(app: &AppState, inbox: &[PeekedEntry], task: &Correlation) -> String {
    let record = &task.record;
    let newest = inbox
        .iter()
        .rev()
        .find_map(|entry| match &entry.envelope.payload {
            EnvelopePayload::Peer(message)
                if message.in_reply_to.as_deref() == Some(record.id.as_str())
                    && message
                        .source_identity
                        .eq_ignore_ascii_case(&record.peer_identity) =>
            {
                Some(message.as_ref())
            }
            _ => None,
        });
    let from_inbox = newest.and_then(|message| {
        let answered = (message.kind == PeerKind::Reply).then(|| match message.disposition() {
            Disposition::Escalated => Answered::Escalated,
            Disposition::Accepted => Answered::Accepted,
            _ => Answered::TaskResult,
        });
        let awaits_progress = matches!(TaskState::of(task), TaskState::Sent | TaskState::Accepted);
        work_notice_of(
            &app.mesh.work_peer_name(message),
            message,
            answered,
            awaits_progress,
        )
    });
    let from_result = || {
        task.reply.as_ref().and_then(|reply| {
            work_notice_of(
                &app.mesh.work_peer_name(reply),
                reply,
                Some(Answered::TaskResult),
                false,
            )
        })
    };
    from_inbox
        .or_else(from_result)
        .map(|notice| notice.text.plain())
        .unwrap_or_else(|| last_notice(task.reply.as_ref()))
}

/// The tasks as a table. Workers' names and their refusal reasons are their own text, so
/// the table is quoted as it stands.
fn render_tasks(namer: &Namer, tasks: &[SentTask]) -> NoticeText {
    if tasks.is_empty() {
        return NoticeText::from(
            "No tasks sent from this session. `.mesh task send <session> \"text\"` sends one.",
        );
    }
    let mut table = mesh_table(&TASKS_TABLE_HEADER);
    for task in tasks {
        table.add_row([
            task.id.clone(),
            namer
                .who(Some(&task.worker_identity), &task.worker_destination)
                .to_string(),
            task.profile
                .as_deref()
                .and_then(|profile| display_text(profile, WORK_PROFILE_MAX_CHARS))
                .unwrap_or_else(|| "-".to_string()),
            task.state.as_str().to_string(),
            last_notice(task.reply.as_ref()),
        ]);
    }
    joined_text(
        [
            NoticeText::default().peer(table.to_string()),
            NoticeText::from(format!(
                "{}. `.mesh task cancel <task id>` stops one still sent or accepted.",
                plural(tasks.len(), "task", "tasks")
            )),
        ],
        "\n",
    )
}

/// What the result said when it did not answer: the failure reason, or the refusal the
/// worker named, with a pointer for the two this session knows.
fn last_notice(reply: Option<&PeerMessage>) -> String {
    let Some(reply) = reply else {
        return "-".to_string();
    };
    let fields = reply.fields.as_ref().unwrap_or(&Value::Null);
    match reply.disposition() {
        Disposition::Failed => format!("failed: {}", FailureReason::read(fields).as_str()),
        disposition @ (Disposition::Refused | Disposition::BudgetExhausted) => {
            let reason = fields.get("refusal").and_then(Value::as_str);
            match reason.and_then(FieldsRefusal::from_wire) {
                Some(refusal @ FieldsRefusal::NoProfile) => format!(
                    "refused: {} (its card lists the profiles it runs)",
                    refusal.as_str()
                ),
                Some(refusal @ FieldsRefusal::InvalidParams) => format!(
                    "refused: {} (its card describes the params a profile takes)",
                    refusal.as_str()
                ),
                None => format!(
                    "refused: {}",
                    reason
                        .and_then(|reason| display_text(reason, REFUSAL_SHOWN_MAX_CHARS))
                        .unwrap_or_else(|| disposition.wire_name().to_string())
                ),
            }
        }
        _ => "-".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::message::RawPeerMessage;
    use crate::mesh::pending::PENDING_RECORD_VERSION;
    use crate::mesh::test_support::raw_message;
    use serde_json::json;

    fn task(id: &str, state: PendingState, reply: Option<(Disposition, Value)>) -> Correlation {
        let now = SystemTime::now();
        let reply = reply.map(|(disposition, fields)| {
            PeerMessage::new(RawPeerMessage {
                disposition: Some(disposition),
                fields: Some(fields),
                ..raw_message(PeerKind::Reply, "r1", Some(id))
            })
        });
        Correlation {
            record: PendingRecord {
                version: PENDING_RECORD_VERSION,
                id: id.to_string(),
                peer_destination: "ab".repeat(16),
                peer_identity: "cd".repeat(16),
                thread: id.to_string(),
                question: "fix the build".to_string(),
                sent_at: Rfc3339::at(now),
                timeout_at: Rfc3339::at(now + DEFAULT_COLLECT_TIMEOUT),
                state,
                reply: reply.clone(),
                kind: CorrelationKind::Task,
                profile: None,
                sent_by: SentBy::Human,
            },
            reply,
        }
    }

    fn listed(tasks: impl IntoIterator<Item = Correlation>) -> Vec<SentTask> {
        tasks
            .into_iter()
            .map(|task| SentTask::of(task, "-".to_string()))
            .collect()
    }

    fn from_worker(
        id: &str,
        kind: PeerKind,
        task_id: &str,
        disposition: Option<Disposition>,
        fields: Value,
    ) -> PeerMessage {
        PeerMessage::new(RawPeerMessage {
            disposition,
            fields: Some(fields),
            ..raw_message(kind, id, Some(task_id))
        })
    }

    fn result(id: &str, task_id: &str, disposition: Disposition, fields: Value) -> PeerMessage {
        from_worker(id, PeerKind::Reply, task_id, Some(disposition), fields)
    }

    /// Files `reply` as the node does: through the correlations, then into the inbox.
    fn answered_in_inbox(app: &AppState, reply: PeerMessage) {
        let task_id = reply.in_reply_to.clone().unwrap();
        assert!(
            app.mesh
                .correlations()
                .answer(&task_id, reply.clone())
                .is_some()
        );
        app.mesh.peer_inbox().deliver(reply);
    }

    #[test]
    fn the_task_states_are_sent_accepted_escalated_answered_and_failed() {
        assert_eq!(
            TaskState::ALL.map(TaskState::as_str),
            ["sent", "accepted", "escalated", "answered", "failed"]
        );
        let tasks = [
            (task("t1", PendingState::Open, None), TaskState::Sent),
            (
                task("t2", PendingState::Accepted, None),
                TaskState::Accepted,
            ),
            (
                task("t7", PendingState::Escalated, None),
                TaskState::Escalated,
            ),
            (
                task(
                    "t3",
                    PendingState::Answered,
                    Some((Disposition::Answered, json!({}))),
                ),
                TaskState::Answered,
            ),
            (
                task(
                    "t4",
                    PendingState::Answered,
                    Some((
                        Disposition::Failed,
                        json!({"work": {"failure": "cancelled"}}),
                    )),
                ),
                TaskState::Failed,
            ),
            (
                task(
                    "t5",
                    PendingState::Answered,
                    Some((Disposition::Refused, json!({"refusal": "no_profile"}))),
                ),
                TaskState::Failed,
            ),
            (
                task(
                    "t6",
                    PendingState::Answered,
                    Some((Disposition::BudgetExhausted, json!({}))),
                ),
                TaskState::Failed,
            ),
        ];
        for (correlation, state) in &tasks {
            assert_eq!(
                TaskState::of(correlation),
                *state,
                "{}",
                correlation.record.id
            );
        }

        let correlations: Vec<Correlation> = tasks
            .into_iter()
            .map(|(correlation, _)| correlation)
            .collect();
        let text = render_tasks(&Namer::default(), &listed(correlations)).plain();

        for header in TASKS_TABLE_HEADER {
            assert!(text.contains(header), "{header}: {text}");
        }
        let line_of = |id: &str| {
            text.lines()
                .find(|line| line.contains(&format!(" {id} ")))
                .unwrap_or_else(|| panic!("{id}: {text}"))
                .to_string()
        };
        for (id, cells) in [
            ("t1", &["sent"][..]),
            ("t2", &["accepted"]),
            ("t3", &["answered"]),
            ("t4", &["failed", "failed: cancelled"]),
            (
                "t5",
                &[
                    "failed",
                    "refused: no_profile (its card lists the profiles it runs)",
                ],
            ),
            ("t6", &["failed", "refused: budget_exhausted"]),
            ("t7", &["escalated"]),
        ] {
            let line = line_of(id);
            for cell in cells {
                assert!(line.contains(cell), "{cell}: {line}");
            }
        }
        assert!(text.contains("7 tasks."), "{text}");
    }

    #[test]
    fn a_task_lists_the_profile_it_was_sent_with_or_a_dash() {
        let mut notes = task("t1", PendingState::Open, None);
        notes.record.profile = Some("notes".to_string());
        let mut hostile = task("t2", PendingState::Open, None);
        hostile.record.profile = Some("deep\u{1b}[31m".to_string());
        let plain = task("t3", PendingState::Open, None);

        let text = render_tasks(&Namer::default(), &listed([notes, hostile, plain])).plain();

        let profile_of = |id: &str| {
            let line = text
                .lines()
                .find(|line| line.contains(&format!(" {id} ")))
                .unwrap_or_else(|| panic!("{id}: {text}"));
            let words: Vec<&str> = line
                .split_whitespace()
                .filter(|word| *word == "-" || word.chars().any(char::is_alphanumeric))
                .collect();
            let state = words.iter().position(|word| *word == "sent").unwrap();
            words[state - 1].to_string()
        };
        assert_eq!(profile_of("t1"), "notes");
        assert_eq!(profile_of("t2"), "deep");
        assert_eq!(profile_of("t3"), "-");
    }

    #[test]
    fn a_refusal_this_session_does_not_know_is_shown_cleaned() {
        let refused = |fields: Value| {
            PeerMessage::new(RawPeerMessage {
                disposition: Some(Disposition::Refused),
                fields: Some(fields),
                ..raw_message(PeerKind::Reply, "r1", Some("t1"))
            })
        };
        assert_eq!(
            last_notice(Some(&refused(json!({"refusal": "invalid_params"})))),
            "refused: invalid_params (its card describes the params a profile takes)"
        );
        assert_eq!(
            last_notice(Some(&refused(json!({"refusal": "busy\u{1b}[31m now"})))),
            format!(
                "refused: {}",
                display_text("busy\u{1b}[31m now", REFUSAL_SHOWN_MAX_CHARS).unwrap()
            )
        );
        assert_eq!(last_notice(Some(&refused(json!({})))), "refused: refused");
        assert_eq!(last_notice(None), "-");
    }

    #[test]
    fn a_param_is_typed_by_the_card_and_sent_as_a_string_otherwise() {
        let declared = [
            ParamDescriptor {
                name: "depth".to_string(),
                kind: ParamType::Uint,
                required: false,
                max_chars: None,
                values: None,
                pattern: false,
            },
            ParamDescriptor {
                name: "dry".to_string(),
                kind: ParamType::Bool,
                required: false,
                max_chars: None,
                values: None,
                pattern: false,
            },
            ParamDescriptor {
                name: "repo".to_string(),
                kind: ParamType::Str,
                required: false,
                max_chars: None,
                values: None,
                pattern: false,
            },
        ];
        let params: Vec<(String, String)> = [
            ("depth", "3"),
            ("dry", "true"),
            ("repo", "12"),
            ("other", "7"),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_string(), value.to_string()))
        .collect();
        assert_eq!(
            Value::Object(typed_params(&params, Some(&declared))),
            json!({"depth": 3, "dry": true, "repo": "12", "other": "7"})
        );
        assert_eq!(
            Value::Object(typed_params(&params, None)),
            json!({"depth": "3", "dry": "true", "repo": "12", "other": "7"})
        );
        let unreadable = [
            ("depth".to_string(), "-1".to_string()),
            ("dry".to_string(), "yes".to_string()),
        ];
        assert_eq!(
            Value::Object(typed_params(&unreadable, Some(&declared))),
            json!({"depth": "-1", "dry": "yes"})
        );
    }

    /// Each task's notice comes from the newest inbox entry its own worker sent about it,
    /// read as the node read it when it arrived; a task whose entry is gone falls back to
    /// the result it holds, and one with neither shows a dash.
    #[test]
    fn a_sent_task_carries_the_notice_of_its_workers_newest_word_on_it() {
        let app = AppState::test_with(|_| {});
        for id in ["t1", "t2", "t3", "t4", "t5", "t6", "t7", "t8"] {
            app.mesh
                .correlations()
                .open(task(id, PendingState::Open, None).record)
                .unwrap();
        }
        answered_in_inbox(
            &app,
            result(
                "r1",
                "t1",
                Disposition::Accepted,
                json!({"work": {"session": "fresh", "queue_position": 2}}),
            ),
        );
        answered_in_inbox(&app, result("r2", "t2", Disposition::Accepted, json!({})));
        app.mesh.peer_inbox().deliver(from_worker(
            "r3",
            PeerKind::Message,
            "t2",
            None,
            json!({"work": {"percent": 40}}),
        ));
        answered_in_inbox(&app, result("r4", "t3", Disposition::Answered, json!({})));
        answered_in_inbox(
            &app,
            result(
                "r5",
                "t4",
                Disposition::Failed,
                json!({"work": {"failure": "cancelled"}}),
            ),
        );
        answered_in_inbox(
            &app,
            result(
                "r6",
                "t5",
                Disposition::Refused,
                json!({"refusal": "no_profile"}),
            ),
        );
        assert!(
            app.mesh
                .correlations()
                .answer("t7", result("r7", "t7", Disposition::Answered, json!({})))
                .is_some()
        );
        app.mesh.peer_inbox().deliver(
            from_worker(
                "r8",
                PeerKind::Message,
                "t8",
                None,
                json!({"work": {"percent": 10}}),
            )
            .with_source_identity("ef".repeat(16)),
        );

        let tasks = sent_tasks(&app);

        let notice_of = |id: &str| {
            tasks
                .iter()
                .find(|task| task.id == id)
                .unwrap_or_else(|| panic!("{id}"))
                .last_notice
                .clone()
        };
        let worker = "cdcdcdcd / abababab";
        assert_eq!(
            notice_of("t1"),
            format!("{worker} accepted task t1 (fresh session), queued at position 2")
        );
        assert_eq!(
            notice_of("t2"),
            format!("{worker} is running task t2: 40% done")
        );
        assert_eq!(notice_of("t3"), format!("{worker} answered task t3"));
        assert_eq!(
            notice_of("t4"),
            format!("{worker} reports task t4 failed: cancelled")
        );
        assert_eq!(
            notice_of("t5"),
            format!("{worker} refused task t5: no_profile")
        );
        assert_eq!(notice_of("t6"), "-");
        assert_eq!(notice_of("t7"), format!("{worker} answered task t7"));
        assert_eq!(notice_of("t8"), "-");
    }

    /// The correlation keeps no accepted reply, so an accepted task has nothing to read a
    /// notice from until its own worker says something about it.
    #[test]
    fn an_accepted_task_with_no_word_from_its_worker_shows_a_dash() {
        let app = AppState::test_with(|_| {});
        for id in ["t1", "t2", "t3"] {
            app.mesh
                .correlations()
                .open(task(id, PendingState::Accepted, None).record)
                .unwrap();
        }
        app.mesh.peer_inbox().deliver(
            from_worker(
                "r1",
                PeerKind::Message,
                "t2",
                None,
                json!({"work": {"percent": 40}}),
            )
            .with_source_identity("ef".repeat(16)),
        );
        app.mesh.peer_inbox().deliver(from_worker(
            "r2",
            PeerKind::Message,
            "t3",
            None,
            json!({"work": {"percent": 40}}),
        ));

        let tasks = sent_tasks(&app);

        let notice_of = |id: &str| {
            let task = tasks
                .iter()
                .find(|task| task.id == id)
                .unwrap_or_else(|| panic!("{id}"));
            assert_eq!(task.state, TaskState::Accepted, "{id}");
            task.last_notice.clone()
        };
        assert_eq!(notice_of("t1"), "-");
        assert_eq!(notice_of("t2"), "-");
        assert_eq!(
            notice_of("t3"),
            "cdcdcdcd / abababab is running task t3: 40% done"
        );
    }

    #[test]
    fn a_sent_task_keeps_the_record_as_it_was_sent() {
        let app = AppState::test_with(|_| {});
        let mut sent = task("t1", PendingState::Open, None);
        sent.record.profile = Some("notes".to_string());
        let sent_at = sent.record.sent_at.raw().to_string();
        app.mesh.correlations().open(sent.record).unwrap();

        let tasks = sent_tasks(&app);

        let [task] = tasks.as_slice() else {
            panic!("{} tasks", tasks.len());
        };
        assert_eq!(task.id, "t1");
        assert_eq!(task.worker_identity, "cd".repeat(16));
        assert_eq!(task.worker_destination, "ab".repeat(16));
        assert_eq!(task.profile.as_deref(), Some("notes"));
        assert_eq!(task.state, TaskState::Sent);
        assert_eq!(task.sent_by, SentBy::Human);
        assert_eq!(task.sent_at.raw(), sent_at);
        assert_eq!(task.question, "fix the build");
        assert!(task.reply.is_none());
    }

    /// `sent_tasks` adds no cleaning of its own: a refusal reaches the task as the stored
    /// reply holds it, controls and all. `PeerMessage::new` cleans peer text as it
    /// arrives, so the test sets the refusal past it.
    #[test]
    fn a_sent_task_keeps_the_workers_refusal_raw() {
        let app = AppState::test_with(|_| {});
        app.mesh
            .correlations()
            .open(task("t1", PendingState::Open, None).record)
            .unwrap();
        let reason = "busy\u{202E}won\u{200B}t";
        let mut refused = result("r1", "t1", Disposition::Refused, json!({}));
        refused.fields = Some(json!({"refusal": reason}));
        answered_in_inbox(&app, refused);

        let tasks = sent_tasks(&app);

        let [task] = tasks.as_slice() else {
            panic!("{} tasks", tasks.len());
        };
        assert_eq!(
            task.last_notice,
            format!("cdcdcdcd / abababab refused task t1: {reason}")
        );
        let refusal = task
            .reply
            .as_ref()
            .and_then(|reply| reply.fields.as_ref())
            .and_then(|fields| fields.get("refusal"))
            .and_then(Value::as_str);
        assert_eq!(refusal, Some(reason));
    }

    #[test]
    fn sent_tasks_leave_questions_and_messages_out() {
        let app = AppState::test_with(|_| {});
        for (id, kind) in [
            ("q1", CorrelationKind::Ask),
            ("t1", CorrelationKind::Task),
            ("m1", CorrelationKind::Message),
            ("q2", CorrelationKind::Ask),
        ] {
            let mut record = task(id, PendingState::Open, None).record;
            record.kind = kind;
            app.mesh.correlations().open(record).unwrap();
        }

        let ids: Vec<String> = sent_tasks(&app).into_iter().map(|task| task.id).collect();
        assert_eq!(ids, ["t1"]);
    }

    #[cfg(unix)]
    mod cancel {
        use super::*;
        use crate::mesh::test_support::{PeerStub, started_runtime, started_runtime_on};
        use crate::mesh::trust::TrustOptions;
        use crate::testing::TestConfigDirGuard;
        use rns_transport::iface::tcp_server::TcpServer;
        use serial_test::serial;

        fn unheld(id: &str) -> String {
            format!(
                "No task {id} that this session sent is still sent or accepted, so there is nothing to cancel; `.mesh task list` lists the tasks."
            )
        }

        /// Only a task still sent or accepted is asked about, and the core reads the task
        /// afresh, so one answered after the question is refused with nothing printed.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_cancel_asks_only_about_a_task_still_open_and_refuses_one_answered_since() {
            let _guard = TestConfigDirGuard::new("task-core-cancel");
            let started = started_runtime("task-core-cancel").await;
            let app = AppState::test_with(|_| {});
            app.mesh.install(started.runtime.clone()).unwrap();
            for id in ["t1", "t2"] {
                app.mesh
                    .correlations()
                    .open(task(id, PendingState::Open, None).record)
                    .unwrap();
            }

            let Err(err) = task_cancel_confirm(&app, "t9") else {
                panic!("an unknown task was asked about");
            };
            assert_eq!(err.to_string(), unheld("t9"));

            let Ask { confirm, question } = task_cancel_confirm(&app, "t1").unwrap();
            assert_eq!(question, "Cancel task t1?");
            assert!(matches!(confirm, Confirm::YesNo(_)));
            assert_eq!(
                confirm.text().plain(),
                "This asks cdcdcdcd / abababab to stop task t1; the task stays listed until its result arrives."
            );

            answered_in_inbox(&app, result("r1", "t1", Disposition::Answered, json!({})));
            let Err(err) = task_cancel_confirm(&app, "t1") else {
                panic!("an answered task was asked about");
            };
            assert_eq!(err.to_string(), unheld("t1"));

            task_cancel_confirm(&app, "t2").unwrap();
            answered_in_inbox(&app, result("r2", "t2", Disposition::Answered, json!({})));
            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &crate::prompt::ScriptedPrompter::refusing(),
            };
            let (printed, outcome) = capture_core(task_cancel_core(&cx, "t2", Consent::Yes)).await;
            assert_eq!(printed, "");
            match outcome {
                Ok(outcome) => panic!("the cancel went: {}", outcome.text),
                Err(err) => assert_eq!(err.to_string(), unheld("t2")),
            }

            assert!(app.mesh.stop().await.unwrap());
            started.relay_handle.abort();
        }

        /// A cancel for an open task goes to the worker's session as a message on the
        /// task asking it to stop, and the core returns the done text unprinted.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_cancel_for_an_open_task_asks_its_worker_to_stop() {
            let tag = "task-core-cancel-sent";
            let _guard = TestConfigDirGuard::new(tag);
            let stub =
                PeerStub::listen(&format!("{tag}-stub"), TcpServer::DEFAULT_CLIENT_MTU).await;
            let started = started_runtime_on(tag, stub.port()).await;
            let runtime = started.runtime.clone();
            let app = AppState::test_with(|_| {});
            app.mesh.install(runtime.clone()).unwrap();
            stub.trust(&runtime.current_destination_hash(), runtime.fingerprint());
            stub.announce(Some("Stub")).await;
            let to = stub.destination_hex();
            stub.wait_to_be_filed(&runtime.peers(), &to).await;
            runtime
                .trust()
                .trust_destination(
                    app.mesh.as_ref(),
                    &to,
                    TrustOptions::default(),
                    SystemTime::now(),
                )
                .unwrap();
            runtime
                .trust()
                .set_person_alias(&stub.identity_hex(), Some("Stub"), &[])
                .unwrap();
            stub.wait_until_reachable(&runtime).await;
            let mut open = task("t1", PendingState::Open, None).record;
            open.peer_destination = to.clone();
            open.peer_identity = stub.identity_hex();
            app.mesh.correlations().open(open).unwrap();

            let abort = create_abort_signal();
            let cx = CoreCx {
                app: &app,
                abort: &abort,
                prompter: &crate::prompt::ScriptedPrompter::refusing(),
            };
            let (printed, outcome) = capture_core(task_cancel_core(&cx, "t1", Consent::Yes)).await;

            assert_eq!(printed, "");
            assert_eq!(
                outcome.unwrap().text.plain(),
                format!(
                    "Asked Stub / {} to stop task t1. `.mesh task list` shows it failed once the worker stops it, or answered if the cancel came too late.",
                    &to[..8]
                )
            );
            let seen = stub.seen();
            assert_eq!(seen.len(), 1, "{seen:?}");
            assert_eq!(seen[0].kind, PeerKind::Message);
            assert_eq!(seen[0].in_reply_to.as_deref(), Some("t1"));
            assert_eq!(seen[0].content, "cancel");
            assert_eq!(seen[0].fields, Some(json!({"work": {"cancel": true}})));

            assert!(app.mesh.stop().await.unwrap());
            started.relay_handle.abort();
            stub.stop().await;
        }
    }

    fn input(text: &str) -> TaskSendInput {
        TaskSendInput {
            destination: "ab12cd34".to_string(),
            text: text.to_string(),
            profile: None,
            params: Vec::new(),
            files: Vec::new(),
            expires_in_secs: None,
            thread: None,
        }
    }

    #[test]
    fn the_command_line_names_every_flag_in_order_and_never_yes() {
        let plain = TaskSendInput {
            profile: Some("coding".to_string()),
            params: vec![
                ("repo".to_string(), "coyote".to_string()),
                ("depth".to_string(), "3".to_string()),
            ],
            files: vec!["notes.md".to_string()],
            expires_in_secs: Some(60),
            thread: Some("t-1".to_string()),
            ..input("fix the build")
        };
        assert_eq!(
            task_command_line(&plain),
            ".mesh task send ab12cd34 \"fix the build\" --profile coding --param repo=coyote --param depth=3 --file notes.md --expires-in 60 --thread t-1"
        );
        assert_eq!(
            task_command_line(&input("go")),
            ".mesh task send ab12cd34 \"go\""
        );
    }

    #[test]
    fn the_command_line_reads_back_as_the_same_task() {
        let spaced = TaskSendInput {
            destination: "Ann / laptop".to_string(),
            profile: Some("deep review".to_string()),
            params: vec![
                ("title".to_string(), "it's two words".to_string()),
                ("empty".to_string(), String::new()),
            ],
            files: vec!["my notes.md".to_string(), "b.txt".to_string()],
            expires_in_secs: Some(5),
            thread: Some("t 2".to_string()),
            ..input("don't   break 'it'")
        };
        for sent in [spaced, input("one")] {
            let line = task_command_line(&sent);
            assert!(!line.contains("--yes"), "{line}");
            let rest = line.strip_prefix(".mesh task send ").unwrap();
            let args = parse_task_send_args(rest).unwrap();
            assert!(!args.yes, "{line}");
            assert_eq!(TaskSendInput::from(args), sent, "{line}");
        }
    }
}
