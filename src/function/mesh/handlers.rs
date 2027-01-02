use super::*;
use crate::config::Wake;
use crate::mesh::doctor::reply_code_waiting_tail;
use crate::mesh::message::PeerVia;
use crate::mesh::pending::SentBy;
use crate::mesh::steering::answer;
use crate::mesh::work::fields::unix_secs;
use crate::mesh::work::requester::{CANCEL_TEXT, CancelDraft, DraftError, TaskDraft};
use crate::repl::mesh::reply_code_failure_tail;

/// Command hints in the result's top-level prose (`message`, `next_action`) are written
/// in the session's prefix; nested values carry peer content and are never touched. Of
/// a running node's `list` and `fetch` results only this node's refusals are rendered:
/// every other answer quotes the peer's paths, which a hint rewrite would mangle.
pub async fn handle_mesh_tool(
    ctx: &mut RequestContext,
    cmd_name: &str,
    args: &Value,
) -> Result<Value> {
    let action = cmd_name
        .strip_prefix(MESH_FUNCTION_PREFIX)
        .unwrap_or(cmd_name);
    let prefix = ctx.app.mesh.command_prefix().load();

    if ctx.in_graph_llm_node {
        return Ok(json!({
            "status": "error",
            "message": "Mesh tools are only available to the top-level session, never inside a graph llm step.",
        }));
    }

    if ctx.agent.as_ref().is_some_and(Agent::is_builtin) {
        return Ok(json!({
            "status": "error",
            "message": "Mesh tools are never available to a built-in agent.",
        }));
    }

    // The note lives on the slot, not the node; dispatch admits the call only while the
    // mesh takes progress points, which is while a node runs.
    if cmd_name == envoy_note::name() {
        return Ok(refusal_hints(
            envoy_note::handle(&ctx.app.mesh, args),
            prefix,
        ));
    }

    let Some(runtime) = ctx.app.mesh.get() else {
        return Ok(with_prose_hints(
            json!({
                "status": "error",
                "message": "The mesh is not on in this session. Run `.mesh on` in the REPL (it is session-scoped; config.yaml is not changed).",
            }),
            prefix,
        ));
    };

    if cmd_name == answer::name() {
        return Ok(refusal_hints(
            answer::handle_for(&ctx.app.mesh, args, |handle| ctx.steer_shown_here(handle)).await,
            prefix,
        ));
    }

    let Some(tool) = MeshTool::from_action(action) else {
        bail!("Unknown mesh action: {action}");
    };
    let result = tool.handle(ctx, &runtime, args).await?;
    Ok(tool.hint_policy()(result, prefix))
}

pub(super) fn refusal_hints(result: Value, prefix: CommandPrefix) -> Value {
    if result["status"] == "error" {
        with_prose_hints(result, prefix)
    } else {
        result
    }
}

/// Names the field that carries the opening of a refusal's `message` written for the
/// peer's owner; `with_prose_hints` takes it off before the model sees the result.
pub(super) const PEER_SIDE_REMEDY: &str = "peer_side_remedy";

/// A peer-side refusal keeps its `next_action` and the opening of its `message` as they
/// stand: they quote the peer's name and name commands the peer's owner runs in the
/// peer's own prefix. What follows in `message` is this node's own and is rendered.
pub(super) fn with_prose_hints(mut value: Value, prefix: CommandPrefix) -> Value {
    let peer_side = value
        .as_object_mut()
        .and_then(|fields| fields.remove(PEER_SIDE_REMEDY));
    let peer_side = peer_side.as_ref().and_then(Value::as_str);
    if let Some(Value::String(text)) = value.get_mut("message") {
        let (kept, rest) = peer_side
            .and_then(|lead| text.strip_prefix(lead).map(|rest| (lead, rest)))
            .unwrap_or(("", text.as_str()));
        let rendered = format!("{kept}{}", prefix.render_hints(rest));
        *text = rendered;
    }
    if peer_side.is_none()
        && let Some(Value::String(text)) = value.get_mut("next_action")
        && let Cow::Owned(rendered) = prefix.render_hints(text)
    {
        *text = rendered;
    }
    value
}

/// `handle_mesh_tool` for `mesh__peers` from a top-level REPL context on `app`, so the
/// mesh module's interop tests can call the tool as the model does without naming the
/// request context.
#[cfg(all(test, unix))]
pub(crate) async fn peers_tool_for_app(
    app: &std::sync::Arc<crate::config::AppState>,
    args: &Value,
) -> Result<Value> {
    let mut ctx = RequestContext::new(std::sync::Arc::clone(app), crate::config::WorkingMode::Repl);
    handle_mesh_tool(&mut ctx, "mesh__peers", args).await
}

/// Moves the notes the slot queued while this turn held the context onto the context's
/// own queue, so the next tool result carries them. Called right before that queue drains.
/// Only a context whose last request declared a `mesh__*` tool takes them: a spawned
/// child or a graph node has no tool to act on the note, so it stays in the slot for the
/// context that does.
pub(crate) fn merge_slot_notes(ctx: &RequestContext) {
    if !ctx
        .declared_function_names
        .iter()
        .any(|name| is_mesh_tool(name))
    {
        return;
    }
    let prefix = ctx.app.mesh.command_prefix().load();
    for note in ctx.app.mesh.take_model_notes() {
        ctx.notification_queue.push_mesh(note.with_hints_in(prefix));
    }
}

/// The mesh's share of a tool batch's `system_notifications`: the slot's notes merged
/// onto the context queue, then every mesh entry that queue holds, appended to `out` as
/// the model reads them. It runs before the rest of the queue drains, which keeps mesh
/// entries ahead of the others.
pub(crate) fn mesh_notification_pass(ctx: &RequestContext, out: &mut Vec<Value>) {
    merge_slot_notes(ctx);
    out.extend(
        ctx.notification_queue
            .drain_mesh()
            .iter()
            .map(SystemNotification::to_value),
    );
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow!("'{key}' is required"))
}

pub(super) fn collect_timeout(args: &Value) -> Result<Duration> {
    let timeout = match args.get("timeout_secs") {
        None | Some(Value::Null) => DEFAULT_COLLECT_TIMEOUT,
        Some(value) => match value.as_u64() {
            Some(secs) => Duration::from_secs(secs),
            None => bail!("'timeout_secs' must be a whole number of seconds"),
        },
    };
    Ok(timeout.min(MAX_COLLECT_TIMEOUT))
}

/// `MeshRuntime::contact` for a model's call, as a tool result: one it has not heard
/// announce is asked for only when the trust list could allow it. That ask takes up to
/// `PATH_REQUEST_TIMEOUT` and one that files no row is an `unknown_destination`
/// envelope, so the delay and the kind tell a caller the trust list could allow the
/// destination. Every miss it rules out unasked is the same immediate `not_trusted`
/// envelope, the same kind and fields, so a caller learns nothing about which. The
/// naming fields are in your own words, as `mesh__peers` already shows them, and the
/// hint text says whether a well-formed session address has been heard. This session's
/// own address is an immediate `own_session` envelope, with or without a row for it. The
/// flag returned with the row says this call sent the path request that filed it, so
/// the link that follows is a first contact.
pub(super) async fn trusted_peer(
    runtime: &MeshRuntime,
    peer: &str,
) -> Result<(String, PeerRecord, bool), Value> {
    let refusal = |err: SendError| {
        let identity =
            canonical_hash(peer).and_then(|destination| runtime.identity_at(&destination));
        named_send_error(&err, &Naming::of_runtime(runtime), identity.as_deref())
    };
    runtime
        .contact(peer, AskPolicy::ModelCalled)
        .await
        .map_err(|refused| match refused {
            ContactRefusal::NotTrusted => refusal(SendError::NotTrusted {
                destination: peer.to_string(),
                heard: canonical_hash(peer)
                    .is_none_or(|destination| runtime.peer_row(&destination).is_some()),
            }),
            ContactRefusal::Unheard { destination, miss } => {
                refusal(SendError::Unheard { destination, miss })
            }
            ContactRefusal::OwnSession { own } => refusal(SendError::OwnSession { own }),
        })
}

