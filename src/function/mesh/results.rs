use super::*;

pub(super) fn unreachable_live(runtime: &MeshRuntime, destination: &str) -> Value {
    let hint = left_mesh_hint(runtime.peer_row(destination).as_ref(), SystemTime::now());
    let naming = Naming::of_runtime(runtime);
    let identity = runtime.identity_at(destination);
    let who = naming.local(identity.as_deref(), destination);
    let head = session_led(
        &unreachable_head(destination),
        &format!("Session {destination}"),
        &who,
        destination,
    );
    let mut result = json!({
        "status": "error",
        "kind": "unknown_destination",
        "message": format!(
            "{head}{hint} A list or fetch runs live or not at all, so nothing was queued; try again in a minute. mesh__peers shows when it was last heard.",
        ),
    });
    naming.name(&mut result, identity.as_deref(), destination);
    result
}

pub(super) fn send_error(err: &SendError) -> Value {
    let mut result = json!({
        "status": "error",
        "kind": err.class(),
        "message": err.to_string(),
    });
    match err {
        SendError::Declined(d) => peer_side_fields(&mut result, d),
        SendError::UnknownThread(_) => {
            result["next_action"] = json!(UNKNOWN_THREAD_NEXT_ACTION);
        }
        SendError::MayHaveArrived { .. } => {
            result["next_action"] = json!(MAY_HAVE_ARRIVED_NEXT_ACTION);
        }
        _ => {}
    }
    result
}

/// Sets `next_action` and then the peer-side remedy on `result`, a failure whose remedy
/// is on the peer's side: it refused, or did not answer.
fn peer_side_fields(result: &mut Value, decline: &PeerDecline) {
    result["next_action"] = json!(decline.next_action());
    result[PEER_SIDE_REMEDY] = json!(decline.to_string());
}

/// What a result calls a session beside its user ID and session address, read once per
/// result. `user` and `session` are bare and only ever local words: `you`, an alias the
/// owner set, one of your own session names, or a short user ID or short address. A name
/// the peer advertised for itself on its card is the peer's free text, so when the person
/// at the keyboard sees it in place of a local word it comes only inside the peer's fence,
/// as `advertised_names`.
pub(super) struct Naming {
    pub(super) owner: Namer,
    pub(super) shown: Namer,
}

impl Naming {
    pub(super) fn of(slot: &MeshSlot) -> Self {
        Self {
            owner: slot.owner_namer(),
            shown: slot.namer(),
        }
    }

    pub(super) fn of_runtime(runtime: &MeshRuntime) -> Self {
        Self {
            owner: runtime.owner_namer(),
            shown: runtime.namer(),
        }
    }

    /// `<user> / <session>` in local words only, for a sentence outside any fence.
    pub(super) fn local(&self, identity: Option<&str>, destination: &str) -> Who {
        self.owner.who(identity, destination)
    }

    /// Sets `user`, `session` and, when the person at the keyboard sees an advertised
    /// name, `advertised_names` on `value`, a JSON object.
    pub(super) fn name(&self, value: &mut Value, identity: Option<&str>, destination: &str) {
        let local = self.local(identity, destination);
        let shown = self.shown.who(identity, destination);
        Self::fill(value, &local, &shown, destination);
    }

    /// `name` for a session whose identity is only `claimed` by its peer-table row,
    /// never proven: no name is lent to it, and it is never one of your own.
    pub(super) fn name_claimed(&self, value: &mut Value, claimed: &str, destination: &str) {
        let who = self.owner.who_claimed(Some(claimed), destination);
        Self::fill(value, &who, &who, destination);
    }

    fn fill(value: &mut Value, local: &Who, shown: &Who, destination: &str) {
        let Some(fields) = value.as_object_mut().filter(|_| !destination.is_empty()) else {
            return;
        };
        let mut advertised = Vec::new();
        if shown.user != local.user {
            advertised.push(format!("{ADVERTISED_USER_LABEL}{}", shown.user));
        }
        if shown.session != local.session {
            advertised.push(format!("{ADVERTISED_SESSION_LABEL}{}", shown.session));
        }
        fields.insert("user".into(), json!(local.user));
        fields.insert("session".into(), json!(local.session));
        if !advertised.is_empty() {
            fields.insert(
                "advertised_names".into(),
                json!(wrap_short(short(destination), &advertised.join("\n"))),
            );
        }
    }
}

