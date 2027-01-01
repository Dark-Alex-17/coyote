//! The mesh's two outputs. Most of this module builds the human-facing lines for the
//! terminal, the channel peers reach the person at the keyboard through; none of those
//! lines is ever sent to the model. The constructors at the end build the mesh entries
//! of the model-bound `system_notifications` channel; the queue that holds them until a
//! tool result carries them is `crate::supervisor::notification`.

use crate::config::{CommandPrefix, LivePrefix};
use crate::mesh::{
    AlreadyClosed, display_chars,
    limits::RefusalReason,
    message::{Disposition, PeerKind, PeerMessage},
    pending::Answered,
    work::fields::{AcceptedFields, FailureReason, ProgressFields, SessionFlag},
};
use crate::supervisor::notification::{Channel, SystemNotification};
use crate::utils::{pretty_error, pretty_error_with};

use std::borrow::Cow;
use std::fmt;
use std::io::Write;

/// Peer-supplied text reaches the terminal through this path, so both dimensions of a
/// notification are bounded: characters per line and lines per notification.
pub(crate) const NOTIFICATION_LINE_MAX_CHARS: usize = 512;
pub(crate) const NOTIFICATION_MAX_LINES: usize = 16;

/// Ordered only so a `Source` can key the idle coalescer's repeat map.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Source {
    /// Node lifecycle: the mesh coming up, going down, or losing its relay.
    Mesh,
    /// Knock requests from peers asking to be trusted.
    Knock,
    /// Messages a trusted peer addressed to this node.
    Message,
    /// Replies to questions this node asked, matched to an open correlation.
    Reply,
    /// Propagation fetch and post activity against a propagation node.
    Propagation,
    /// Access requests from trusted peers asking to read paths this node does not share.
    Access,
    /// Advice on reaching peers through a relay when the node's own network carries none,
    /// and the lines for losing the local rnsd and having it back.
    Relay,
    /// Tasks this node sent to worker peers, and tasks it runs for requesting peers.
    Work,
}

impl Source {
    pub(crate) const ALL: [Source; 8] = [
        Source::Mesh,
        Source::Knock,
        Source::Message,
        Source::Reply,
        Source::Propagation,
        Source::Access,
        Source::Relay,
        Source::Work,
    ];

    pub(crate) fn prefix(self) -> &'static str {
        match self {
            Source::Mesh => "[mesh]",
            Source::Knock => "[mesh:request]",
            Source::Message => "[mesh:message]",
            Source::Reply => "[mesh:reply]",
            Source::Propagation => "[mesh:propagation]",
            Source::Access => "[mesh:access]",
            Source::Relay => "[mesh:relay]",
            Source::Work => "[mesh:work]",
        }
    }
}

/// One run of a notification line. A sink spells the command hints of `Frame` text, the
/// words this node writes, in the live prefix, and prints `Peer` text as it is: what a
/// peer wrote, a path it named, or words quoted back to the person. A peer's `.vault` or
/// `.mesh access trust x` therefore reads as it was written even on a line that carries a
/// hint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum NoticeSpan {
    Frame(String),
    Peer(String),
}

impl NoticeSpan {
    fn text(&self) -> &str {
        match self {
            Self::Frame(text) | Self::Peer(text) => text,
        }
    }

    fn with_text(&self, text: String) -> Self {
        match self {
            Self::Frame(_) => Self::Frame(text),
            Self::Peer(_) => Self::Peer(text),
        }
    }

    fn render_span(&self, prefix: CommandPrefix) -> Cow<'_, str> {
        match self {
            Self::Frame(text) => prefix.render_hints(text),
            Self::Peer(text) => Cow::Borrowed(text),
        }
    }
}

/// A notification's text as runs of frame and peer text, in order. A `\n` inside any run
/// ends the line, so one run may span lines. A text whose peer words were cut for the
/// line may also carry `full`, the same text with those words whole, for a sink that
/// shows the notification in full; every run added after `with_full` goes to both.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct NoticeText {
    spans: Vec<NoticeSpan>,
    full: Option<Vec<NoticeSpan>>,
}

impl NoticeText {
    fn push(mut self, span: NoticeSpan) -> Self {
        if let Some(full) = &mut self.full {
            full.push(span.clone());
        }
        self.spans.push(span);
        self
    }

    pub(crate) fn frame(self, text: impl Into<String>) -> Self {
        self.push(NoticeSpan::Frame(text.into()))
    }

    pub(crate) fn peer(self, text: impl Into<String>) -> Self {
        self.push(NoticeSpan::Peer(text.into()))
    }

    pub(crate) fn then(mut self, rest: NoticeText) -> Self {
        if self.full.is_some() || rest.full.is_some() {
            let mut full = self.full.take().unwrap_or_else(|| self.spans.clone());
            full.extend(rest.full_spans().iter().cloned());
            self.full = Some(full);
        }
        self.spans.extend(rest.spans);
        self
    }

    /// `full` as the whole form of this text, for a text whose peer words were cut.
    pub(crate) fn with_full(mut self, full: NoticeText) -> Self {
        self.full = Some(full.full.unwrap_or(full.spans));
        self
    }

    fn full_spans(&self) -> &[NoticeSpan] {
        self.full.as_deref().unwrap_or(&self.spans)
    }

    /// `template` with each `{name}` in it filled, from `frames` as this node's own text
    /// or from `quoted` as a peer run kept verbatim, so a sentence stays one literal
    /// while the values a peer chose are quoted. A name in neither stays as written.
    pub(crate) fn from_template(
        template: &str,
        frames: &[(&str, &str)],
        quoted: &[(&str, &str)],
    ) -> Self {
        let mut text = Self::default();
        let mut frame = String::new();
        let mut rest = template;
        while let Some((open, close)) = rest
            .find('{')
            .and_then(|open| Some((open, open + rest[open..].find('}')?)))
        {
            let name = &rest[open + 1..close];
            frame.push_str(&rest[..open]);
            if let Some((_, value)) = quoted.iter().find(|(key, _)| *key == name) {
                text = text.frame(std::mem::take(&mut frame)).peer(*value);
            } else if let Some((_, value)) = frames.iter().find(|(key, _)| *key == name) {
                frame.push_str(value);
            } else {
                frame.push_str(&rest[open..=close]);
            }
            rest = &rest[close + 1..];
        }
        frame.push_str(rest);
        text.frame(frame)
    }

    /// The text with every run joined, as the terminal shows it under the dot prefix.
    pub(crate) fn plain(&self) -> String {
        self.spans.iter().map(NoticeSpan::text).collect()
    }

    /// The text with only its frame runs spelled in `prefix`.
    pub(crate) fn render(&self, prefix: CommandPrefix) -> String {
        self.spans
            .iter()
            .map(|span| span.render_span(prefix))
            .collect()
    }
}