async fn trusted_destination(
    runtime: &MeshRuntime,
    peer: &str,
) -> Result<(PeerRecord, Route), Value> {
    let (destination, record, first_contact) = trusted_peer(runtime, peer).await?;
    Ok((
        record,
        resolved_destination(runtime, &destination, first_contact).await?,
    ))
}

async fn resolved_destination(
    runtime: &MeshRuntime,
    destination: &str,
    first_contact: bool,
) -> Result<Route, Value> {
    match runtime.resolve_route(destination).await {
        Some(route) => Ok(route.first_contact(first_contact)),
        None => Err(unreachable_live(runtime, destination)),
    }
}

/// `in_reply_to` turns a plain message into a reply, or with `kind: "note"` into an
/// interim note on the question: a message that still carries `in_reply_to`, which the
/// receiver files in its inbox without closing the question. An ask or a bulletin never
/// answers anything, so for those both arguments are ignored. A bulletin is in no
/// conversation either, so its `thread` is ignored too. A message whose `kind` is `task`
/// is checked against no card here, so it is refused as `send_outbound` refuses a task
/// to a session whose card is unknown.
pub(crate) fn outbound_from_args(
    kind: PeerKind,
    message: &str,
    args: &Value,
) -> Result<OutboundPeer, SendError> {
    match kind {
        PeerKind::Message => send_outbound(send_kind(args)?, message, args, None),
        kind => peer_outbound(kind, message, None, args),
    }
}

/// The `mesh__send` body of `kind`. A task is built against `card`, the destination's
/// last status card, and a cancel notice's `message` is its text.
fn send_outbound(
    kind: SendKind,
    message: &str,
    args: &Value,
    card: Option<&StatusCard>,
) -> Result<OutboundPeer, SendError> {
    let in_reply_to = reply_target(args);
    match kind {
        SendKind::Plain | SendKind::Note => {
            peer_outbound(PeerKind::Message, message, in_reply_to, args)
        }
        SendKind::Reply => peer_outbound(PeerKind::Reply, message, in_reply_to, args),
        SendKind::Task => {
            let now = unix_secs(SystemTime::now());
            Ok(task_draft(message, args)?.build(card, now)?)
        }
        SendKind::Cancel => CancelDraft {
            task_id: in_reply_to.ok_or(SendError::InvalidFields(CANCEL_NEEDS_IN_REPLY_TO))?,
            text: message,
            title: optional_str(args, "title"),
            thread: thread_arg(args),
        }
        .build(),
    }
}

fn peer_outbound(
    kind: PeerKind,
    message: &str,
    in_reply_to: Option<&str>,
    args: &Value,
) -> Result<OutboundPeer, SendError> {
    let title = args.get("title").and_then(Value::as_str);
    let thread = thread_arg(args).filter(|_| kind != PeerKind::Bulletin);
    OutboundPeer::new(kind, message, title, in_reply_to, None)?.with_thread(thread)
}

fn reply_target(args: &Value) -> Option<&str> {
    optional_str(args, "in_reply_to")
}

fn thread_arg(args: &Value) -> Option<String> {
    optional_str(args, "thread").map(str::to_string)
}

/// The task `mesh__send` describes; the shape rules are the draft's to judge.
fn task_draft<'a>(message: &'a str, args: &'a Value) -> Result<TaskDraft<'a>, DraftError> {
    let params = match args.get("params") {
        None | Some(Value::Null) => serde_json::Map::new(),
        Some(Value::Object(params)) => params.clone(),
        Some(_) => return Err(DraftError::ParamsNotAMap),
    };
    let expires_in_secs = match args.get("expires_in_secs") {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.as_u64().ok_or(DraftError::BadExpiry)?),
    };
    Ok(TaskDraft {
        profile: optional_str(args, "profile"),
        params,
        expires_in_secs,
        thread: thread_arg(args),
        files: Vec::new(),
        title: optional_str(args, "title"),
        text: message,
    })
}

/// What a `mesh__send` call sends: its `kind`, read beside whether it carries
/// `in_reply_to`.
pub(super) fn send_kind(args: &Value) -> Result<SendKind, SendError> {
    let has_in_reply_to = reply_target(args).is_some();
    let Some(word) = optional_str(args, "kind") else {
        return Ok(if has_in_reply_to {
            SendKind::Reply
        } else {
            SendKind::Plain
        });
    };
    let kind = SendKind::from_word(word).ok_or(SendError::InvalidFields(KIND_IS_REPLY_OR_NOTE))?;
    match (kind, has_in_reply_to) {
        (SendKind::Reply | SendKind::Note | SendKind::Cancel, true) | (SendKind::Task, false) => {
            Ok(kind)
        }
        (SendKind::Note, false) => Err(SendError::InvalidFields(NOTE_NEEDS_IN_REPLY_TO)),
        (SendKind::Reply, false) => Err(SendError::InvalidFields(REPLY_NEEDS_IN_REPLY_TO)),
        (SendKind::Cancel, false) => Err(SendError::InvalidFields(CANCEL_NEEDS_IN_REPLY_TO)),
        (SendKind::Task, true) => Err(SendError::InvalidFields(TASK_TAKES_NO_IN_REPLY_TO)),
        (SendKind::Plain, _) => Err(SendError::InvalidFields(KIND_IS_REPLY_OR_NOTE)),
    }
}

pub(super) fn is_interim_note(out: &OutboundPeer) -> bool {
    out.kind == PeerKind::Message && out.in_reply_to.is_some()
}