/// `text` with its opening `lead`, the words that stand for the session, replaced by the
/// session's local `<user> / <session>` name and its full session address; `text` as it
/// is when it does not open on `lead`.
pub(super) fn session_led(text: &str, lead: &str, who: &Who, destination: &str) -> String {
    match session_tail(text, lead) {
        Some(tail) => format!("{who} (session address {destination}){tail}"),
        None => text.to_string(),
    }
}

/// `send_error` for a failure that names the session it was sent to: a session that is
/// not trusted, cannot be reached, is busy or left with no propagation node to hold the
/// message is named by `<user> / <session>` and its session address rather than by the
/// address or its own names alone, and the result carries the names.
pub(super) fn named_send_error(err: &SendError, naming: &Naming, identity: Option<&str>) -> Value {
    let mut result = send_error(err);
    let Some((destination, lead)) = err.session_lead() else {
        return result;
    };
    let Some(destination) = canonical_hash(destination) else {
        return result;
    };
    let who = naming.local(identity, &destination);
    result["message"] = json!(session_led(&err.to_string(), &lead, &who, &destination));
    naming.name(&mut result, identity, &destination);
    result
}

/// The free text the peer wrote (`session`, `user`, `objective`, `about`, `repo`,
/// `todo.goal`) reaches the model as one fenced `text` block under the peer's short
/// marker, one labelled line per field the card carries, or null when it carries none;
/// the display name, `caps`, the profile names, param names and allowed values in the
/// `work` offer, and the numbers are identifiers and stay bare. A whole short marker
/// fits inside a display name or a `work` name or value, and most of one inside a cap,
/// but a bare identifier is a JSON string value and never opens a line in the serialised
/// result, so it cannot close the fence or open another; the tests pin that with a
/// same-peer marker in each. The two advertised names never get a bare key of their own
/// and read `advertised session:` and `advertised user:` inside the block: `session`
/// and `user` on a row are always your own words.
///
/// The card carries two instants as Unix seconds, when its state began and when it was
/// served; they reach the model as ages against `now_unix`, as `state.since_secs_ago` and
/// `served_secs_ago`, and a peer whose clock runs ahead reads 0 rather than wrapping.
pub(super) fn card_value(card: &StatusCard, destination: &str, now_unix: u64) -> Value {
    let state_name = state_label(card.state.code).unwrap_or("unknown");
    let mut lines = Vec::new();
    if let Some(session) = &card.session {
        lines.push(format!("{ADVERTISED_SESSION_LABEL}{session}"));
    }
    if let Some(person_name) = &card.person_name {
        lines.push(format!("{ADVERTISED_USER_LABEL}{person_name}"));
    }
    if let Some(objective) = &card.objective {
        lines.push(format!("objective: {objective}"));
    }
    if let Some(about) = &card.about {
        lines.push(format!("about: {about}"));
    }
    if let Some(repo) = &card.repo {
        lines.push(match &repo.branch {
            Some(branch) => format!("repo: {} @ {branch}", repo.name),
            None => format!("repo: {}", repo.name),
        });
    }
    if let Some(goal) = card.todo.as_ref().and_then(|todo| todo.goal.as_deref()) {
        lines.push(format!("todo goal: {goal}"));
    }
    let text = if lines.is_empty() {
        Value::Null
    } else {
        Value::String(wrap_short(short(destination), &lines.join("\n")))
    };
    let ago = |at: u64| now_unix.saturating_sub(at);
    json!({
        "display_name": card.display_name,
        "state": {
            "code": card.state.code,
            "name": state_name,
            "since_secs_ago": card.state.since_secs.map(ago),
        },
        "todo": card.todo.as_ref().map(|todo| json!({
            "done": todo.done,
            "total": todo.total,
        })),
        "caps": card.caps,
        "work": card.work.as_ref().map(|work| &work.profiles),
        "age_secs": card.snapshot_age_secs,
        "served_secs_ago": ago(card.served_at_secs),
        "text": text,
    })
}

/// One recipient's row of a broadcast result: a reason that opens on the session is
/// opened on its local `<user> / <session>` name and session address instead, and the
/// row carries the names.
pub(super) fn recipient_row(
    report: &RecipientReport,
    naming: &Naming,
    identity: Option<&str>,
) -> Result<Value> {
    let destination = &report.destination;
    let mut row = serde_json::to_value(report)?;
    if let Some((reason, lead)) = report.outcome.session_lead(destination) {
        let who = naming.local(identity, destination);
        row["reason"] = json!(session_led(reason, &lead, &who, destination));
    }
    naming.name(&mut row, identity, destination);
    Ok(row)
}