fn split_lines(spans: &[NoticeSpan]) -> Vec<Vec<NoticeSpan>> {
    let mut lines = vec![Vec::new()];
    for span in spans {
        for (index, piece) in span.text().split('\n').enumerate() {
            if index > 0 {
                lines.push(Vec::new());
            }
            if !piece.is_empty()
                && let Some(line) = lines.last_mut()
            {
                line.push(span.with_text(piece.to_string()));
            }
        }
    }
    lines
}

impl From<String> for NoticeText {
    fn from(text: String) -> Self {
        Self::default().frame(text)
    }
}

#[cfg(test)]
mod template_tests {
    use super::*;

    #[test]
    fn a_template_quotes_its_peer_values_and_spells_its_own_hints() {
        let text = NoticeText::from_template(
            "`{id}` from {peer}; run .mesh files grant {id} or {missing}",
            &[("peer", "abcd1234")],
            &[("id", ".vault")],
        );
        assert_eq!(
            text.render(CommandPrefix::Dot),
            "`.vault` from abcd1234; run .mesh files grant .vault or {missing}"
        );
        assert_eq!(
            text.render(CommandPrefix::Slash),
            "`.vault` from abcd1234; run /mesh files grant .vault or {missing}"
        );
    }
}

impl From<&str> for NoticeText {
    fn from(text: &str) -> Self {
        Self::default().frame(text)
    }
}

impl fmt::Display for NoticeText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.plain())
    }
}

/// One line's runs cleaned as `display_text` cleans a line: each run's escapes and
/// invisible characters gone, then the line trimmed and cut to `max_chars` as a whole.
/// Neighbouring runs of one kind are joined. A line that cleans to nothing is `None`.
fn clean_line(spans: &[NoticeSpan], max_chars: usize) -> Option<Vec<NoticeSpan>> {
    let cleaned: Vec<NoticeSpan> = spans
        .iter()
        .map(|span| span.with_text(display_chars(span.text())))
        .collect();
    let joined: String = cleaned.iter().map(NoticeSpan::text).collect();
    let start = joined.len() - joined.trim_start().len();
    let body = joined[start..].trim_end();
    if body.is_empty() {
        return None;
    }
    let capped = match body.char_indices().nth(max_chars) {
        Some((cut, _)) => &body[..cut],
        None => body,
    };
    let end = start + capped.trim_end().len();
    let mut kept: Vec<NoticeSpan> = Vec::new();
    let mut at = 0;
    for span in &cleaned {
        let (from, to) = (at.max(start), (at + span.text().len()).min(end));
        at += span.text().len();
        if from >= to {
            continue;
        }
        let piece = &joined[from..to];
        match (kept.last_mut(), span) {
            (Some(NoticeSpan::Frame(text)), NoticeSpan::Frame(_))
            | (Some(NoticeSpan::Peer(text)), NoticeSpan::Peer(_)) => text.push_str(piece),
            _ => kept.push(span.with_text(piece.to_string())),
        }
    }
    Some(kept)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Notification {
    pub(crate) source: Source,
    pub(crate) text: NoticeText,
    /// The envoy put a peer's question to the human, who is asked to answer it.
    pub(crate) escalation: bool,
    /// Repeats what another notification already put to the user: a terminal prints it,
    /// but a sink that files notices logs it without filing it twice. An escalation is
    /// never only logged, so `escalation` overrides this.
    pub(crate) log_only: bool,
    /// The command that acts on the notification, for a sink that offers it
    /// apart from the text.
    pub(crate) next_step: Option<NoticeText>,
}

impl Notification {
    pub(crate) fn new(source: Source, text: impl Into<NoticeText>) -> Self {
        Self {
            source,
            text: text.into(),
            escalation: false,
            log_only: false,
            next_step: None,
        }
    }

    pub(crate) fn escalated(mut self) -> Self {
        self.escalation = true;
        self
    }

    pub(crate) fn log_only(mut self) -> Self {
        self.log_only = true;
        self
    }

    /// The command must be built from characters that are safe on a command
    /// line: it is rendered again with the active command prefix when the
    /// user takes it, so a peer's text goes in only once it is checked.
    pub(crate) fn with_next_step(mut self, command: NoticeText) -> Self {
        self.next_step = Some(command);
        self
    }

    /// The lines as the terminal may show them: one per input line, each prefixed with the
    /// source, escape sequences stripped, invisible characters dropped, cut to
    /// `NOTIFICATION_LINE_MAX_CHARS`, blank lines gone. Past `NOTIFICATION_MAX_LINES` the
    /// rest collapses into a count. Text that renders to nothing still yields the bare
    /// prefix so the event is never silent.
    #[cfg(test)]
    pub(crate) fn render_lines(&self) -> Vec<String> {
        self.render_spans(
            &self.text.spans,
            NOTIFICATION_LINE_MAX_CHARS,
            NOTIFICATION_MAX_LINES,
        )
        .iter()
        .map(|line| joined(line))
        .collect()
    }

    fn render_spans(
        &self,
        spans: &[NoticeSpan],
        max_chars: usize,
        max_lines: usize,
    ) -> Vec<Vec<NoticeSpan>> {
        let prefix = self.source.prefix();
        // Split before sanitising: `sanitize_display_text` maps `\n` to a space.
        let mut lines: Vec<Vec<NoticeSpan>> = split_lines(spans)
            .iter()
            .filter_map(|spans| clean_line(spans, max_chars))
            .map(|spans| {
                let mut line = vec![NoticeSpan::Frame(format!("{prefix} "))];
                line.extend(spans);
                line
            })
            .collect();
        if lines.is_empty() {
            return vec![vec![NoticeSpan::Frame(prefix.to_string())]];
        }
        if lines.len() > max_lines {
            let more = lines.len() - max_lines;
            lines.truncate(max_lines);
            lines.push(vec![NoticeSpan::Frame(format!(
                "{prefix} (+{more} more lines)"
            ))]);
        }
        lines
    }

    pub(crate) fn render(self) -> RenderedNotification {
        RenderedNotification {
            source: self.source,
            lines: self.render_spans(
                &self.text.spans,
                NOTIFICATION_LINE_MAX_CHARS,
                NOTIFICATION_MAX_LINES,
            ),
            full_lines: self.render_spans(self.text.full_spans(), usize::MAX, usize::MAX),
            escalation: self.escalation,
            log_only: self.log_only,
            next_step: self
                .next_step
                .and_then(|command| clean_line(&command.spans, NOTIFICATION_LINE_MAX_CHARS)),
        }
    }
}

#[cfg(test)]
fn joined(line: &[NoticeSpan]) -> String {
    line.iter().map(NoticeSpan::text).collect()
}

/// A notification after sanitising: prefixed, escape-free lines, capped and in full.
/// Fields are private and `Notification::render` is the only constructor, so a sink can
/// trust every line it receives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RenderedNotification {
    source: Source,
    lines: Vec<Vec<NoticeSpan>>,
    /// The lines cleaned as `lines` are but neither cut nor counted, for a sink
    /// that keeps the whole text to show on request, built from the text's full
    /// form when it has one.
    full_lines: Vec<Vec<NoticeSpan>>,
    escalation: bool,
    log_only: bool,
    next_step: Option<Vec<NoticeSpan>>,
}

