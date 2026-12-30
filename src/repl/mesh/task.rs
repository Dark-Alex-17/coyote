use super::*;
use crate::mesh::CorrelationOpen;
use crate::mesh::pending::{DEFAULT_COLLECT_TIMEOUT, SentBy};
use crate::mesh::work::constants::WORK_PROFILE_MAX_CHARS;
use crate::mesh::work::fields::{
    FailureReason, FieldsRefusal, ParamDescriptor, ParamType, unix_secs,
};
use crate::mesh::work::requester::{
    CANCEL_TEXT, CancelDraft, DraftError, TaskDraft, described_params,
};
use serde_json::{Map, Value};

const TASKS_TABLE_HEADER: [&str; 5] = ["task", "worker", "profile", "state", "last notice"];

/// A refusal reason this session does not know is the worker's own text, shown cut to this.
const REFUSAL_SHOWN_MAX_CHARS: usize = 64;

const TASK_REFUSAL_TAIL: &str = "A task goes only to a session you trust.";

/// Where a task this session sent stands, as `.mesh task list` names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskState {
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

    fn as_str(self) -> &'static str {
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
    let runtime = live(ctx)?;
    let destination = destination_hash(ctx, &args.destination)?;
    let Some(Contact { asked, .. }) =
        peer_for_contact(&runtime, &destination, TASK_REFUSAL_TAIL, abort_signal).await?
    else {
        return Ok(());
    };
    let who = runtime.who_at(&destination);
    let name = who.to_string();
    let Some(identity) = runtime.identity_at(&destination) else {
        bail!(
            "The user behind {} is not known yet, so the result of a task could not be matched to it; nothing was sent. `.mesh people info {}` shows what is known of it.",
            with_hash(&name, &destination),
            args.destination
        );
    };
    let card = runtime.last_card(&destination);
    let declared = card
        .as_ref()
        .and_then(|card| described_params(card, args.profile.as_deref()));
    let attachments = args
        .files
        .iter()
        .map(|path| {
            attachment(
                &ctx.app,
                path,
                false,
                &runtime.part_limits(),
                runtime.serving().serving_limit(),
            )
        })
        .collect::<Result<Vec<_>>>()?;
    let notices: Vec<String> = attachments
        .iter()
        .map(|attachment| attaching_notice(attachment, &destination))
        .collect();
    let now = unix_secs(SystemTime::now());
    let out = TaskDraft {
        profile: args.profile.as_deref(),
        params: typed_params(&args.params, declared),
        expires_in_secs: args.expires_in_secs,
        thread: args.thread.clone(),
        files: attachments
            .into_iter()
            .map(|attachment| attachment.part)
            .collect(),
        title: None,
        text: &args.text,
    }
    .build(card.as_ref(), now)
    .map_err(|err| draft_refusal(err, &name, &destination, &args.destination))?;
    if let Err(SendError::UnknownThread(thread)) = ctx.app.mesh.refuse_unseen_thread(&out) {
        bail!(
            "\"{thread}\" is not a thread this session sent or received; leave `--thread` out to start a new one. Nothing was sent."
        );
    }
    let mut preview =
        task_confirmation(&name, &destination, args.profile.as_deref()).render(live_prefix());
    out_path_text(&preview);
    for notice in notices {
        out_path_text(&notice);
        preview = format!("{preview}\n{notice}");
    }
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &preview,
        "Send the task?",
        "--yes",
        args.yes,
    )? {
        MeshOutput.say("Nothing was sent.");
        return Ok(());
    }
    let thread = out.thread.as_deref().unwrap_or(&out.id);
    let (sent, ()) = ctx
        .app
        .mesh
        .send_tracked(
            &runtime,
            ForegroundLending {
                first_contact: asked,
            },
            TrackedSend {
                open: Some(TrackedOpen::Required(CorrelationOpen {
                    kind: CorrelationKind::Task,
                    destination: &destination,
                    identity: &identity,
                    id: &out.id,
                    thread,
                    question: &args.text,
                    now: SystemTime::now(),
                    timeout: DEFAULT_COLLECT_TIMEOUT,
                    profile: args.profile.as_deref(),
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
    MeshOutput.say(sent_line(
        &outcome,
        &destination,
        &name,
        &who.user,
        SystemTime::now(),
    ));
    out_text(&format!(
        "Task {}: `.mesh task list` follows it and `.mesh task cancel {}` stops it.",
        outcome.id, outcome.id
    ));
    Ok(())
}

/// Each typed value as the card's descriptor types it. A value that does not read as its
/// type, or a param the card does not describe, goes as a string, so the draft's check
/// names the param that is wrong.
fn typed_params(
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
    let runtime = live(ctx)?;
    let Some(task) = ctx.app.mesh.correlations().open_task(id) else {
        bail!(
            "No task {} that this session sent is still sent or accepted, so there is nothing to cancel; `.mesh task list` lists the tasks.",
            id.escape_debug()
        );
    };
    let destination = task.record.peer_destination;
    let name = runtime
        .namer()
        .who(Some(&task.record.peer_identity), &destination)
        .to_string();
    let out = ctx.app.mesh.inherit_reply_thread(
        CancelDraft {
            task_id: id,
            text: CANCEL_TEXT,
            title: None,
            thread: None,
        }
        .build()?,
    )?;
    let disclosure = out_text_shown(&format!(
        "This asks {} to stop task {id}; the task stays listed until its result arrives.",
        with_hash(&name, &destination)
    ));
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &disclosure,
        &format!("Cancel task {id}?"),
        "--yes",
        args.yes,
    )? {
        MeshOutput.say("Nothing was sent.");
        return Ok(());
    }
    let (sent, ()) = ctx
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
    out_text(&format!(
        "Asked {} to stop task {id}. `.mesh task list` shows it failed once the worker stops it, or answered if the cancel came too late.",
        with_hash(&name, &destination)
    ));
    Ok(())
}

pub(super) fn task_list(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], "task", "list")?;
    let runtime = live(ctx)?;
    let tasks: Vec<Correlation> = ctx
        .app
        .mesh
        .correlations()
        .list()
        .into_iter()
        .filter(|correlation| correlation.record.kind == CorrelationKind::Task)
        .collect();
    MeshOutput.say(render_tasks(&runtime.namer(), &tasks));
    Ok(())
}

/// The tasks as a table. Workers' names and their refusal reasons are their own text, so
/// the table is quoted as it stands.
fn render_tasks(namer: &Namer, tasks: &[Correlation]) -> NoticeText {
    if tasks.is_empty() {
        return NoticeText::from(
            "No tasks sent from this session. `.mesh task send <session> \"text\"` sends one.",
        );
    }
    let mut table = mesh_table(&TASKS_TABLE_HEADER);
    for task in tasks {
        let record = &task.record;
        table.add_row([
            record.id.clone(),
            namer
                .who(Some(&record.peer_identity), &record.peer_destination)
                .to_string(),
            record
                .profile
                .as_deref()
                .and_then(|profile| display_text(profile, WORK_PROFILE_MAX_CHARS))
                .unwrap_or_else(|| "-".to_string()),
            TaskState::of(task).as_str().to_string(),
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
        let text = render_tasks(&Namer::default(), &correlations).plain();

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

        let text = render_tasks(&Namer::default(), &[notes, hostile, plain]).plain();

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
}