pub(super) async fn handle_peers(runtime: &MeshRuntime, args: &Value) -> Result<Value> {
    let with_status = args
        .get("with_status")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let mut records = runtime.listed_peers();
    records.sort_by_key(|peer| std::cmp::Reverse(peer.last_seen));

    let mut peers = Vec::with_capacity(records.len());
    let mut status_lookups = Vec::new();
    let trust = runtime.trust();
    let sessions = runtime.registered_sessions();
    let naming = Naming::of_runtime(runtime);
    let hashes: Vec<_> = records.iter().filter_map(listed_destination).collect();
    let routed = runtime.routed(&hashes).await;
    let now = SystemTime::now();
    for (index, peer) in records.iter().enumerate() {
        let facts = PeerFacts::of(runtime, peer, &sessions, &trust, &routed);
        let mut row = json!({
            "destination": peer.destination_hash,
            "identity": peer.identity_hash,
            "display_name": peer
                .display_name
                .as_deref()
                .and_then(|name| display_text(name, DISPLAY_NAME_MAX_CHARS)),
            "name_hash": peer.name_hash,
            "trust": facts.trust_label,
            "compatibility": peer.compatibility.status_word(),
            "last_seen_secs_ago": now.duration_since(peer.last_seen).unwrap_or_default().as_secs(),
            "first_seen": rfc3339_utc(peer.first_seen),
            "hops": facts.hops,
            "reachable": facts.reachable,
        });
        if let Some(note) = peer.compatibility_line() {
            row["compatibility_note"] = json!(note);
        }
        if let Some(left_at) = peer.left_at {
            row["left_secs_ago"] = json!(now.duration_since(left_at).unwrap_or_default().as_secs());
        }
        match runtime.identity_at(&peer.destination_hash) {
            Some(identity) if same_hash(&identity, &peer.identity_hash) => {
                naming.name(&mut row, Some(&identity), &peer.destination_hash);
            }
            _ => naming.name_claimed(&mut row, &peer.identity_hash, &peer.destination_hash),
        }
        if facts.own_gone {
            row["session_gone"] = json!(true);
        }
        peers.push(row);
        // A session of yours that has gone is not asked, and neither is a peer that said
        // it was leaving.
        if with_status
            && facts.path_known()
            && !facts.own_gone
            && !facts.left
            && facts.grant().decision == Decision::Allow
            && let Some(desc) = runtime
                .resolve_destination_kept(&peer.destination_hash)
                .await
        {
            status_lookups.push((index, desc));
        }
    }

    if with_status {
        let options = RequestOptions {
            request_timeout: STATUS_REQUEST_TIMEOUT,
            link_timeout: STATUS_REQUEST_TIMEOUT,
            path_requested: false,
            foreground: false,
            first_contact: false,
        };
        let permits = runtime.card_cadence().status_permits();
        let cards: Vec<_> = stream::iter(status_lookups)
            .map(|(index, desc)| {
                let permits = permits.clone();
                async move {
                    // A closed semaphore only means the node is stopping; ask anyway.
                    let _permit = permits.acquire_owned().await.ok();
                    (index, runtime.request_status_with(&desc, options).await)
                }
            })
            .buffer_unordered(STATUS_MAX_CONCURRENCY)
            .collect()
            .await;
        for (index, outcome) in cards {
            match outcome {
                Ok(card) => {
                    let now_unix = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .map_or(0, |elapsed| elapsed.as_secs());
                    peers[index]["status"] =
                        card_value(&card, &records[index].destination_hash, now_unix);
                }
                Err(err) => {
                    debug!(
                        "Mesh tool peers: the status card of {} was not read: {}",
                        short(&records[index].destination_hash),
                        redact_hashes(&err.log_text())
                    );
                    peers[index]["status_error"] = json!(err.to_string());
                    if let StatusError::Declined(d) = &err {
                        peers[index]["next_action"] = json!(d.next_action());
                    }
                }
            }
        }
    }

    let mut result = json!({
        "peers": peers,
        "count": peers.len(),
    });
    if !peers.is_empty() {
        result["note"] = json!(PEER_TEXT_IS_DATA);
    }
    Ok(result)
}

pub(super) async fn handle_send(
    slot: &MeshSlot,
    runtime: &MeshRuntime,
    args: &Value,
) -> Result<Value> {
    let to = required_str(args, "to")?;
    // The kind is judged before `message` is required, so a bad kind sent without a
    // message is refused for the kind.
    let kind = match send_kind(args) {
        Ok(kind) => kind,
        Err(err) => return Ok(send_error(&err)),
    };
    let message = match kind {
        SendKind::Cancel => optional_str(args, "message").unwrap_or(CANCEL_TEXT),
        _ => required_str(args, "message")?,
    };

    let Some(destination) = canonical_hash(to) else {
        return Ok(not_a_session_hash("to", to, "Nothing was sent."));
    };
    // The card is read before anything is sent or opened, so a task to a session not
    // known to take one goes nowhere.
    let card = (kind == SendKind::Task)
        .then(|| runtime.last_card(&destination))
        .flatten();
    let built = send_outbound(kind, message, args, card.as_ref()).and_then(|out| {
        slot.refuse_unseen_thread(&out)?;
        slot.inherit_reply_thread(out)
    });
    let out = match built {
        Ok(out) => out,
        Err(err) => return Ok(send_error(&err)),
    };
    if kind == SendKind::Cancel
        && let Some(task_id) = out.in_reply_to.as_deref()
        && let Some(err) = unheld_cancel(slot, task_id, &destination)
    {
        return Ok(send_error(&err));
    }
    // mesh__send does not pass trusted_peer, so the own-session refusal is checked here,
    // after the message fields, as an access request checks its paths first.
    if runtime.is_own_destination(&destination) {
        return Ok(send_error(&SendError::OwnSession { own: destination }));
    }
    let naming = Naming::of_runtime(runtime);
    // A first contact is asked for before the send, as the send would ask, so the
    // session's user is known and the correlation is open before anything goes out: a
    // reply over a fast link that beats the acknowledgement then still lands as a reply.
    let mut first_contact = false;
    if runtime.identity_at(&destination).is_none()
        && runtime
            .ask_refusal(AskPolicy::ModelCalled, &destination)
            .is_none()
    {
        match runtime.peer_asking_if_unheard(&destination).await {
            Ok((_, asked)) => first_contact = asked,
            Err(miss) => {
                return Ok(named_send_error(
                    &SendError::Unheard { destination, miss },
                    &naming,
                    None,
                ));
            }
        }
    }
    let known = runtime.identity_at(&destination);
    let thread = sent_thread(&out);
    let open = match (kind, known.as_deref()) {
        (SendKind::Task, Some(identity)) => Some(TrackedOpen::Required(CorrelationOpen {
            kind: CorrelationKind::Task,
            sent_by: SentBy::Model,
            destination: &destination,
            identity,
            id: &out.id,
            thread: thread.unwrap_or(&out.id),
            question: message,
            now: SystemTime::now(),
            timeout: DEFAULT_COLLECT_TIMEOUT,
            profile: optional_str(args, "profile"),
        })),
        // Only a session whose user is known can answer a task this node collects.
        (SendKind::Task, None) => {
            let heard = runtime.peer_row(&destination).is_some();
            return Ok(named_send_error(
                &SendError::NotTrusted { destination, heard },
                &naming,
                None,
            ));
        }
        (_, Some(identity)) => Some(TrackedOpen::Message {
            destination: &destination,
            identity,
        }),
        (_, None) => None,
    };
    let (sent, identity) = slot
        .send_tracked(
            runtime,
            Background { first_contact },
            TrackedSend {
                open,
                sent_by: SentBy::Model,
                to,
                out: &out,
                thread,
            },
            |sent| {
                let identity = runtime.identity_at(&destination);
                if let Err(err) = sent {
                    debug!(
                        "Mesh tool send to {} failed: {}",
                        short(&destination),
                        redact_hashes(&err.log_text())
                    );
                }
                identity
            },
            |identity| {
                thread
                    .filter(|_| out.kind == PeerKind::Message && out.in_reply_to.is_none())
                    .map(|thread| {
                        (
                            thread,
                            destination.as_str(),
                            identity.clone().unwrap_or_default(),
                        )
                    })
            },
        )
        .await?;
    match sent {
        Ok(outcome) => {
            let mut result = json!({
                "status": "sent",
                "id": outcome.id,
                "via": outcome.via,
                "to": destination,
                "kind": out.kind,
                "in_reply_to": out.in_reply_to,
                "thread": thread,
            });
            naming.name(&mut result, identity.as_deref(), &destination);
            if kind == SendKind::Task {
                result["next_action"] = json!(collect_next_action(&outcome.id));
                result["message"] = json!(format!(
                    "Its `accepted` reply and then its result arrive as system_notifications entries; collect them with mesh__collect --id {}.",
                    outcome.id
                ));
            } else if kind == SendKind::Cancel {
                result["note"] = json!(CANCEL_KEEPS_THE_TASK_OPEN);
            } else if is_interim_note(&out) {
                result["note"] = json!(INTERIM_NOTE_KEEPS_THE_QUESTION_OPEN);
            } else if thread.is_none() {
                result["note"] = json!(REPLY_THREAD_IS_THE_RECEIVERS);
            }
            if let Some(departed) = outcome.departed {
                let who = naming.local(identity.as_deref(), &destination);
                let held = if out.kind == PeerKind::Reply {
                    Held::Reply
                } else {
                    Held::Message
                };
                result["departed"] = departed_result(&who, departed, held, SystemTime::now());
            }
            if let Some(warning) = held_reply_code_warning(
                runtime,
                &naming,
                identity.as_deref(),
                &destination,
                outcome.via,
            ) {
                result["warning"] = json!(warning);
            }
            Ok(result)
        }
        Err(err) => Ok(failed_send_result(
            runtime,
            &err,
            &naming,
            identity.as_deref(),
            &destination,
        )),
    }
}