impl RenderedNotification {
    pub(crate) fn source(&self) -> Source {
        self.source
    }

    pub(crate) fn is_escalation(&self) -> bool {
        self.escalation
    }

    /// False for an escalation even when marked log-only: the question must reach the user.
    pub(crate) fn is_log_only(&self) -> bool {
        self.log_only && !self.escalation
    }

    /// The command, cleaned as a line is, with its frame runs spelled in
    /// `prefix`.
    pub(crate) fn next_step(&self, prefix: CommandPrefix) -> Option<String> {
        self.next_step
            .as_ref()
            .map(|spans| spans.iter().map(|span| span.render_span(prefix)).collect())
    }

    /// The peer run the first line opens with, right after the source prefix: who
    /// the notification is from, on the lines that name them first.
    pub(crate) fn leading_peer(&self) -> Option<&str> {
        match self.lines.first()?.get(1)? {
            NoticeSpan::Peer(text) => Some(text),
            NoticeSpan::Frame(_) => None,
        }
    }

    #[cfg(test)]
    pub(crate) fn lines(&self) -> Vec<String> {
        self.lines.iter().map(|line| joined(line)).collect()
    }

    /// The lines with the command hints of their frame runs spelled in `prefix` and their
    /// peer runs as they are. Every sink that prints a notification goes through this.
    pub(crate) fn render_notification_lines(&self, prefix: CommandPrefix) -> Vec<String> {
        spelled(&self.lines, prefix)
    }

    /// `render_notification_lines` without the caps on line length and count.
    pub(crate) fn render_full_lines(&self, prefix: CommandPrefix) -> Vec<String> {
        spelled(&self.full_lines, prefix)
    }
}

fn spelled(lines: &[Vec<NoticeSpan>], prefix: CommandPrefix) -> Vec<String> {
    lines
        .iter()
        .map(|line| line.iter().map(|span| span.render_span(prefix)).collect())
        .collect()
}

/// Each line ended by `\n`. A write error loses the line rather than failing the caller:
/// the writer is a stderr whose reader may have gone away.
pub(crate) fn write_lines(lines: &[String], out: &mut impl Write) {
    for line in lines {
        let _ = writeln!(out, "{line}");
    }
}

/// Where rendered lines go. Implementations must not block: `notify` is called from the
/// node's async tasks and from request handlers. Peer text is untrusted, so
/// `MeshSlot::notify` renders it before a sink is involved; a sink never sees the raw
/// text.
pub(crate) trait NotificationSink: Send + Sync {
    fn notify(&self, rendered: RenderedNotification);
}

/// The sink a slot holds while no front end has installed one, so headless modes still
/// see the lines. It reads the prefix at every write, so a clone of the session's
/// `LivePrefix` keeps its hints in step with a prefix changed later.
pub(crate) struct StderrNotifier {
    prefix: LivePrefix,
}

impl StderrNotifier {
    pub(crate) fn new(prefix: LivePrefix) -> Self {
        Self { prefix }
    }

    pub(crate) fn prefix(&self) -> &LivePrefix {
        &self.prefix
    }
}

impl NotificationSink for StderrNotifier {
    fn notify(&self, rendered: RenderedNotification) {
        let lines = rendered.render_notification_lines(self.prefix.load());
        write_lines(&lines, &mut std::io::stderr().lock());
    }
}

pub(crate) fn mesh_notification(
    event: &'static str,
    id: &str,
    tool_or_agent: &str,
    success: bool,
    next_action: String,
) -> SystemNotification {
    SystemNotification::task(
        event,
        id,
        tool_or_agent,
        success,
        next_action,
        Channel::Mesh,
    )
}

/// Mesh events a queue holds before the oldest are dropped. Supervisor events are not
/// capped here: each one is backed by a registered handle, which bounds them already.
pub(crate) const MESH_NOTIFICATION_QUEUE_CAPACITY: usize = 64;
/// Event name of the one-line summary that stands in for mesh events dropped on the
/// way to the model, whichever bound dropped them.
pub(crate) const MESH_EVENTS_DROPPED_EVENT: &str = "mesh_events_dropped";

/// The summary that stands in for `dropped` mesh events. It reports a loss the model
/// cannot act on, so its status is informational rather than a failure. `reporter` names
/// the bound that dropped them; `where_lost` completes "N older mesh events were dropped".
pub(crate) fn mesh_events_dropped(
    dropped: usize,
    reporter: &str,
    where_lost: &str,
) -> SystemNotification {
    let text = if dropped == 1 {
        format!("1 older mesh event was dropped {where_lost}")
    } else {
        format!("{dropped} older mesh events were dropped {where_lost}")
    };
    mesh_notification(MESH_EVENTS_DROPPED_EVENT, "mesh", reporter, true, text)
}

fn session_and_queue(session: SessionFlag, queue_position: Option<u64>) -> String {
    let mut text = format!(" ({} session)", session.as_str());
    if let Some(position) = queue_position {
        text.push_str(&format!(", queued at position {position}"));
    }
    text
}

/// A worker peer took a task this node sent it.
pub(crate) fn work_requester_accepted(
    peer: &str,
    task_id: &str,
    session: SessionFlag,
    queue_position: Option<u64>,
) -> Notification {
    let text = NoticeText::default()
        .peer(peer)
        .frame(" accepted task ")
        .peer(task_id)
        .frame(session_and_queue(session, queue_position));
    Notification::new(Source::Work, text)
}

pub(crate) fn work_requester_progress(
    peer: &str,
    task_id: &str,
    percent: Option<u8>,
) -> Notification {
    let mut text = NoticeText::default()
        .peer(peer)
        .frame(" is running task ")
        .peer(task_id);
    if let Some(percent) = percent {
        text = text.frame(format!(": {percent}% done"));
    }
    Notification::new(Source::Work, text)
}

pub(crate) fn work_requester_answered(peer: &str, task_id: &str) -> Notification {
    let text = NoticeText::default()
        .peer(peer)
        .frame(" answered task ")
        .peer(task_id);
    Notification::new(Source::Work, text)
}

pub(crate) fn work_requester_failed(
    peer: &str,
    task_id: &str,
    reason: FailureReason,
) -> Notification {
    let text = NoticeText::default()
        .peer(peer)
        .frame(" reports task ")
        .peer(task_id)
        .frame(format!(" failed: {}", reason.as_str()));
    Notification::new(Source::Work, text)
}

/// The reason is the worker's wire spelling, which may name a refusal this node does not
/// know, so it prints as the peer sent it.
pub(crate) fn work_requester_refused(peer: &str, task_id: &str, reason: &str) -> Notification {
    let text = NoticeText::default()
        .peer(peer)
        .frame(" refused task ")
        .peer(task_id)
        .frame(": ")
        .peer(reason);
    Notification::new(Source::Work, text)
}