/// Everything the peer wrote into a message (`title`, `content`, `fields` and its text
/// and data parts) moves out of its own key into one `text` block fenced under the
/// sender's short marker, the title, the fields and each part headed by what they are;
/// `fields` and `data` are rendered as JSON text, since an object cannot carry a fence,
/// and a part's heading counts its position among all parts, file parts included. The
/// machine fields stay bare, and a `file` part is already path-only and stays as it is.
/// A whole short marker fits inside a bare `message_id`, `thread` or `in_reply_to`, but
/// each is a JSON string value and never opens a line in the serialised result, so it
/// cannot close the fence or open another; the tests pin that with a same-peer marker in
/// each. An empty `content` adds no line, and a message with no title, content, fields
/// or text or data part gets `text: null`, like a card with no free text. The headings
/// inside the fence (`title:`, `part <n> (text):`, `part <n> (data):`, `fields:`) are
/// rendered from the peer's message and are the peer's words too; the bare `parts` array
/// next to the block is the trusted census of what the message carried. An entry your
/// own session filed (`from_self`) is fenced as `your session`, not as a peer.
pub(super) fn fence_message(payload: &mut Value, destination: &str, from_self: bool) {
    let Some(message) = payload.as_object_mut() else {
        return;
    };
    let mut pieces = Vec::new();
    if let Some(title) = message.remove("title").as_ref().and_then(Value::as_str) {
        pieces.push(format!("title: {title}"));
    }
    if let Some(content) = message
        .remove("content")
        .as_ref()
        .and_then(Value::as_str)
        .filter(|content| !content.is_empty())
    {
        pieces.push(content.to_string());
    }
    if let Some(fields) = message.remove("fields").filter(|fields| !fields.is_null()) {
        pieces.push(format!("fields:\n{}", pretty_json(&fields)));
    }
    if let Some(parts) = message.get_mut("parts").and_then(Value::as_array_mut) {
        for (index, part) in parts.iter_mut().enumerate() {
            let Some(part) = part.as_object_mut() else {
                continue;
            };
            let position = index + 1;
            match part.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(text) = part.remove("text").as_ref().and_then(Value::as_str) {
                        pieces.push(format!("part {position} (text):\n{text}"));
                    }
                }
                Some("data") => {
                    if let Some(data) = part.remove("data") {
                        pieces.push(format!("part {position} (data):\n{}", pretty_json(&data)));
                    }
                }
                _ => {}
            }
        }
    }
    let text = if pieces.is_empty() {
        Value::Null
    } else if from_self {
        Value::String(wrap_own(&pieces.join("\n")))
    } else {
        Value::String(wrap_short(short(destination), &pieces.join("\n")))
    };
    message.insert("text".into(), text);
}

fn pretty_json(value: &Value) -> String {
    serde_json::to_string_pretty(value).unwrap_or_default()
}

/// The words an access failure opens on that stand for the session it was sent to, for
/// the failures that name one.
pub(super) fn access_error_lead(err: &AccessError) -> Option<String> {
    err.session_lead()
}

/// What a propagation node holds for a session that had gone: a reply, which only the
/// session that asked takes, or anything else, which any of the user's sessions takes.
#[derive(Clone, Copy)]
pub(super) enum Held {
    Message,
    Reply,
}

/// The `departed` object of a result whose message or request a propagation node holds
/// because the session had gone: its state, how long ago it left when it said so, and
/// the sentence for the person at the keyboard, the REPL's held line naming the session
/// by `who`, its local `<user> / <session>`, and its sessions by the user.
pub(super) fn departed_result(
    who: &Who,
    departed: Departure,
    held: Held,
    now: SystemTime,
) -> Value {
    let status = departed.status(now);
    let message = match held {
        Held::Reply => format!("{who}{status}{HELD_REPLY_FOR_DEPARTED}"),
        Held::Message if who.user == YOU => {
            format!("{who}{status}{HELD_FOR_DEPARTED}your sessions when one syncs")
        }
        Held::Message => format!(
            "{who}{status}{HELD_FOR_DEPARTED}{}{HELD_FOR_DEPARTED_END}",
            who.user
        ),
    };
    let mut result = json!({
        "state": departed.state(),
        "message": message,
    });
    let secs_ago = |at: SystemTime| json!(now.duration_since(at).unwrap_or_default().as_secs());
    match departed {
        Departure::Left(at) => result["left_secs_ago"] = secs_ago(at),
        Departure::NoRoute { last_seen } => result["last_seen_secs_ago"] = secs_ago(last_seen),
    }
    result
}