/// The warning a send, an ask or a failed fetch to `destination` carries while that
/// session still holds this session's reply code, `tail` saying what follows from that.
/// Each reads it after the call, since an answer from the session clears it.
fn reply_code_warning(
    runtime: &MeshRuntime,
    naming: &Naming,
    identity: Option<&str>,
    destination: &str,
    tail: String,
) -> Option<String> {
    runtime.pending_connect(destination)?;
    Some(format!("{}{tail}", naming.local(identity, destination)))
}

/// The warning a send or an unwaited ask that went `via` carries: none for a delivery
/// over a link, which was the session answering.
fn held_reply_code_warning(
    runtime: &MeshRuntime,
    naming: &Naming,
    identity: Option<&str>,
    destination: &str,
    via: PeerVia,
) -> Option<String> {
    match via {
        PeerVia::Direct => None,
        PeerVia::StoreAndForward => reply_code_warning(
            runtime,
            naming,
            identity,
            destination,
            reply_code_waiting_tail(),
        ),
    }
}

/// The result of a send or an ask that failed with `err`, with the reply code note when
/// the session still holds this one's reply code.
fn failed_send_result(
    runtime: &MeshRuntime,
    err: &SendError,
    naming: &Naming,
    identity: Option<&str>,
    destination: &str,
) -> Value {
    let mut result = named_send_error(err, naming, identity);
    if let Some(warning) = reply_code_warning(
        runtime,
        naming,
        identity,
        destination,
        reply_code_failure_tail(err),
    ) {
        result["warning"] = json!(warning);
    }
    result
}

/// A `to` or `peer` that is not a full session address names no session the call could
/// check trust for, so it is refused as the wrong argument rather than as an untrusted
/// session; `nothing` says what did not happen.
fn not_a_session_hash(field: &str, value: &str, nothing: &str) -> Value {
    json!({
        "status": "error",
        "kind": "not_a_session_hash",
        "message": format!(
            "'{value}' is not a full session address; `{field}` takes the full session address, its `destination` in mesh__peers, never a name or an 8-character prefix. {nothing}"
        ),
    })
}

/// The thread the result may claim: the one on the wire, or a root message's own id,
/// which the receiver reads the same way. A reply that carries none is filed by the
/// receiver under a thread this node does not know, so nothing is claimed.
fn sent_thread(out: &OutboundPeer) -> Option<&str> {
    match (&out.thread, &out.in_reply_to) {
        (Some(thread), _) => Some(thread),
        (None, None) => Some(&out.id),
        (None, Some(_)) => None,
    }
}

/// Why a cancel naming `task_id` may not go to `destination`: a cancel stops only a task
/// this session sent that is still sent or accepted, and goes only where that task went.
fn unheld_cancel(slot: &MeshSlot, task_id: &str, destination: &str) -> Option<SendError> {
    match slot.correlations().open_task(task_id) {
        None => Some(SendError::InvalidWork(format!(
            "in_reply_to \"{task_id}\" names no task this session sent that is still sent or accepted, so there is nothing to cancel; kind: \"cancel\" stops only a task this session's mesh__send kind: \"task\" sent and whose result has not arrived"
        ))),
        Some(correlation) if correlation.record.peer_destination != destination => {
            Some(SendError::InvalidWork(format!(
                "task \"{task_id}\" went to {}, not to {destination}; send its cancel with that session as `to`",
                correlation.record.peer_destination
            )))
        }
        Some(_) => None,
    }
}

/// The correlation is opened before the send so a reply that beats the send's
/// acknowledgement still matches; a send that fails abandons it again.
pub(super) async fn handle_ask(
    ctx: &RequestContext,
    runtime: &MeshRuntime,
    args: &Value,
) -> Result<Value> {
    let to = required_str(args, "to")?;
    let message = required_str(args, "message")?;
    let timeout = collect_timeout(args)?;
    let wait = args.get("wait").and_then(Value::as_bool).unwrap_or(false);

    if canonical_hash(to).is_none() {
        return Ok(not_a_session_hash("to", to, "Nothing was asked."));
    }
    let slot = &ctx.app.mesh;
    let out = match outbound_from_args(PeerKind::Ask, message, args)
        .and_then(|out| slot.refuse_unseen_thread(&out).map(|()| out))
    {
        Ok(out) => out,
        Err(err) => return Ok(send_error(&err)),
    };
    let (destination, peer, first_contact) = match trusted_peer(runtime, to).await {
        Ok(trusted) => trusted,
        Err(refusal) => return Ok(refusal),
    };
    let identity = runtime.identity_at(&destination);
    let naming = Naming::of_runtime(runtime);

    let now = SystemTime::now();
    let thread = out.thread.clone().unwrap_or_else(|| out.id.clone());
    let (sent, ()) = slot
        .send_tracked(
            runtime,
            Background { first_contact },
            TrackedSend {
                open: Some(TrackedOpen::Required(CorrelationOpen {
                    kind: CorrelationKind::Ask,
                    sent_by: SentBy::Model,
                    destination: &destination,
                    identity: &peer.identity_hash,
                    id: &out.id,
                    thread: &thread,
                    question: message,
                    now,
                    timeout,
                    profile: None,
                })),
                sent_by: SentBy::Model,
                to: &destination,
                out: &out,
                thread: Some(&thread),
            },
            |_| (),
            |()| None,
        )
        .await?;
    let outcome = match sent {
        Ok(outcome) => outcome,
        Err(err) => {
            return Ok(failed_send_result(
                runtime,
                &err,
                &naming,
                identity.as_deref(),
                &destination,
            ));
        }
    };

    // A peer that said it left answers nothing until it is back, so the wait would only run
    // out; the question stays open and is collected as any other.
    let left = matches!(outcome.departed, Some(Departure::Left(_)));
    if wait && !left {
        let mut result = collect_reply(ctx, "mesh__ask", &outcome.id, timeout).await;
        if let Some(departed) = outcome.departed
            && result.is_object()
        {
            let who = naming.local(identity.as_deref(), &destination);
            result["departed"] = departed_result(&who, departed, Held::Message, SystemTime::now());
        }
        // A reply clears the reply code, and proves they heard this session.
        if result.is_object()
            && let Some(warning) = reply_code_warning(
                runtime,
                &naming,
                identity.as_deref(),
                &destination,
                reply_code_waiting_tail(),
            )
        {
            result["warning"] = json!(warning);
        }
        return Ok(result);
    }
    let mut result = json!({
        "status": "asked",
        "id": outcome.id,
        "via": outcome.via,
        "to": destination,
        "thread": thread,
        "next_action": collect_next_action(&outcome.id),
        "message": format!(
            "The reply arrives as a system_notifications entry; collect it with mesh__collect --id {}.",
            outcome.id
        ),
    });
    naming.name(&mut result, identity.as_deref(), &destination);
    if let Some(departed) = outcome.departed {
        let who = naming.local(identity.as_deref(), &destination);
        result["departed"] = departed_result(&who, departed, Held::Message, SystemTime::now());
    }
    if let Some(warning) = held_reply_code_warning(
        runtime,
        &naming,
        identity.as_deref(),
        &destination,
        outcome.via,
    ) {
        result["warning"] = json!(warning);
    }
    Ok(result)
}