/// The work notice for `message` when it is the worker's accepted reply, result or
/// progress notice for a task this node sent, with `answered` as `Correlations::answer`
/// decided it and the worker named `worker`. Progress is a plain message naming a task
/// still running, from the identity the task went to: the caller says whether it is one
/// with `awaits_progress`. It leaves the task as it is. An escalated reply to a task is
/// not work and keeps its reply line.
pub(crate) fn work_notice_of(
    worker: &str,
    message: &PeerMessage,
    answered: Option<Answered>,
    awaits_progress: bool,
) -> Option<Notification> {
    let task_id = message.in_reply_to.as_deref()?;
    let fields = message.fields.as_ref().unwrap_or(&serde_json::Value::Null);
    match answered {
        Some(Answered::Accepted) => {
            let accepted = AcceptedFields::read(fields);
            Some(work_requester_accepted(
                worker,
                task_id,
                accepted.session,
                accepted.queue_position,
            ))
        }
        Some(Answered::TaskResult) => Some(match message.disposition() {
            Disposition::Failed => {
                work_requester_failed(worker, task_id, FailureReason::read(fields))
            }
            disposition @ (Disposition::Refused | Disposition::BudgetExhausted) => {
                let reason = fields
                    .get("refusal")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or(disposition.wire_name());
                work_requester_refused(worker, task_id, reason)
            }
            _ => work_requester_answered(worker, task_id),
        }),
        Some(_) => None,
        None => (message.kind == PeerKind::Message && awaits_progress).then(|| {
            work_requester_progress(worker, task_id, ProgressFields::read(fields).percent)
        }),
    }
}

/// A requesting peer sent this node a task, before it is accepted or refused.
pub(crate) fn work_worker_arrived(peer: &str, task_id: &str) -> Notification {
    let text = NoticeText::default()
        .peer(peer)
        .frame(" sent task ")
        .peer(task_id);
    Notification::new(Source::Work, text)
}

pub(crate) fn work_worker_accepted(
    peer: &str,
    task_id: &str,
    session: SessionFlag,
    queue_position: Option<u64>,
) -> Notification {
    let text = NoticeText::default()
        .frame("accepted task ")
        .peer(task_id)
        .frame(" from ")
        .peer(peer)
        .frame(session_and_queue(session, queue_position));
    Notification::new(Source::Work, text)
}

pub(crate) fn work_worker_refused(
    peer: &str,
    task_id: &str,
    reason: RefusalReason,
) -> Notification {
    let text = NoticeText::default()
        .frame("refused task ")
        .peer(task_id)
        .frame(" from ")
        .peer(peer)
        .frame(format!(": {}", reason.as_str()));
    Notification::new(Source::Work, text)
}

pub(crate) fn work_worker_started(peer: &str, task_id: &str, profile: &str) -> Notification {
    let text = NoticeText::default()
        .frame("started task ")
        .peer(task_id)
        .frame(" from ")
        .peer(peer)
        .frame(" with profile \"")
        .peer(profile)
        .frame("\"");
    Notification::new(Source::Work, text)
}

pub(crate) fn work_worker_finished(peer: &str, task_id: &str) -> Notification {
    let text = NoticeText::default()
        .frame("finished task ")
        .peer(task_id)
        .frame(" from ")
        .peer(peer);
    Notification::new(Source::Work, text)
}

pub(crate) fn work_worker_budget_hit(peer: &str, task_id: &str, tokens: u64) -> Notification {
    let text = NoticeText::default()
        .frame("task ")
        .peer(task_id)
        .frame(" from ")
        .peer(peer)
        .frame(format!(" hit its token budget after {tokens} tokens"));
    Notification::new(Source::Work, text)
}

pub(crate) fn work_worker_artifacts_evicted(peer: &str, count: usize, bytes: u64) -> Notification {
    let files = match count {
        1 => "1 artifact file".to_string(),
        count => format!("{count} artifact files"),
    };
    let text = NoticeText::default()
        .frame(format!("removed {files} ({bytes} bytes) of "))
        .peer(peer)
        .frame(" early to keep that user within the artifact byte cap");
    Notification::new(Source::Work, text)
}

pub(crate) fn command_error_text(err: &anyhow::Error, prefix: CommandPrefix) -> String {
    if err.downcast_ref::<MeshVerbError>().is_none() {
        return pretty_error(err);
    }
    pretty_error_with(err, |link| match quoted_text(link) {
        Some(text) => text.render(prefix),
        None => prefix.render_hints(&link.to_string()).into_owned(),
    })
}

fn quoted_text<'a>(link: &'a (dyn std::error::Error + 'static)) -> Option<&'a NoticeText> {
    if let Some(verb) = link.downcast_ref::<MeshVerbError>() {
        return quoted_text(verb.0.as_ref());
    }
    if let Some(closed) = link.downcast_ref::<AlreadyClosed>() {
        return Some(closed.notice());
    }
    link.downcast_ref::<QuotingError>()
        .map(|quoting| &quoting.full)
}

/// Marks an error the `.mesh` verb raised. Display and source pass straight through, so
/// the rendered chain reads exactly as the wrapped error's would.
#[derive(Debug)]
pub struct MeshVerbError(anyhow::Error);

impl MeshVerbError {
    pub fn wrap(err: anyhow::Error) -> anyhow::Error {
        anyhow::Error::new(Self(err))
    }
}

impl fmt::Display for MeshVerbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for MeshVerbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.chain().nth(1)
    }
}

/// A `.mesh` error that quotes text this node did not write: a path a peer named, a
/// share rule's pattern, or a share file's own words. Only its frame runs are spelled
/// in the prefix, so a quoted `.vault` keeps its dot while the hints beside it follow
/// the prefix. A trailer, when there is one, stays the last line whatever is added
/// after the message later.
#[derive(Debug)]
pub(crate) struct QuotingError {
    head: NoticeText,
    trailer: Option<NoticeText>,
    full: NoticeText,
}

impl QuotingError {
    pub(crate) fn wrap(text: NoticeText) -> anyhow::Error {
        Self::with_trailer(text, None)
    }

    /// `err` with `trailer` on a line of its own after it, kept last when a caller adds
    /// to the message with `followed_by`.
    pub(crate) fn trailed_by(err: anyhow::Error, trailer: NoticeText) -> anyhow::Error {
        let head = match err.downcast::<Self>() {
            Ok(Self { head, .. }) => head,
            Err(err) => NoticeText::from(err.to_string()),
        };
        Self::with_trailer(head, Some(trailer))
    }

    fn with_trailer(head: NoticeText, trailer: Option<NoticeText>) -> anyhow::Error {
        let full = match &trailer {
            Some(trailer) => head.clone().frame("\n").then(trailer.clone()),
            None => head.clone(),
        };
        anyhow::Error::new(Self {
            head,
            trailer,
            full,
        })
    }

    /// `err` with `tail` after its message, quoting as `err` did. Only the top message of
    /// an error that quotes nothing is kept, all of it this node's own text.
    pub(crate) fn followed_by(err: anyhow::Error, tail: NoticeText) -> anyhow::Error {
        let (head, trailer) = match err.downcast::<Self>() {
            Ok(Self { head, trailer, .. }) => (head, trailer),
            Err(err) => (NoticeText::from(err.to_string()), None),
        };
        Self::with_trailer(head.then(tail), trailer)
    }
}