/// The exact call that asks for `path`, with the destination and path filled in, so
/// the model copies it rather than paraphrasing a request to that session's envoy.
pub(super) fn request_access_call(peer: &str, path: &str) -> String {
    format!(
        "mesh__request_access {{\"peer\": \"{peer}\", \"paths\": [{}], \"reason\": \"<why you need it>\"}}",
        Value::from(path),
    )
}

/// The `entries` array is returned unfenced, unlike fetched `text` or inbox `content`:
/// it is structured data, and every `path` in it has already passed the wire-path
/// grammar (`SharesPage::entry` drops any that did not), which admits no line
/// terminators, control or invisible characters, so a prose fence around the array
/// would guard nothing. `LISTED_PATHS_ARE_DATA` in `note` is the control that applies:
/// the paths are peer-chosen names, not instructions.
pub(super) fn list_result(
    peer: &str,
    prefix: Option<&str>,
    outcome: Result<SharesPage, FileShareError>,
) -> Value {
    let page = match outcome {
        Ok(page) => page,
        Err(err) => return fetch_error(&err, FetchVerb::List),
    };
    let entries: Vec<Value> = page
        .entries
        .iter()
        .map(|entry| {
            json!({
                "path": entry.path,
                "size": entry.size,
                "sha256": hex_lower(&entry.sha256),
                "mtime": entry.mtime,
            })
        })
        .collect();
    let mut result = json!({
        "status": "listed",
        "peer": peer,
        "count": entries.len(),
        "entries": entries,
        "note": LISTED_PATHS_ARE_DATA,
    });
    if let Some(prefix) = prefix {
        result["prefix"] = json!(prefix);
    }
    match page.next {
        Some(next) if is_cursor_shaped(&next) => {
            result["next_action"] = json!(format!("{LIST_PEER_CALL_LEAD}{peer} --cursor {next}"));
            result["next"] = json!(next);
            if page.entries.is_empty() {
                result["message"] =
                    json!("Nothing readable on this page; continue with `next_action`.");
            }
        }
        Some(_) => result["message"] = json!(CURSOR_WITHHELD),
        None if page.entries.is_empty() => {
            result["message"] = json!(
                "That session shares nothing with you here. A path you need and it does not offer is asked for with mesh__request_access; its user decides."
            );
        }
        None => {}
    }
    result
}

/// The `not_shared` result for a spent attachment, marked as answered from this node's
/// claims so the model can tell it from the peer's own answer.
pub(super) async fn spent_attachment_result(
    peer: &str,
    who: &str,
    path: &str,
    spent: &NotSharedReason,
) -> Value {
    let mut result = fetch_result(peer, who, path, Ok(Fetched::NotShared), spent).await;
    let present = result[ALREADY_STAGED_PRESENT_KEY] == true;
    result["message"] = json!(spent_attachment_tool_message(who, path, present));
    result["next_action"] = json!(format!("{LIST_PEER_CALL_LEAD}{peer}"));
    result["answered_from"] = json!(ANSWERED_FROM_LOCAL_CLAIMS);
    result
}

pub(crate) const LIST_PEER_CALL_LEAD: &str = "mesh__list --peer ";
pub(crate) const ANSWERED_FROM_LOCAL_CLAIMS: &str = "local_claims";