pub(super) async fn handle_collect(ctx: &RequestContext, args: &Value) -> Result<Value> {
    let id = required_str(args, "id")?;
    Ok(collect_reply(ctx, "mesh__collect", id, collect_timeout(args)?).await)
}

/// Nothing here cancels: a timeout or a Ctrl-C leaves the question open for the reply
/// to answer later. The wait is sliced so a child blocked on a `user__*` escalation is
/// not starved while this call blocks; the pending escalations come back instead. A
/// question the peer's human has been asked comes back at once as escalated: the
/// question stays open, and the reply's arrival is notified like any other.
async fn collect_reply(ctx: &RequestContext, tool: &str, id: &str, timeout: Duration) -> Value {
    let mut result = wait_for_reply(ctx, tool, id, timeout).await;
    name_open_question(&ctx.app.mesh, id, &mut result);
    result
}

/// Names the session a still-open question `id` was asked of on a result that names
/// none yet (pending, escalated, interrupted). Its user is read from what proves it, as
/// everywhere, never from the identity the question was filed under.
fn name_open_question(slot: &MeshSlot, id: &str, result: &mut Value) {
    if result.get("user").is_some() {
        return;
    }
    let Some(destination) = slot
        .correlations()
        .list()
        .into_iter()
        .find(|correlation| correlation.record.id == id)
        .map(|correlation| correlation.record.peer_destination)
    else {
        return;
    };
    let identity = slot
        .get()
        .and_then(|runtime| runtime.identity_at(&destination));
    Naming::of(slot).name(result, identity.as_deref(), &destination);
}

enum SlicedWait<T> {
    /// The last outcome: settled, or the one in hand when the deadline passed.
    Done(T),
    Interrupted,
    /// A user message or a steer arrived: the outcome in hand, and why.
    Woken(T, Wake),
    /// Child escalations are pending: the outcome in hand, and their summary.
    Escalations(T, Vec<Value>),
}

/// Runs `wait` in slices of at most `COLLECT_WAIT_SLICE` until `settled` holds or
/// `timeout` passes. Between slices a user interrupt ends the wait, and so do a user
/// message, a steer and pending child escalations, which are handed back so the caller
/// can return them. A settled outcome wins over a wake and over escalations.
async fn sliced_wait<T, F, Fut>(
    ctx: &RequestContext,
    timeout: Duration,
    mut wait: F,
    settled: impl Fn(&T) -> bool,
) -> SlicedWait<T>
where
    F: FnMut(Duration) -> Fut,
    Fut: Future<Output = T>,
{
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let slice = remaining.min(COLLECT_WAIT_SLICE);
        let outcome = tokio::select! {
            outcome = wait(slice) => outcome,
            _ = wait_user_interrupt(ctx.session_abort.as_ref()) => return SlicedWait::Interrupted,
        };
        if settled(&outcome) {
            return SlicedWait::Done(outcome);
        }
        crate::function::wait_race_point();
        if let Some(wake) = ctx.wake_reason() {
            return SlicedWait::Woken(outcome, wake);
        }
        if let Some(queue) = ctx.root_escalation_queue()
            && queue.has_pending()
        {
            return SlicedWait::Escalations(outcome, queue.pending_summary());
        }
        if tokio::time::Instant::now() >= deadline {
            return SlicedWait::Done(outcome);
        }
    }
}

async fn wait_for_reply(ctx: &RequestContext, tool: &str, id: &str, timeout: Duration) -> Value {
    let correlations = ctx.app.mesh.correlations();
    if let Some(correlation) = correlations.get(id)
        && correlation.record.kind == CorrelationKind::Message
    {
        return message_has_nothing_to_collect(id, &correlation.record.thread);
    }
    let waited = sliced_wait(
        ctx,
        timeout,
        |slice| correlations.wait(id, slice),
        |outcome| !matches!(outcome, WaitOutcome::Pending | WaitOutcome::Accepted),
    )
    .await;
    let still_open = |outcome: &WaitOutcome| {
        if *outcome == WaitOutcome::Accepted {
            "The task was accepted and is still running"
        } else if correlations
            .get(id)
            .is_some_and(|correlation| correlation.record.kind == CorrelationKind::Task)
        {
            "The task is still open"
        } else {
            "The question is still open"
        }
    };
    let outcome = match waited {
        SlicedWait::Done(outcome) => outcome,
        SlicedWait::Interrupted => {
            return json!({
                "status": "interrupted",
                "id": id,
                "message": "mesh__collect was interrupted; the question stays open. Collect it again later.",
            });
        }
        SlicedWait::Woken(outcome, wake) => {
            let mut woken = json!({
                "status": wake.status(),
                "id": id,
                "next_action": collect_next_action(id),
                "message": wake.early_return_message(
                    tool,
                    still_open(&outcome),
                    "call mesh__collect on it again",
                ),
            });
            if outcome == WaitOutcome::Accepted {
                woken["disposition"] = json!("accepted");
            }
            return woken;
        }
        SlicedWait::Escalations(outcome, pending_escalations) => {
            let still = still_open(&outcome);
            let mut pending = json!({
                "status": "pending",
                "id": id,
                "next_action": collect_next_action(id),
                "pending_escalations": pending_escalations,
                "message": format!("{still}, but child agents have pending escalations that need your reply. Reply via agent__reply_escalation, then call mesh__collect again."),
            });
            if outcome == WaitOutcome::Accepted {
                pending["disposition"] = json!("accepted");
            }
            return pending;
        }
    };
    match outcome {
        WaitOutcome::Replied(_) => match correlations.take_answer(id) {
            Some(reply) => {
                let mut payload = serde_json::to_value(&reply).unwrap_or_default();
                fence_message(&mut payload, &reply.source_destination, false);
                let mut replied = json!({
                    "status": "replied",
                    "id": id,
                    "from": reply.source_destination,
                    "disposition": reply.disposition().wire_name(),
                    "thread": reply.thread(),
                    "reply": payload,
                    "note": PEER_TEXT_IS_DATA,
                });
                Naming::of(&ctx.app.mesh).name(
                    &mut replied,
                    Some(&reply.source_identity),
                    &reply.source_destination,
                );
                if let Some(retry_after) = reply.retry_after {
                    replied["retry_after"] = json!(retry_after);
                }
                replied
            }
            None => collected_by_another_call(id),
        },
        WaitOutcome::Pending => json!({
            "status": "pending",
            "id": id,
            "next_action": collect_next_action(id),
            "message": format!(
                "No reply yet after {} s. The question stays open; you will get a system_notifications entry when the reply lands. Continue with other work or collect again.",
                timeout.as_secs()
            ),
        }),
        WaitOutcome::Escalated => json!({
            "status": "escalated",
            "id": id,
            "next_action": collect_next_action(id),
            "message": "That session's user has been asked; the question stays open. Collect again later.",
        }),
        WaitOutcome::Accepted => json!({
            "status": "pending",
            "id": id,
            "disposition": "accepted",
            "next_action": collect_next_action(id),
            "message": "The task was accepted and is still running; you will get a system_notifications entry when its result lands. Continue with other work or collect again.",
        }),
        WaitOutcome::Unknown => asked_by_another_session(ctx, id).unwrap_or_else(|| {
            json!({
                "status": "error",
                "message": format!(
                    "No open question or message with id '{id}'. It may have been collected already, answered, or abandoned; mesh__check_inbox lists answered questions awaiting collection and holds the replies to your messages, and mesh__ask opens a new question."
                ),
            })
        }),
    }
}