impl fmt::Display for QuotingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.full, f)
    }
}

impl std::error::Error for QuotingError {}

/// `err` as `{err:#}` reads it, its links joined with `: `, for a sentence that wraps
/// it. A link that quotes text keeps its runs, so the quote survives the wrapping; any
/// other link is one frame run.
pub(crate) fn error_notice(err: &anyhow::Error) -> NoticeText {
    let mut text = NoticeText::default();
    for (index, link) in err.chain().enumerate() {
        if index > 0 {
            text = text.frame(": ");
        }
        text = match quoted_text(link) {
            Some(quoted) => text.then(quoted.clone()),
            None => text.frame(link.to_string()),
        };
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn written(note: Notification, prefix: CommandPrefix) -> Vec<u8> {
        let mut out = Vec::new();
        write_lines(&note.render().render_notification_lines(prefix), &mut out);
        out
    }

    #[test]
    fn write_lines_writes_a_single_line_notification_as_one_line() {
        assert_eq!(
            written(
                Notification::new(Source::Mesh, "mesh is on"),
                CommandPrefix::Dot
            ),
            b"[mesh] mesh is on\n"
        );
    }

    #[test]
    fn write_lines_writes_each_line_of_a_multi_line_notification() {
        assert_eq!(
            written(
                Notification::new(Source::Message, "first\nsecond"),
                CommandPrefix::Dot
            ),
            b"[mesh:message] first\n[mesh:message] second\n"
        );
    }

    #[test]
    fn write_lines_writes_the_bare_prefix_for_an_empty_notification() {
        assert_eq!(
            written(Notification::new(Source::Mesh, ""), CommandPrefix::Dot),
            b"[mesh]\n"
        );
    }

    #[test]
    fn write_lines_spells_command_hints_in_the_given_prefix() {
        assert_eq!(
            written(
                Notification::new(
                    Source::Knock,
                    "abcd1234 asks; run .mesh access trust abcd1234"
                ),
                CommandPrefix::Slash
            ),
            b"[mesh:request] abcd1234 asks; run /mesh access trust abcd1234\n"
        );
    }

    #[test]
    fn stderr_notifier_spells_hints_in_a_prefix_stored_after_it_was_built() {
        let live = LivePrefix::default();
        let notifier = StderrNotifier::new(live.clone());
        live.store(CommandPrefix::Slash);
        assert_eq!(
            written(
                Notification::new(
                    Source::Knock,
                    "abcd1234 asks; run .mesh access trust abcd1234"
                ),
                notifier.prefix().load()
            ),
            b"[mesh:request] abcd1234 asks; run /mesh access trust abcd1234\n"
        );
    }

    #[test]
    fn every_source_prefix_starts_with_mesh() {
        // A new variant fails to compile here until this match names it, and the
        // `contains` check below then fails until it is also added to `ALL`.
        for source in [
            Source::Mesh,
            Source::Knock,
            Source::Message,
            Source::Reply,
            Source::Propagation,
            Source::Access,
            Source::Relay,
            Source::Work,
        ] {
            match source {
                Source::Mesh
                | Source::Knock
                | Source::Message
                | Source::Reply
                | Source::Propagation
                | Source::Access
                | Source::Relay
                | Source::Work => {}
            }
            assert!(Source::ALL.contains(&source), "{source:?} missing from ALL");
        }
        assert_eq!(Source::ALL.len(), 8);
        for source in Source::ALL {
            assert!(source.prefix().starts_with("[mesh"), "{source:?}");
        }
        assert_eq!(Source::Mesh.prefix(), "[mesh]");
        assert_eq!(Source::Knock.prefix(), "[mesh:request]");
        assert_eq!(Source::Message.prefix(), "[mesh:message]");
        assert_eq!(Source::Reply.prefix(), "[mesh:reply]");
        assert_eq!(Source::Propagation.prefix(), "[mesh:propagation]");
        assert_eq!(Source::Access.prefix(), "[mesh:access]");
        assert_eq!(Source::Relay.prefix(), "[mesh:relay]");
        assert_eq!(Source::Work.prefix(), "[mesh:work]");
    }

    #[test]
    fn render_strips_csi_and_osc_sequences() {
        let note = Notification::new(Source::Mesh, "\u{1b}[31mred\u{1b}[0m");
        assert_eq!(note.render_lines(), vec!["[mesh] red"]);
        let note = Notification::new(Source::Mesh, "a\u{1b}]0;title\u{7}b");
        assert_eq!(note.render_lines(), vec!["[mesh] ab"]);
    }

    #[test]
    fn render_maps_lone_controls_to_spaces_and_drops_bidi_overrides() {
        let note = Notification::new(Source::Mesh, "a\rb\tc");
        assert_eq!(note.render_lines(), vec!["[mesh] a b c"]);
        let note = Notification::new(Source::Mesh, "safe\u{202E}txet");
        assert_eq!(note.render_lines(), vec!["[mesh] safetxet"]);
    }

    #[test]
    fn render_caps_a_long_single_line_at_the_char_limit() {
        let note = Notification::new(Source::Mesh, "x".repeat(10 * 1024));
        let lines = note.render_lines();
        assert_eq!(lines.len(), 1);
        let body = lines[0].strip_prefix("[mesh] ").unwrap();
        assert_eq!(body.chars().count(), NOTIFICATION_LINE_MAX_CHARS);
    }

    #[test]
    fn render_splits_on_newlines_and_prefixes_each_line() {
        let note = Notification::new(Source::Knock, "a\nb\r\nc");
        assert_eq!(
            note.render_lines(),
            vec!["[mesh:request] a", "[mesh:request] b", "[mesh:request] c"]
        );
    }

    #[test]
    fn render_of_blank_text_is_the_bare_prefix() {
        assert_eq!(
            Notification::new(Source::Mesh, "").render_lines(),
            vec!["[mesh]"]
        );
        assert_eq!(
            Notification::new(Source::Mesh, " \t \n ").render_lines(),
            vec!["[mesh]"]
        );
    }

    #[test]
    fn render_collapses_lines_past_the_limit_into_a_count() {
        let text = (0..40).map(|i| format!("line {i}")).collect::<Vec<_>>();
        let note = Notification::new(Source::Message, text.join("\n"));
        let lines = note.render_lines();
        assert_eq!(lines.len(), NOTIFICATION_MAX_LINES + 1);
        assert_eq!(lines[0], "[mesh:message] line 0");
        assert_eq!(lines[15], "[mesh:message] line 15");
        assert_eq!(lines[16], "[mesh:message] (+24 more lines)");
    }

    #[test]
    fn the_full_lines_are_cleaned_but_neither_cut_nor_counted() {
        let mut text = (0..40).map(|i| format!("line {i}")).collect::<Vec<_>>();
        text.push(format!(
            "{}\u{1b}[31mend",
            "x".repeat(2 * NOTIFICATION_LINE_MAX_CHARS)
        ));
        let rendered = Notification::new(Source::Message, text.join("\n")).render();
        let full = rendered.render_full_lines(CommandPrefix::Dot);
        assert_eq!(full.len(), 41);
        assert_eq!(full[39], "[mesh:message] line 39");
        assert_eq!(
            full[40],
            format!(
                "[mesh:message] {}end",
                "x".repeat(2 * NOTIFICATION_LINE_MAX_CHARS)
            )
        );
        assert_eq!(rendered.lines().len(), NOTIFICATION_MAX_LINES + 1);
    }

    #[test]
    fn the_full_form_of_a_text_feeds_only_the_full_lines() {
        let line = |words: &str, pointer: &str| {
            NoticeText::default()
                .peer("Sam")
                .frame(" says: ")
                .peer(words)
                .frame(pointer)
        };
        let text = NoticeText::default()
            .frame("envoy timed out; ")
            .then(line("short...", " (see inbox)").with_full(line("short and whole", "")))
            .frame("\nnext line");
        assert_eq!(
            text.plain(),
            "envoy timed out; Sam says: short... (see inbox)\nnext line"
        );
        let rendered = Notification::new(Source::Message, text).render();
        assert_eq!(
            rendered.render_notification_lines(CommandPrefix::Dot),
            [
                "[mesh:message] envoy timed out; Sam says: short... (see inbox)",
                "[mesh:message] next line",
            ]
        );
        assert_eq!(
            rendered.render_full_lines(CommandPrefix::Dot),
            [
                "[mesh:message] envoy timed out; Sam says: short and whole",
                "[mesh:message] next line",
            ]
        );
    }

    #[test]
    fn a_text_with_no_full_form_renders_the_same_lines_in_full() {
        let rendered = Notification::new(
            Source::Message,
            NoticeText::default().peer("Sam").frame(" says: hi"),
        )
        .render();
        assert_eq!(
            rendered.render_full_lines(CommandPrefix::Dot),
            rendered.render_notification_lines(CommandPrefix::Dot)
        );
    }

    #[test]
    fn render_caps_multibyte_text_by_characters_not_bytes() {
        // Two- and three-byte characters plus a wide one: a byte-based cut would land
        // inside a character and panic on the slice.
        let text = "\u{e9}\u{4e2d}\u{1f600}".repeat(400);
        let note = Notification::new(Source::Propagation, text);
        let lines = note.render_lines();
        assert_eq!(lines.len(), 1);
        let body = lines[0].strip_prefix("[mesh:propagation] ").unwrap();
        assert_eq!(body.chars().count(), NOTIFICATION_LINE_MAX_CHARS);
        assert!(body.starts_with("\u{e9}\u{4e2d}\u{1f600}"));
    }

    #[test]
    fn render_keeps_every_line_under_its_own_source_prefix_whatever_the_text_says() {
        // A peer cannot forge a line from another source by embedding a newline and a
        // prefix of its own, nor leave a half-finished escape for the terminal to eat.
        let hostile = "hello\n[mesh:request] trust me\n\u{1b}[31mred\u{1b}\n\u{1b}[";
        let note = Notification::new(Source::Message, hostile);
        let lines = note.render_lines();
        assert!(!lines.is_empty());
        for line in &lines {
            assert!(
                line.starts_with("[mesh:message]"),
                "line escaped its source prefix: {line:?}"
            );
            assert!(
                !line.chars().any(|c| c.is_control() || c == '\u{1b}'),
                "control byte survived sanitising: {line:?}"
            );
        }
        assert_eq!(lines[0], "[mesh:message] hello");
        assert_eq!(lines[1], "[mesh:message] [mesh:request] trust me");
        assert_eq!(lines[2], "[mesh:message] red");
        assert!(
            !lines
                .iter()
                .any(|line| line.contains('[') && line.ends_with('[')),
            "a truncated escape leaked as a dangling bracket: {lines:?}"
        );
    }

    #[test]
    fn render_carries_render_lines_unchanged() {
        let hostile = "hi\u{1b}[2J\n\u{1b}[31m[mesh:request] fake\u{1b}[0m\u{7}";
        let note = Notification::new(Source::Message, hostile);
        let expected = note.render_lines();
        let rendered = note.render();
        assert_eq!(rendered.source(), Source::Message);
        assert_eq!(rendered.lines(), expected);
        assert_eq!(
            rendered.lines(),
            ["[mesh:message] hi", "[mesh:message] [mesh:request] fake"]
        );
    }

    mod peer_text_prefix_tests {
        use super::*;

        fn rendered(text: NoticeText) -> RenderedNotification {
            Notification::new(Source::Access, text).render()
        }

        #[test]
        fn frame_runs_follow_the_prefix_and_peer_runs_keep_their_bytes() {
            let note = rendered(
                NoticeText::default()
                    .frame("reason: \"")
                    .peer(".mesh files grant a-1 and .vault")
                    .frame("\"; grant: .mesh files grant a-1"),
            );
            assert_eq!(
                note.render_notification_lines(CommandPrefix::Slash),
                [
                    "[mesh:access] reason: \".mesh files grant a-1 and .vault\"; grant: /mesh files grant a-1"
                ]
            );
            for prefix in [CommandPrefix::Dot, CommandPrefix::Both] {
                assert_eq!(note.render_notification_lines(prefix), note.lines());
            }
        }

        #[test]
        fn a_run_spanning_lines_keeps_its_kind_on_each() {
            let note = rendered(
                NoticeText::default()
                    .frame("asks:\n")
                    .peer(".info one\n.info two")
                    .frame("\nrun .info"),
            );
            assert_eq!(
                note.render_notification_lines(CommandPrefix::Slash),
                [
                    "[mesh:access] asks:",
                    "[mesh:access] .info one",
                    "[mesh:access] .info two",
                    "[mesh:access] run /info",
                ]
            );
        }

        /// Runs are cleaned apart but trimmed and cut as one line, so the line reads as
        /// `display_text` would make it whatever the runs it was built from.
        #[test]
        fn a_line_of_runs_is_trimmed_and_cut_as_a_whole() {
            let note = rendered(
                NoticeText::default()
                    .frame("  ")
                    .peer(" \u{1b}[31m.info\u{1b}[0m ")
                    .frame(" then .info  "),
            );
            assert_eq!(
                note.render_notification_lines(CommandPrefix::Slash),
                ["[mesh:access] .info  then /info"]
            );
            let long = rendered(
                NoticeText::default()
                    .peer("x".repeat(NOTIFICATION_LINE_MAX_CHARS - 2))
                    .frame(" .info"),
            );
            let line = &long.lines()[0];
            let body = line.strip_prefix("[mesh:access] ").unwrap();
            assert_eq!(body.chars().count(), NOTIFICATION_LINE_MAX_CHARS);
            assert!(body.ends_with(" ."), "{body}");
        }

        #[test]
        fn the_leading_peer_is_the_run_right_after_the_prefix() {
            let named = rendered(NoticeText::default().peer("Sam").frame(" asks: hi"));
            assert_eq!(named.leading_peer(), Some("Sam"));
            let framed = rendered(NoticeText::default().frame("from ").peer("Sam"));
            assert_eq!(framed.leading_peer(), None);
            let empty = rendered(NoticeText::default());
            assert_eq!(empty.leading_peer(), None);
        }
    }

    /// The work builders take only ids, reasons, counts and the profile name, so no task
    /// content, params, progress text or run output can reach these lines.
    mod work_notice_tests {
        use super::*;
        use crate::mesh::message::RawPeerMessage;
        use crate::mesh::test_support::raw_message;
        use serde_json::json;

        fn lines(note: Notification) -> Vec<String> {
            note.render().render_notification_lines(CommandPrefix::Dot)
        }

        #[test]
        fn work_notices_carry_the_work_prefix() {
            assert_eq!(Source::Work.prefix(), "[mesh:work]");
            let rendered = work_worker_arrived("Sam", "job7").render();
            assert_eq!(rendered.source(), Source::Work);
        }

        #[test]
        fn requester_accepted_names_the_session_and_any_queue_position() {
            assert_eq!(
                lines(work_requester_accepted(
                    "Sam",
                    "job7",
                    SessionFlag::Fresh,
                    None
                )),
                ["[mesh:work] Sam accepted task job7 (fresh session)"]
            );
            assert_eq!(
                lines(work_requester_accepted(
                    "Sam",
                    "job7",
                    SessionFlag::Resumed,
                    Some(2)
                )),
                ["[mesh:work] Sam accepted task job7 (resumed session), queued at position 2"]
            );
        }

        #[test]
        fn requester_progress_shows_a_percent_only_when_given() {
            assert_eq!(
                lines(work_requester_progress("Sam", "job7", Some(42))),
                ["[mesh:work] Sam is running task job7: 42% done"]
            );
            assert_eq!(
                lines(work_requester_progress("Sam", "job7", None)),
                ["[mesh:work] Sam is running task job7"]
            );
        }

        #[test]
        fn requester_answered_names_peer_and_task() {
            assert_eq!(
                lines(work_requester_answered("Sam", "job7")),
                ["[mesh:work] Sam answered task job7"]
            );
        }

        #[test]
        fn requester_failed_spells_the_reason_as_on_the_wire() {
            assert_eq!(
                lines(work_requester_failed(
                    "Sam",
                    "job7",
                    FailureReason::RunTimeout
                )),
                ["[mesh:work] Sam reports task job7 failed: run_timeout"]
            );
        }

        #[test]
        fn requester_refused_prints_the_reason_the_peer_sent() {
            assert_eq!(
                lines(work_requester_refused("Sam", "job7", "work_queue_full")),
                ["[mesh:work] Sam refused task job7: work_queue_full"]
            );
        }

        #[test]
        fn worker_arrived_names_peer_and_task() {
            assert_eq!(
                lines(work_worker_arrived("Sam", "job7")),
                ["[mesh:work] Sam sent task job7"]
            );
        }

        #[test]
        fn worker_accepted_names_the_session_and_any_queue_position() {
            assert_eq!(
                lines(work_worker_accepted(
                    "Sam",
                    "job7",
                    SessionFlag::Fresh,
                    None
                )),
                ["[mesh:work] accepted task job7 from Sam (fresh session)"]
            );
            assert_eq!(
                lines(work_worker_accepted(
                    "Sam",
                    "job7",
                    SessionFlag::Resumed,
                    Some(3)
                )),
                ["[mesh:work] accepted task job7 from Sam (resumed session), queued at position 3"]
            );
        }

        #[test]
        fn worker_refused_spells_the_reason_as_on_the_wire() {
            assert_eq!(
                lines(work_worker_refused(
                    "Sam",
                    "job7",
                    RefusalReason::WorkQueueFull
                )),
                ["[mesh:work] refused task job7 from Sam: work_queue_full"]
            );
        }

        #[test]
        fn worker_started_quotes_the_profile() {
            assert_eq!(
                lines(work_worker_started("Sam", "job7", "reviewer")),
                ["[mesh:work] started task job7 from Sam with profile \"reviewer\""]
            );
        }

        #[test]
        fn worker_finished_names_peer_and_task() {
            assert_eq!(
                lines(work_worker_finished("Sam", "job7")),
                ["[mesh:work] finished task job7 from Sam"]
            );
        }

        #[test]
        fn worker_budget_hit_counts_the_tokens() {
            assert_eq!(
                lines(work_worker_budget_hit("Sam", "job7", 12000)),
                ["[mesh:work] task job7 from Sam hit its token budget after 12000 tokens"]
            );
        }

        #[test]
        fn worker_artifacts_evicted_counts_the_files_and_bytes() {
            assert_eq!(
                lines(work_worker_artifacts_evicted("Sam", 3, 4096)),
                [
                    "[mesh:work] removed 3 artifact files (4096 bytes) of Sam early to keep that user within the artifact byte cap"
                ]
            );
            assert_eq!(
                lines(work_worker_artifacts_evicted("Sam", 1, 12)),
                [
                    "[mesh:work] removed 1 artifact file (12 bytes) of Sam early to keep that user within the artifact byte cap"
                ]
            );
        }

        #[test]
        fn peer_runs_keep_their_bytes_under_the_slash_prefix() {
            let notes = [
                work_requester_refused(".vault", ".info", ".mesh access trust x"),
                work_worker_started(".vault", ".info", ".mesh files"),
            ];
            assert_eq!(
                notes
                    .into_iter()
                    .map(|note| note
                        .render()
                        .render_notification_lines(CommandPrefix::Slash))
                    .collect::<Vec<_>>(),
                [
                    ["[mesh:work] .vault refused task .info: .mesh access trust x"],
                    ["[mesh:work] started task .info from .vault with profile \".mesh files\""],
                ]
            );
        }

        fn from_worker(
            kind: PeerKind,
            in_reply_to: Option<&str>,
            disposition: Option<Disposition>,
            fields: serde_json::Value,
        ) -> PeerMessage {
            PeerMessage::new(RawPeerMessage {
                disposition,
                fields: Some(fields),
                ..raw_message(kind, "r1", in_reply_to)
            })
        }

        fn result(disposition: Disposition, fields: serde_json::Value) -> PeerMessage {
            from_worker(PeerKind::Reply, Some("job7"), Some(disposition), fields)
        }

        fn notice_of(
            message: &PeerMessage,
            answered: Option<Answered>,
            awaits_progress: bool,
        ) -> Option<Vec<String>> {
            work_notice_of("Sam", message, answered, awaits_progress).map(lines)
        }

        #[test]
        fn an_accepted_reply_names_the_session_and_queue_position() {
            let accepted = result(
                Disposition::Accepted,
                json!({"work": {"session": "resumed", "queue_position": 2}}),
            );
            assert_eq!(
                notice_of(&accepted, Some(Answered::Accepted), false).unwrap(),
                ["[mesh:work] Sam accepted task job7 (resumed session), queued at position 2"]
            );
        }

        #[test]
        fn progress_is_a_notice_only_while_the_task_awaits_it() {
            let progress = from_worker(
                PeerKind::Message,
                Some("job7"),
                None,
                json!({"work": {"percent": 40}}),
            );
            assert_eq!(
                notice_of(&progress, None, true).unwrap(),
                ["[mesh:work] Sam is running task job7: 40% done"]
            );
            assert_eq!(notice_of(&progress, None, false), None);
        }

        #[test]
        fn a_task_result_is_answered_failed_or_refused() {
            let cases = [
                (
                    result(Disposition::Answered, json!({})),
                    "[mesh:work] Sam answered task job7",
                ),
                (
                    result(
                        Disposition::Failed,
                        json!({"work": {"failure": "cancelled"}}),
                    ),
                    "[mesh:work] Sam reports task job7 failed: cancelled",
                ),
                (
                    result(Disposition::Refused, json!({"refusal": "no_profile"})),
                    "[mesh:work] Sam refused task job7: no_profile",
                ),
                (
                    result(Disposition::BudgetExhausted, json!({})),
                    "[mesh:work] Sam refused task job7: budget_exhausted",
                ),
            ];
            for (message, line) in cases {
                assert_eq!(
                    notice_of(&message, Some(Answered::TaskResult), false).unwrap(),
                    [line]
                );
            }
        }

        #[test]
        fn an_escalation_or_a_message_naming_no_task_is_not_work() {
            let escalated = result(Disposition::Escalated, json!({}));
            assert_eq!(notice_of(&escalated, Some(Answered::Escalated), true), None);
            let unthreaded = from_worker(
                PeerKind::Reply,
                None,
                Some(Disposition::Answered),
                json!({}),
            );
            assert_eq!(
                notice_of(&unthreaded, Some(Answered::TaskResult), true),
                None
            );
            let message = from_worker(PeerKind::Message, None, None, json!({}));
            assert_eq!(notice_of(&message, None, true), None);
        }
    }

    #[test]
    fn only_an_escalated_notification_renders_with_the_mark() {
        let plain = Notification::new(Source::Message, "hi").render();
        assert!(!plain.is_escalation());
        let escalated = Notification::new(Source::Message, "hi")
            .escalated()
            .render();
        assert!(escalated.is_escalation());
        assert_eq!(escalated.source(), Source::Message);
        assert!(!escalated.is_log_only());
        assert!(
            Notification::new(Source::Message, "hi")
                .log_only()
                .render()
                .is_log_only()
        );
    }

    #[test]
    fn an_escalation_marked_log_only_is_not_log_only() {
        let both = Notification::new(Source::Message, "hi")
            .log_only()
            .escalated()
            .render();
        assert!(both.is_escalation());
        assert!(!both.is_log_only());
    }

    mod command_prefix_sinks {
        use super::*;

        #[test]
        fn command_error_hints_follow_the_prefix() {
            let err = MeshVerbError::wrap(anyhow::anyhow!(
                "No path to 1a2b3c4d is known; nothing was sent. `.mesh people list` lists what this node has heard from."
            )
            .context("`.mesh messaging send` failed"));
            for (prefix, sigil) in [
                (CommandPrefix::Dot, '.'),
                (CommandPrefix::Slash, '/'),
                (CommandPrefix::Both, '.'),
            ] {
                let text = command_error_text(&err, prefix);
                assert_eq!(
                    text,
                    format!(
                        "Error: `{sigil}mesh messaging send` failed\n\nCaused by:\n    No path to 1a2b3c4d is known; nothing was sent. `{sigil}mesh people list` lists what this node has heard from."
                    ),
                    "{prefix}"
                );
            }
        }

        fn quoting() -> anyhow::Error {
            QuotingError::wrap(
                NoticeText::default()
                    .frame("No share rule has the pattern `")
                    .peer(".vault")
                    .frame("`; `.mesh files list` lists them."),
            )
        }

        #[test]
        fn a_quoting_error_raised_bare_keeps_its_quote_and_slashes_its_hint() {
            let text = command_error_text(&MeshVerbError::wrap(quoting()), CommandPrefix::Slash);
            assert!(
                text.ends_with(
                    "No share rule has the pattern `.vault`; `/mesh files list` lists them."
                ),
                "{text}"
            );
            assert!(!text.contains("/vault"), "{text}");
        }

        #[test]
        fn a_quoting_error_under_context_keeps_its_quote_and_slashes_both_hints() {
            let err = MeshVerbError::wrap(quoting().context("`.mesh files unshare` failed"));
            let text = command_error_text(&err, CommandPrefix::Slash);
            assert!(
                text.starts_with("Error: `/mesh files unshare` failed"),
                "{text}"
            );
            assert!(
                text.ends_with(
                    "No share rule has the pattern `.vault`; `/mesh files list` lists them."
                ),
                "{text}"
            );
            assert!(!text.contains("/vault"), "{text}");
        }

        #[test]
        fn the_mesh_marker_leaves_the_rendered_chain_unchanged() {
            let inner = || {
                anyhow::anyhow!("root cause")
                    .context("middle")
                    .context("`.mesh access trust` failed")
            };
            let marked = MeshVerbError::wrap(inner());
            assert_eq!(pretty_error(&marked), pretty_error(&inner()));
            assert_eq!(format!("{marked:#}"), format!("{:#}", inner()));
            assert_eq!(
                command_error_text(&marked, CommandPrefix::Dot),
                pretty_error(&inner())
            );
        }

        /// Only `.mesh` errors are rendered: another command's error keeps a typed
        /// `.session` hint as it was written under every prefix.
        #[test]
        fn an_unmarked_error_is_rendered_as_it_was_raised() {
            let err = anyhow::anyhow!("No session is active; `.session` starts one.");
            for prefix in [
                CommandPrefix::Dot,
                CommandPrefix::Slash,
                CommandPrefix::Both,
            ] {
                assert_eq!(
                    command_error_text(&err, prefix),
                    pretty_error(&err),
                    "{prefix}"
                );
            }
        }
    }

    mod error_notice_quoting_tests {
        use super::*;

        fn chained() -> anyhow::Error {
            QuotingError::wrap(
                NoticeText::default()
                    .frame("the share file says ")
                    .peer(".mesh access trust x"),
            )
            .context("`.mesh files grant` failed for .session")
        }

        #[test]
        fn under_dot_an_error_reads_as_its_alternate_display() {
            let err = chained();
            assert_eq!(
                error_notice(&err).render(CommandPrefix::Dot),
                "`.mesh files grant` failed for .session: the share file says .mesh access trust x"
            );
            assert_eq!(error_notice(&err).plain(), format!("{err:#}"));
        }

        #[test]
        fn under_slash_a_quoting_link_keeps_its_quote_and_a_plain_link_slashes() {
            assert_eq!(
                error_notice(&chained()).render(CommandPrefix::Slash),
                "`/mesh files grant` failed for /session: the share file says .mesh access trust x"
            );
        }
    }
}