/// The fetch as the model reads it. A staged file is named by its path and hash and,
/// when small and valid UTF-8, carried inline as fenced text; the bytes themselves
/// never leave the staged file. Every other answer is the peer's, typed; a `not_shared`
/// one also says what this node remembers that may explain it, naming the session by
/// `who`, its local `<user> / <session>`.
pub(super) async fn fetch_result(
    peer: &str,
    who: &str,
    path: &str,
    outcome: Result<Fetched, FileShareError>,
    not_shared: &NotSharedReason,
) -> Value {
    match outcome {
        Ok(Fetched::Staged {
            path: staged,
            size,
            sha256,
        }) => {
            let mut result = json!({
                "status": "staged",
                "peer": peer,
                "path": path,
                "staged_path": staged,
                "size": size,
                "sha256": hex_lower(&sha256),
                "note": FETCHED_CONTENT_IS_DATA,
            });
            if let Some(text) = inline_text(&staged, size).await {
                result["text"] = json!(wrap(&format!("session {peer}"), &text));
            }
            result
        }
        Ok(Fetched::NotModified { sha256 }) => json!({
            "status": "not_modified",
            "peer": peer,
            "path": path,
            "sha256": hex_lower(&sha256),
            "message": "That session's copy still has the hash you hold; nothing was fetched.",
        }),
        Ok(Fetched::NotShared) => {
            let mut message = not_shared_tool_message(who, path, not_shared);
            let mut result = json!({
                "status": "not_shared",
                "peer": peer,
                "path": path,
                "reason": not_shared_reason_kind(not_shared),
                "next_action": request_access_call(peer, path),
            });
            match not_shared {
                NotSharedReason::AlreadyFetched { message_id, staged } => {
                    let present = staged.is_file();
                    result[ALREADY_STAGED_AT_KEY] = json!(staged);
                    result[ALREADY_STAGED_PRESENT_KEY] = json!(present);
                    result[MESSAGE_ID_KEY] = json!(message_id);
                    if !present {
                        message.push_str(GONE_COPY_TAIL);
                    }
                }
                NotSharedReason::GrantExpired { expires } => {
                    result[EXPIRED_AT_KEY] = json!(rfc3339_utc(*expires));
                }
                NotSharedReason::PeerWithoutFetch | NotSharedReason::Unknown => {}
            }
            result["message"] = json!(message);
            result
        }
        Ok(Fetched::InvalidPath { rule }) => json!({
            "status": "invalid_path",
            "peer": peer,
            "path": path,
            "rule": rule,
            "message": format!("The path is not one the mesh carries (rule `{rule}`); pass the path exactly as mesh__list showed it."),
        }),
        Ok(Fetched::TooLarge { limit }) => json!({
            "status": "too_large",
            "peer": peer,
            "path": path,
            "limit": limit,
            "message": format!("That session serves files of at most {limit} bytes and this one is larger. Ask its user for a smaller copy, or for the file another way."),
        }),
        Err(err) => fetch_error(&err, FetchVerb::Fetch),
    }
}

pub(crate) const ALREADY_STAGED_AT_KEY: &str = "already_staged_at";
pub(crate) const ALREADY_STAGED_PRESENT_KEY: &str = "already_staged_present";
pub(crate) const MESSAGE_ID_KEY: &str = "message_id";
pub(crate) const EXPIRED_AT_KEY: &str = "expired_at";