/// The refusal for collecting `id` when another session on this config dir asked it:
/// only the asking session holds the question, so only it can collect the reply. `None`
/// when no other session asked it. A message another session sent has nothing to
/// collect anywhere: its reply lands in that session's inbox.
fn asked_by_another_session(ctx: &RequestContext, id: &str) -> Option<Value> {
    let runtime = ctx.app.mesh.get()?;
    let (ask, asker) = runtime
        .other_sessions_asked(SystemTime::now())
        .into_iter()
        .find(|(ask, _)| ask.record.id == id)?;
    if ask.record.kind == CorrelationKind::Message {
        let thread = &ask.record.thread;
        let sender = match asker {
            Some(InstanceSession::Running(session)) => format!("your session '{session}'"),
            Some(InstanceSession::Gone(session)) => {
                format!("your session '{session}', which is no longer running")
            }
            None => "another of your sessions that is no longer running here".to_string(),
        };
        return Some(json!({
            "status": "error",
            "kind": "sent_by_another_session",
            "id": id,
            "thread": thread,
            "message": format!(
                "'{id}' is a message sent by {sender}, not this one, so it has nothing to collect; its reply lands in that session's inbox in thread {thread}. Nothing needs to be done here."
            ),
        }));
    }
    let message = match asker {
        Some(InstanceSession::Running(session)) => format!(
            "Question '{id}' was asked by your session '{session}', not this one, and only the session that asked a question can collect its reply. Leave it to that session's mesh__collect --id {id}; nothing needs to be done here."
        ),
        Some(InstanceSession::Gone(session)) => format!(
            "Question '{id}' was asked by your session '{session}', which is no longer running, and only the session that asked a question can collect its reply. Your user can resume that session and turn the mesh on there to collect it; nothing needs to be done here."
        ),
        None => format!(
            "Question '{id}' was asked by another of your sessions that is no longer running here, and only the session that asked a question can collect its reply. Nothing in this session can collect it; it expires {} days after it was sent.",
            PENDING_TTL.as_secs() / 86_400
        ),
    };
    Some(json!({
        "status": "error",
        "kind": "asked_by_another_session",
        "id": id,
        "message": message,
    }))
}

/// A message's reply is never parked for collection: it closes the correlation and
/// lands in the inbox in the message's thread, so there is nothing to wait for here.
fn message_has_nothing_to_collect(id: &str, thread: &str) -> Value {
    json!({
        "status": "message",
        "id": id,
        "thread": thread,
        "next_action": CHECK_INBOX_NEXT_ACTION,
        "message": format!(
            "'{id}' is a message, not a question, so it has nothing to collect; its reply lands in the inbox in thread {thread}. Read it with mesh__check_inbox."
        ),
    })
}

/// The answer was there when the wait ended and gone by the time this call reached for
/// it: another collect of the same id took it in between.
pub(super) fn collected_by_another_call(id: &str) -> Value {
    json!({
        "status": "error",
        "message": format!(
            "The reply to '{id}' was collected by another call before this one could read it. mesh__check_inbox lists what is still waiting."
        ),
    })
}

/// How many of the newest open question ids an unknown-id refusal lists.
const RECENT_QUESTIONS_SHOWN: usize = 10;

/// Waits like `mesh__collect`, sliced, interruptible and yielding to pending child
/// escalations, but for any of several questions, and takes no reply: each ready one is
/// still there for `mesh__collect`.
pub(super) async fn handle_wait(ctx: &RequestContext, args: &Value) -> Result<Value> {
    // Counted as given, before `wait_ids_arg` drops repeats.
    let given = args
        .get("ids")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    if given > MAX_WAIT_IDS {
        return Ok(json!({
            "status": "error",
            "kind": "too_many_ids",
            "message": format!(
                "mesh__wait watches at most {MAX_WAIT_IDS} ids and {given} were given; nothing was waited on. Pass fewer ids, or leave `ids` out to watch every open question."
            ),
        }));
    }
    let requested = wait_ids_arg(args)?;
    let timeout = collect_timeout(args)?;
    let slot = &ctx.app.mesh;
    let listed = slot.correlations().list();
    let watched = match watched_questions(&listed, requested) {
        Ok(watched) => watched,
        Err(refusal) => return Ok(refusal),
    };
    if watched.is_empty() {
        return Ok(json!({
            "status": "none",
            "ready": [],
            "waiting": [],
            "message": "Nothing to wait for: this session has no open question. mesh__ask opens one.",
        }));
    }

    let correlations = slot.correlations();
    let waited = sliced_wait(
        ctx,
        timeout,
        |slice| correlations.wait_any(&watched, slice),
        |readiness| wait_any_settled(readiness),
    )
    .await;
    let readiness = match waited {
        SlicedWait::Done(readiness) => readiness,
        SlicedWait::Interrupted => {
            return Ok(json!({
                "status": "interrupted",
                "ready": [],
                "waiting": watched,
                "message": "mesh__wait was interrupted; the questions stay open. Wait again later or collect them with mesh__collect.",
            }));
        }
        SlicedWait::Woken(_, wake) => {
            return Ok(json!({
                "status": wake.status(),
                "ready": [],
                "waiting": watched,
                "message": wake.early_return_message(
                    "mesh__wait",
                    "The watched questions are still open",
                    "wait again",
                ),
            }));
        }
        SlicedWait::Escalations(_, pending) => {
            return Ok(json!({
                "status": "pending",
                "ready": [],
                "waiting": watched,
                "pending_escalations": pending,
                "message": "The questions are still open, but child agents have pending escalations that need your reply. Reply via agent__reply_escalation, then call mesh__wait again.",
            }));
        }
    };
    Ok(wait_result(slot, &listed, readiness, timeout))
}

/// The ids `mesh__wait` watches: the `requested` ones, each an open question of this
/// session, or every open question when none is requested. `Err` is the refusal, given
/// before anything is waited on.
fn watched_questions(listed: &[Correlation], requested: Vec<String>) -> Result<Vec<String>, Value> {
    let questions: Vec<&str> = listed
        .iter()
        .filter(|correlation| correlation.record.kind == CorrelationKind::Ask)
        .map(|correlation| correlation.record.id.as_str())
        .collect();
    if requested.is_empty() {
        return Ok(questions.into_iter().map(String::from).collect());
    }
    for id in &requested {
        match listed
            .iter()
            .find(|correlation| &correlation.record.id == id)
        {
            Some(correlation) if correlation.record.kind == CorrelationKind::Message => {
                let thread = &correlation.record.thread;
                return Err(json!({
                    "status": "error",
                    "kind": "not_a_question",
                    "id": id,
                    "thread": thread,
                    "next_action": CHECK_INBOX_NEXT_ACTION,
                    "message": format!(
                        "'{id}' is a message, not a question, so mesh__wait has nothing to wait for; its reply lands in the inbox in thread {thread}. Read it with mesh__check_inbox. Nothing was waited on."
                    ),
                }));
            }
            Some(_) => {}
            None => {
                let recent = &questions[..questions.len().min(RECENT_QUESTIONS_SHOWN)];
                let more = questions.len() - recent.len();
                let shown = if recent.is_empty() {
                    "none".to_string()
                } else if more == 0 {
                    recent.join(", ")
                } else {
                    format!("{} (+{more} more)", recent.join(", "))
                };
                return Err(json!({
                    "status": "error",
                    "kind": "unknown_id",
                    "id": id,
                    "recent_ids": recent,
                    "message": format!(
                        "No open question '{id}' in this session; recent ids: {shown}. Nothing was waited on. It may have been collected already; mesh__check_inbox lists answered questions awaiting collection."
                    ),
                }));
            }
        }
    }
    Ok(requested)
}

/// The `mesh__wait` result for where each watched question stood when the wait ended.
/// A question gone meanwhile was collected by another call or closed; it is listed
/// apart so it is not waited on again.
fn wait_result(
    slot: &MeshSlot,
    listed: &[Correlation],
    readiness: Vec<(String, Readiness)>,
    timeout: Duration,
) -> Value {
    let naming = Naming::of(slot);
    let mut ready = Vec::new();
    let mut waiting = Vec::new();
    let mut gone = Vec::new();
    for (id, readiness) in readiness {
        let state = match readiness {
            Readiness::Answered => "answered",
            Readiness::Escalated => "escalated",
            Readiness::Waiting => {
                waiting.push(id);
                continue;
            }
            Readiness::Gone => {
                gone.push(id);
                continue;
            }
        };
        let mut row = json!({
            "id": id,
            "state": state,
            "next_action": collect_next_action(&id),
        });
        if let Some(destination) = listed
            .iter()
            .find(|correlation| correlation.record.id == id)
            .map(|correlation| correlation.record.peer_destination.as_str())
        {
            row["to"] = json!(destination);
            naming.name(
                &mut row,
                slot.identity_at(destination).as_deref(),
                destination,
            );
        }
        ready.push(row);
    }

    let mut result = if !ready.is_empty() {
        let ids = ready
            .iter()
            .filter_map(|row| row["id"].as_str())
            .collect::<Vec<_>>()
            .join(", ");
        json!({
            "status": "ready",
            "ready": ready,
            "waiting": waiting,
            "message": format!("Ready: {ids}. Collect each one with the command in its `next_action`; mesh__wait did not consume any reply."),
        })
    } else if waiting.is_empty() {
        json!({
            "status": "none",
            "ready": [],
            "waiting": [],
            "message": "Nothing left to wait for: the watched questions were collected or closed meanwhile.",
        })
    } else {
        json!({
            "status": "timeout",
            "ready": [],
            "waiting": waiting,
            "message": format!(
                "No watched question was ready after {} s. They stay open; you will get a system_notifications entry when a reply lands. Continue with other work or wait again.",
                timeout.as_secs()
            ),
        })
    };
    if !gone.is_empty() {
        result["gone"] = json!(gone);
    }
    result
}

/// The inbox as the model reads it: the messages it has not read yet, which stay in the
/// inbox for the person at the keyboard, grouped by sender and thread in first-seen
/// order, since a thread id is the peer's own text and one peer must not file into
/// another's conversation, and the questions of ours whose answer waits to be collected
/// or whose peer has asked its human. A peer's `title`, `content`, `fields` and text and
/// data parts are gathered into one fenced `text` block per message before the model
/// reads them. Entries this node filed itself, its envoy's reply or one typed with
/// `.mesh envoy answer`, carry `from_self: true`.
pub(super) fn handle_check_inbox(slot: &MeshSlot) -> Value {
    let (envelopes, dropped) = slot.peer_inbox().read_for_model();
    let naming = Naming::of(slot);
    let mut threads: IndexMap<(String, String), (String, Vec<String>)> = IndexMap::new();
    let mut messages = Vec::with_capacity(envelopes.len());
    for envelope in envelopes {
        let mut payload = serde_json::to_value(&envelope.payload).unwrap_or_default();
        let mut from_self = false;
        let mut sender = None;
        if let EnvelopePayload::Peer(message) = &envelope.payload {
            from_self = slot.is_from_self(message);
            threads
                .entry((
                    message.source_destination.clone(),
                    message.thread().to_string(),
                ))
                .or_insert_with(|| (message.source_identity.clone(), Vec::new()))
                .1
                .push(message.message_id.clone());
            fence_message(&mut payload, &message.source_destination, from_self);
            sender = Some((&message.source_identity, &message.source_destination));
        }
        let mut entry = json!({
            "from": envelope.from,
            "to": envelope.to,
            "payload": payload,
            "timestamp": envelope.timestamp.to_rfc3339(),
        });
        if let Some((identity, destination)) = sender {
            naming.name(&mut entry, Some(identity), destination);
        }
        if from_self {
            entry["from_self"] = json!(true);
        }
        messages.push(entry);
    }
    let threads: Vec<Value> = threads
        .into_iter()
        .map(|((from, thread), (identity, ids))| {
            let mut group = json!({ "from": from, "thread": thread, "ids": ids });
            naming.name(&mut group, Some(&identity), &from);
            group
        })
        .collect();
    let correlations = slot.correlations().list();
    let answered_awaiting_collect: Vec<&str> = correlations
        .iter()
        .filter(|correlation| correlation.reply.is_some())
        .map(|correlation| correlation.record.id.as_str())
        .collect();
    let escalated_of = |kind: CorrelationKind| -> Vec<&str> {
        correlations
            .iter()
            .filter(|correlation| {
                correlation.record.state == PendingState::Escalated
                    && correlation.record.kind == kind
            })
            .map(|correlation| correlation.record.id.as_str())
            .collect()
    };
    let mut result = json!({
        "messages": messages,
        "count": messages.len(),
        "threads": threads,
        "answered_awaiting_collect": answered_awaiting_collect,
        "escalated": escalated_of(CorrelationKind::Ask),
        "escalated_messages": escalated_of(CorrelationKind::Message),
    });
    if !messages.is_empty() {
        result["note"] = json!(PEER_TEXT_IS_DATA);
    }
    if dropped > 0 {
        result["dropped"] = json!(dropped);
    }
    result
}

pub(super) async fn handle_broadcast(runtime: &MeshRuntime, args: &Value) -> Result<Value> {
    let message = required_str(args, "message")?;

    let out = match outbound_from_args(PeerKind::Bulletin, message, args) {
        Ok(out) => out,
        Err(err) => return Ok(send_error(&err)),
    };
    let outcome = match runtime.broadcast(&out).await {
        Ok(outcome) => outcome,
        Err(err) => return Ok(send_error(&err)),
    };
    if outcome.recipients.is_empty() {
        return Ok(json!({
            "status": "sent",
            "id": outcome.id,
            "recipients": [],
            "count": 0,
            "message": "No session you trust is reachable right now; nothing was sent. mesh__peers lists the sessions you have heard.",
        }));
    }
    let tally = outcome.tally();
    let naming = Naming::of_runtime(runtime);
    let mut recipients = Vec::with_capacity(outcome.recipients.len());
    for report in &outcome.recipients {
        let identity = runtime.identity_at(&report.destination);
        recipients.push(recipient_row(report, &naming, identity.as_deref())?);
    }
    Ok(json!({
        "status": "sent",
        "id": outcome.id,
        "recipients": recipients,
        "count": tally.recipients,
        "delivered": tally.delivered,
        "store_and_forward": tally.stored,
        "unreachable": tally.unreachable,
        "refused": tally.refused,
        "throttled": tally.throttled,
        "retry_later": tally.retry_later,
        "note": PEER_TEXT_IS_DATA,
    }))
}