/// The read is bounded on its own: `size` is the peer's claim.
async fn inline_text(staged: &Path, size: u64) -> Option<String> {
    if size > FETCH_INLINE_TEXT_MAX_BYTES {
        return None;
    }
    let bytes = match read_bounded(staged).await {
        Ok(bytes) => bytes,
        Err(err) => {
            debug!(
                "Mesh fetch staged a file whose text could not be read back: {}",
                redact_hashes(&err.to_string())
            );
            return None;
        }
    };
    if bytes.len() as u64 > FETCH_INLINE_TEXT_MAX_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

async fn read_bounded(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(FETCH_INLINE_TEXT_MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

/// The `reason` word of a `not_shared` result. `PeerWithoutFetch` is never read from a
/// `not_shared` answer, so it has no word of its own.
pub(super) fn not_shared_reason_kind(reason: &NotSharedReason) -> &'static str {
    match reason {
        NotSharedReason::AlreadyFetched { .. } => NOT_SHARED_ALREADY_FETCHED,
        NotSharedReason::GrantExpired { .. } => NOT_SHARED_GRANT_EXPIRED,
        NotSharedReason::PeerWithoutFetch | NotSharedReason::Unknown => NOT_SHARED_UNKNOWN,
    }
}

pub(crate) const NOT_SHARED_ALREADY_FETCHED: &str = "already_fetched";
pub(crate) const NOT_SHARED_GRANT_EXPIRED: &str = "grant_expired";
pub(crate) const NOT_SHARED_UNKNOWN: &str = "unknown";

fn fetch_error_kind(err: &FileShareError) -> &'static str {
    match err {
        FileShareError::Transport(_) => "transport",
        FileShareError::Declined(d) => match d.kind() {
            DeclineKind::Refused => "refused",
            DeclineKind::Silent => "no_answer",
        },
        FileShareError::NotServed => "not_served",
        FileShareError::Malformed(_) => "malformed",
        FileShareError::Oversize { .. } => "oversize",
        FileShareError::Corrupt => "corrupt",
        FileShareError::UnknownStatus => "unknown_status",
        FileShareError::Stage(_) => "stage",
    }
}

/// Which tool asked over the fetch channel, for the sentence `fetch_error` builds around
/// a reply this Coyote could not read.
#[derive(Clone, Copy)]
pub(super) enum FetchVerb {
    Fetch,
    List,
}

pub(super) fn fetch_error(err: &FileShareError, verb: FetchVerb) -> Value {
    let message = match err {
        FileShareError::NotServed => format!(
            "{err}; it may run an older Coyote or have sharing off. Nothing can be listed or fetched from it until it does; mesh__request_access asks its human, who may also need to turn sharing on."
        ),
        // A reply this Coyote could not read is a fragment that names the fault and
        // nothing else; the other errors already carry a whole sentence of their own.
        FileShareError::Malformed(_)
        | FileShareError::Oversize { .. }
        | FileShareError::Corrupt
        | FileShareError::UnknownStatus => {
            let (did_not, tool) = match verb {
                FetchVerb::Fetch => ("deliver the file", "mesh__fetch"),
                FetchVerb::List => ("list its shares", "mesh__list"),
            };
            format!(
                "That session did not {did_not}: {err}. Call {tool} again; if it repeats, that session may run a different Coyote."
            )
        }
        _ => err.to_string(),
    };
    let mut result = json!({
        "status": "error",
        "kind": fetch_error_kind(err),
        "message": message,
    });
    if let FileShareError::Declined(d) = err {
        peer_side_fields(&mut result, d);
    }
    result
}

pub(super) fn access_error_kind(err: &AccessError) -> &'static str {
    match err {
        AccessError::NotRunning => "not_running",
        AccessError::Untrusted => "not_trusted",
        AccessError::UnknownDestination { .. } | AccessError::Unheard { .. } => {
            "unknown_destination"
        }
        AccessError::Invalid(_) => "invalid",
        AccessError::NotFiled(_) => "not_filed",
        AccessError::Refused(_) | AccessError::Throttled { .. } => "refused",
        AccessError::Declined(d) => match d.kind() {
            DeclineKind::Refused => "refused",
            DeclineKind::Silent => "no_answer",
        },
        AccessError::NotServed(_) => "not_served",
        AccessError::UnknownStatus => "unknown_status",
        AccessError::Malformed(_) => "malformed",
        AccessError::Direct(_) => "direct",
        AccessError::IncompatibleVersion { .. } => "incompatible_version",
        AccessError::NoPropagationNode => "no_propagation_node",
        AccessError::Propagation(_) => "propagation",
        AccessError::OwnSession { .. } => "own_session",
    }
}

pub(super) fn access_result(outcome: Result<AccessRequestOutcome, AccessError>) -> Value {
    let outcome = match outcome {
        Ok(outcome) => outcome,
        Err(err) => {
            let mut result = json!({
                "status": "error",
                "kind": access_error_kind(&err),
                "message": err.to_string(),
            });
            if let AccessError::Declined(d) = &err {
                peer_side_fields(&mut result, d);
            }
            return result;
        }
    };
    let mut result = json!({
        "status": outcome.status.status(),
        "id": outcome.id,
        "via": outcome.via,
    });
    match outcome.status {
        AccessOutcome::Pending => {
            result["next_action"] = json!(collect_next_action(&outcome.id));
            result["message"] = json!(format!(
                "That session's user has not decided yet. The decision arrives as a system_notifications entry; collect it with mesh__collect --id {}.",
                outcome.id
            ));
        }
        AccessOutcome::Granted { expires } => {
            result["expires"] = json!(expires);
            if let Some(expires_at) = grant_expires_at(expires) {
                result["expires_at"] = json!(rfc3339_utc(expires_at));
            }
            result["message"] = json!(
                "Granted: fetch the paths now with mesh__fetch. The grant lends each path one read until `expires`."
            );
        }
        AccessOutcome::Refused(refusal) => {
            result["reason"] = json!(refusal.wire_name());
            result["message"] = json!(match refusal {
                AccessRefusal::Duplicate =>
                    "That session already holds an identical request of yours; wait for its decision rather than asking again.",
                AccessRefusal::TooManyPending =>
                    "That session holds as many open requests of yours as it allows; wait for a decision on them before asking again.",
            });
        }
    }
    result
}