pub(super) async fn handle_list(runtime: &MeshRuntime, args: &Value) -> Result<Value> {
    let peer = required_str(args, "peer")?;
    let prefix = optional_str(args, "prefix");
    let cursor = optional_str(args, "cursor");
    if canonical_hash(peer).is_none() {
        return Ok(not_a_session_hash("peer", peer, "Nothing was listed."));
    }
    let (record, route) = match trusted_destination(runtime, peer).await {
        Ok(trusted) => trusted,
        Err(refusal) => return Ok(refusal),
    };
    let outcome = runtime.list_shares(route, prefix, cursor).await;
    if let Err(err) = &outcome {
        debug!(
            "Mesh tool list of {} failed: {}",
            short(&record.destination_hash),
            redact_hashes(&err.log_text())
        );
    }
    let mut result = list_result(&record.destination_hash, prefix, outcome);
    Naming::of_runtime(runtime).name(
        &mut result,
        runtime.identity_at(&record.destination_hash).as_deref(),
        &record.destination_hash,
    );
    Ok(result)
}

pub(super) async fn handle_fetch(runtime: &MeshRuntime, args: &Value) -> Result<Value> {
    let peer = required_str(args, "peer")?;
    let path = required_str(args, "path")?;
    let if_sha256 = match optional_str(args, "if_sha256") {
        None => None,
        Some(hex) => Some(parse_sha256(hex)?),
    };
    if canonical_hash(peer).is_none() {
        return Ok(not_a_session_hash("peer", peer, "Nothing was fetched."));
    }
    let (destination, record, first_contact) = match trusted_peer(runtime, peer).await {
        Ok(trusted) => trusted,
        Err(refusal) => return Ok(refusal),
    };
    let naming = Naming::of_runtime(runtime);
    let identity = runtime.identity_at(&destination);
    let who = naming.local(identity.as_deref(), &destination).to_string();
    if let Some(reason) = spent_attachment(
        runtime.memory(),
        &destination,
        &record.identity_hash,
        path,
        SystemTime::now(),
    ) {
        let mut result = spent_attachment_result(&destination, &who, path, &reason).await;
        naming.name(&mut result, identity.as_deref(), &destination);
        return Ok(result);
    }
    let (mut result, failed) =
        match resolved_destination(runtime, &destination, first_contact).await {
            Err(refusal) => (refusal, true),
            Ok(route) => {
                let outcome = runtime.fetch_file(route, path, if_sha256).await;
                let failed = outcome.is_err();
                let peer = &record.destination_hash;
                if let Err(err) = &outcome {
                    debug!(
                        "Mesh tool fetch from {} failed: {}",
                        short(peer),
                        redact_hashes(&err.log_text())
                    );
                }
                let reason = match outcome {
                    Ok(Fetched::NotShared) => not_shared_reason(
                        runtime.memory(),
                        peer,
                        &record.identity_hash,
                        path,
                        SystemTime::now(),
                    ),
                    _ => NotSharedReason::Unknown,
                };
                let mut result = fetch_result(peer, &who, path, outcome, &reason).await;
                naming.name(&mut result, identity.as_deref(), peer);
                (result, failed)
            }
        };
    // Only a fetch that found no route or failed warns; one that came back has already
    // cleared the row.
    if failed
        && let Some(warning) = reply_code_warning(
            runtime,
            &naming,
            identity.as_deref(),
            &destination,
            reply_code_waiting_tail(),
        )
    {
        result["warning"] = json!(warning);
    }
    Ok(result)
}

pub(super) async fn handle_request_access(slot: &MeshSlot, args: &Value) -> Result<Value> {
    let peer = required_str(args, "peer")?;
    let reason = required_str(args, "reason")?;
    let paths = args
        .get("paths")
        .and_then(Value::as_array)
        .and_then(|paths| {
            paths
                .iter()
                .map(|path| path.as_str().map(|path| path.trim().to_string()))
                .collect::<Option<Vec<String>>>()
        })
        .ok_or_else(|| anyhow!("'paths' must be an array of path strings"))?;
    if canonical_hash(peer).is_none() {
        return Ok(not_a_session_hash("peer", peer, "Nothing was requested."));
    }
    let outcome = slot
        .request_access(peer, &paths, reason, None, SentBy::Model)
        .await;
    if let Err(err) = &outcome {
        debug!(
            "Mesh tool access request to {} failed: {}",
            short(peer),
            redact_hashes(&err.log_text())
        );
    }
    let departed = outcome.as_ref().ok().and_then(|outcome| outcome.departed);
    let lead = outcome.as_ref().err().and_then(access_error_lead);
    let mut result = access_result(outcome);
    let naming = Naming::of(slot);
    let destination = canonical_hash(peer);
    let identity = destination.as_deref().and_then(|destination| {
        slot.get()
            .and_then(|runtime| runtime.identity_at(destination))
    });
    if let Some(destination) = &destination {
        if let Some(lead) = lead {
            let who = naming.local(identity.as_deref(), destination);
            let text = result["message"].as_str().unwrap_or_default();
            let text = session_led(text, &lead, &who, destination)
                .replace("session <who>", &format!("session {destination}"));
            result["message"] = json!(text);
        }
        result["peer"] = json!(destination);
        naming.name(&mut result, identity.as_deref(), destination);
    }
    if let Some(departed) = departed {
        let who = naming.local(identity.as_deref(), destination.as_deref().unwrap_or(peer));
        result["departed"] = departed_result(&who, departed, Held::Message, SystemTime::now());
    }
    Ok(result)
}

/// The session name is the one the status card shares, so `mesh.share_session_name`
/// holds here too; a temp session's name is not one anyone can address it by, so it
/// counts as none. The mesh-off and no-node answers come from `handle_mesh_tool`'s
/// shared refusal.
pub(super) fn handle_whoami(runtime: &MeshRuntime) -> Value {
    let destination = runtime.current_destination_hash();
    let identity = runtime.fingerprint();
    // Peers read the owner's label for this session in place of its name, as the card
    // carries it.
    let session_name = runtime
        .shared_session_label()
        .and_then(|label| display_text(&label, NAME_MAX_CHARS))
        .or_else(|| {
            runtime
                .shared_session_name()
                .filter(|name| name != TEMP_SESSION_NAME)
                .and_then(|name| display_text(&name, NAME_MAX_CHARS))
        });
    let contact = match &session_name {
        Some(name) => {
            format!("Coyote mesh: session {destination} ({name}); message it with mesh__send.")
        }
        None => format!("Coyote mesh: session {destination}; message it with mesh__send."),
    };
    json!({
        "destination": destination,
        "identity": identity,
        "user": short(identity),
        "session": short(&destination),
        "session_name": session_name,
        "display_name": runtime
            .display_name()
            .and_then(|name| display_text(name, DISPLAY_NAME_MAX_CHARS)),
        "mesh": "on",
        "protocol_version": MESH_PROTOCOL_VERSION,
        "envoy_memory": envoy_memory_text(runtime),
        "contact": contact,
    })
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub(super) fn parse_sha256(hex: &str) -> Result<[u8; 32]> {
    decode_hex(hex)
        .and_then(|bytes| <[u8; 32]>::try_from(bytes).ok())
        .ok_or_else(|| anyhow!("'if_sha256' must be 64 hex characters"))
}
