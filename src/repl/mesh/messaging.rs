use super::*;
use crate::artifacts::limits::TITLE_MAX;
use crate::config::AppState;
use crate::mesh::decline::DeclineKind;
use crate::mesh::doctor::{reply_code_refused_tail, reply_code_waiting_tail};
use crate::mesh::message::{HumanView, InboxEntry};
use crate::mesh::request::RefusalCode;
use crate::utils::create_abort_signal;
use futures_util::FutureExt;

pub(super) const BROADCAST_NOTICE: &str = "This sends a bulletin to every session you trust that is reachable right now. Sessions you have not trusted receive nothing.";
pub(super) const MESSAGE_REFUSAL_TAIL: &str = "Nothing is sent to a session you do not trust.";
const INBOX_CONTENT_MAX_CHARS: usize = 200;
const TOKEN_NOT_ASKED: &str =
    "This command is confirmed with a yes, not a typed token; nothing was done.";
const TOKEN_NEEDED: &str =
    "This command is confirmed with the token its preview gave; nothing was done.";

/// The consent of a core whose question is a plain yes or no.
fn yes_only(consent: Consent) -> Result<()> {
    match consent {
        Consent::Yes => Ok(()),
        Consent::Token(_) => bail!(TOKEN_NOT_ASKED),
    }
}

/// The token a previewed change was agreed to with; a plain yes would skip the check that
/// the state is still the one previewed.
fn preview_token(consent: Consent) -> Result<String> {
    match consent {
        Consent::Token(token) => Ok(token),
        Consent::Yes => bail!(TOKEN_NEEDED),
    }
}

/// A digest of the values a preview was built from, which its core recomputes from the
/// state as it is when the change runs.
fn snapshot_token<'a>(parts: impl IntoIterator<Item = &'a str>) -> String {
    let mut digest = Sha256::new();
    for part in parts {
        digest.update(part.as_bytes());
        digest.update([0]);
    }
    hex_lower(&digest.finalize())
}

fn core_text(text: impl Into<NoticeText>) -> CoreOutcome {
    CoreOutcome {
        text: text.into(),
        warnings: Vec::new(),
    }
}

/// Runs a core that never awaits, for an arm the dispatcher calls synchronously.
fn run_now(core: impl Future<Output = Result<CoreOutcome>>) -> Result<CoreOutcome> {
    core.now_or_never()
        .expect("the inbox and listing cores finish without waiting")
}

/// Runs `core` with a context over `ctx`'s app and an abort nothing raises, for the arms
/// the dispatcher hands no abort signal.
fn with_core_cx<T>(ctx: &RequestContext, core: impl FnOnce(&CoreCx<'_>) -> T) -> T {
    let abort = create_abort_signal();
    core(&CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    })
}

pub(super) fn inbox(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        return show_inbox(ctx);
    };
    let args = parse_mutation_args(rest, "messaging", "inbox")?;
    match args.positional.first().map(String::as_str) {
        Some("clear") if args.purge_files => {
            return Err(unexpected("--purge-files", "messaging", "inbox"));
        }
        Some("clear") if args.dry_run => {
            return Err(unexpected("--dry-run", "messaging", "inbox"));
        }
        Some("clear") => return clear_inbox(ctx, args.yes),
        Some(token) => return Err(unexpected(token, "messaging", "inbox")),
        None => {}
    }
    if !args.purge_files {
        bail!(
            "`--yes` goes with `clear` or `--purge-files`, and `--dry-run` with `--purge-files`; pass one or drop them. {}",
            render_verb_help("messaging", "inbox")
        );
    }
    refuse_yes_with_dry_run(args.yes, args.dry_run, "messaging", "inbox")?;
    purge_inbox_files(ctx, args.yes, args.dry_run)
}

fn show_inbox(ctx: &RequestContext) -> Result<()> {
    say_outcome_skipping_empty_plain(with_core_cx(ctx, |cx| {
        run_now(show_inbox_core(cx, Consent::Yes))
    })?);
    Ok(())
}

/// Everything the inbox holds for the person at the keyboard, oldest first, the entries
/// they had not been shown marked new. Nothing is removed and the model's own reading
/// position is left where it was.
pub(crate) async fn show_inbox_core(cx: &CoreCx<'_>, consent: Consent) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let (entries, warnings) = read_for_human(cx);
    let rows: Vec<InboxRow> = entries
        .into_iter()
        .filter_map(|entry| match entry.envelope.payload {
            EnvelopePayload::Peer(message) => {
                let sender = if cx.app.mesh.is_from_self(&message) {
                    InboxSender::ThisNode {
                        answered: cx.app.mesh.who_at(&message.destination),
                    }
                } else {
                    InboxSender::Peer(cx.app.mesh.sender(&message))
                };
                Some(InboxRow {
                    sender,
                    received: entry.envelope.timestamp,
                    new: entry.new,
                    message: *message,
                })
            }
            _ => None,
        })
        .collect();
    let awaiting_collect: Vec<String> = cx
        .app
        .mesh
        .correlations()
        .list()
        .into_iter()
        .filter(|correlation| correlation.reply.is_some())
        .map(|correlation| correlation.record.id)
        .collect();
    let listing = render_inbox(&rows, &awaiting_collect, terminal_width(), !*NO_COLOR);
    Ok(CoreOutcome {
        warnings,
        ..core_text(NoticeText::default().peer(listing))
    })
}

/// Moves the user's read mark as `.mesh messaging inbox` does, saying nothing but the
/// warning for messages the inbox dropped.
pub(crate) async fn mark_inbox_read_core(cx: &CoreCx<'_>, consent: Consent) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let (_, warnings) = read_for_human(cx);
    Ok(CoreOutcome {
        warnings,
        ..CoreOutcome::empty()
    })
}

/// The inbox as the user reads it, which moves their read mark, and the warning when
/// messages were dropped.
fn read_for_human(cx: &CoreCx<'_>) -> (Vec<InboxEntry>, Vec<NoticeText>) {
    let (entries, dropped) = cx.app.mesh.peer_inbox().read_for_human();
    let warnings = (dropped > 0)
        .then(|| dropped_warning(dropped).into())
        .into_iter()
        .collect();
    (entries, warnings)
}

fn clear_inbox(ctx: &RequestContext, yes: bool) -> Result<()> {
    let view = ctx.app.mesh.peer_inbox().human_view();
    if view.shown > 0 {
        let question = clear_inbox_confirm(&view).text().plain();
        if !confirm_or_flag(ctx.prompter.as_ref(), &question, "--yes", yes)? {
            out_text(NOTHING_CHANGED);
            return Ok(());
        }
    }
    say_outcome_skipping_empty_plain(with_core_cx(ctx, |cx| {
        run_now(clear_inbox_core(cx, view, Consent::Yes))
    })?);
    Ok(())
}

pub(crate) fn clear_inbox_confirm(view: &HumanView) -> Confirm {
    let messages = plural(view.shown, "message", "messages");
    let mut question = format!("{INBOX_CLEAR_LEAD}{messages}{INBOX_CLEAR_TAIL}");
    if view.unseen > 0 {
        let which = match (view.unseen, view.shown) {
            (1, 1) => "it".to_string(),
            (unseen, shown) if unseen == shown => "them".to_string(),
            (unseen, _) => format!("{unseen} of them"),
        };
        question.push_str(&format!("{INBOX_UNSEEN_LEAD}{which}{INBOX_UNSEEN_TAIL}"));
    }
    if view.unread_by_model > 0 {
        question.push_str(&format!(" {}", kept_for_model_text(view.unread_by_model)));
    }
    question.push_str(INBOX_CLEAR_UNDONE);
    Confirm::YesNo(question.into())
}

/// Empties the human's view of the inbox: what the model has read too leaves the inbox,
/// and what it has not stays for `mesh__check_inbox`. The clear takes exactly `view`, the
/// snapshot the question counted; a message that lands while it is asked stays.
pub(crate) async fn clear_inbox_core(
    cx: &CoreCx<'_>,
    view: HumanView,
    consent: Consent,
) -> Result<CoreOutcome> {
    yes_only(consent)?;
    if view.shown == 0 {
        return Ok(core_text(INBOX_NOTHING_TO_CLEAR));
    }
    let kept = cx.app.mesh.peer_inbox().clear_for_human(&view);
    let messages = plural(view.shown, "message", "messages");
    let mut done = format!("{INBOX_CLEARED_LEAD}{messages}{INBOX_CLEARED_TAIL}");
    if kept > 0 {
        done.push_str(&format!(" {}", kept_for_model_text(kept)));
    }
    Ok(core_text(done))
}

pub(crate) const INBOX_NOTHING_TO_CLEAR: &str = "Inbox is empty; nothing to clear.";
pub(crate) const INBOX_CLEAR_LEAD: &str = "Clear ";
pub(crate) const INBOX_CLEAR_TAIL: &str = " from your inbox?";
pub(crate) const INBOX_UNSEEN_LEAD: &str = " You have not seen ";
pub(crate) const INBOX_UNSEEN_TAIL: &str = " yet.";
pub(crate) const INBOX_CLEAR_UNDONE: &str = " This cannot be undone.";
pub(crate) const INBOX_CLEARED_LEAD: &str = "Cleared ";
pub(crate) const INBOX_CLEARED_TAIL: &str = " from your inbox.";

fn kept_for_model_text(count: usize) -> String {
    if count == 1 {
        KEPT_FOR_MODEL_ONE.to_string()
    } else {
        format!(
            "The model has not read {count} messages yet; they stay for the model, out of your view."
        )
    }
}

pub(crate) const KEPT_FOR_MODEL_ONE: &str =
    "The model has not read 1 message yet; it stays for the model, out of your view.";

/// How many staged paths a `--purge-files --dry-run` lists before counting the rest.
const PURGE_PREVIEW_LINES: usize = 20;

fn purge_inbox_files(ctx: &RequestContext, yes: bool, dry_run: bool) -> Result<()> {
    let runtime = live(ctx)?;
    let staging = runtime.inbox_staging();
    let inbox_root = staging.root();
    let Some(staged) = staged_for_purge(inbox_root, &runtime.current_instance_id())? else {
        out_text(&nothing_staged(inbox_root));
        return Ok(());
    };
    let confirm = purge_inbox_files_confirm(inbox_root, &staged, dry_run);
    let text = confirm.text().plain();
    if dry_run {
        out_path_text(&format!("{text}\n{DRY_RUN_NOTHING_CHANGED}"));
        return Ok(());
    }
    if !confirm_or_flag(ctx.prompter.as_ref(), &text, "--yes", yes)? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    let consent = confirm.consent_for(None);
    say_outcome_skipping_empty_plain(with_core_cx(ctx, |cx| {
        run_now(purge_inbox_files_core(cx, consent))
    })?);
    Ok(())
}

fn nothing_staged(inbox_root: &Path) -> String {
    format!("Nothing is staged under {}.", inbox_root.display())
}

/// The question a purge of the running node's inbox asks, as the pop-up asks it; `None`
/// while nothing is staged.
pub(crate) fn purge_inbox_files_question(cx: &CoreCx<'_>) -> Result<Option<Confirm>> {
    let runtime = live_runtime(cx.app)?;
    let staging = runtime.inbox_staging();
    let inbox_root = staging.root();
    let staged = staged_for_purge(inbox_root, &runtime.current_instance_id())?;
    Ok(staged.map(|staged| purge_inbox_files_confirm(inbox_root, &staged, false)))
}

/// The question a purge of `inbox_root` asks, or with `dry_run` the list `--dry-run`
/// prints of what it takes, with the token of the walk either came from. The staged
/// paths are printed byte for byte.
pub(crate) fn purge_inbox_files_confirm(
    inbox_root: &Path,
    staged: &StagedWalk,
    dry_run: bool,
) -> Confirm {
    let token = staged.token();
    if !dry_run {
        return Confirm::Preview {
            token,
            text: NoticeText::from(format!(
                "Remove {} ({}) staged under {}? They are copies other sessions sent; this cannot be undone.",
                staged.count_text(),
                human_size(staged.bytes),
                inbox_root.display()
            )),
        };
    }
    let mut lines = vec![format!(
        "Would remove {} ({}) staged under {}:",
        staged.count_text(),
        human_size(staged.bytes),
        inbox_root.display()
    )];
    lines.extend(
        staged
            .paths
            .iter()
            .take(PURGE_PREVIEW_LINES)
            .map(|path| format!("  {path}")),
    );
    if staged.paths.len() > PURGE_PREVIEW_LINES {
        lines.push(format!(
            "  and {} more",
            staged.paths.len() - PURGE_PREVIEW_LINES
        ));
    }
    Confirm::Preview {
        token,
        text: NoticeText::default().peer(lines.join("\n")),
    }
}

/// The staged files are the peers' copies, so only the human removes them, confirmed with
/// the count and size. The tree is walked again first and the removal is refused unless
/// that walk gives the token the confirmation carried, so a file that lands while the
/// question stands is never removed unseen.
pub(crate) async fn purge_inbox_files_core(
    cx: &CoreCx<'_>,
    consent: Consent,
) -> Result<CoreOutcome> {
    let token = preview_token(consent)?;
    let runtime = live_runtime(cx.app)?;
    let staging = runtime.inbox_staging();
    let inbox_root = staging.root();
    let staged = staged_for_purge(inbox_root, &runtime.current_instance_id())?;
    let Some(staged) = staged.filter(|staged| staged.token() == token) else {
        bail!(
            "What is staged under {} changed since it was counted; nothing was removed. Run the command again to see what is there now.",
            inbox_root.display()
        );
    };
    fs::remove_dir_all(inbox_root)
        .with_context(|| format!("Failed to remove '{}'", inbox_root.display()))?;
    Ok(core_text(format!(
        "Removed {} ({}) from {}.",
        staged.count_text(),
        human_size(staged.bytes),
        inbox_root.display()
    )))
}

/// What a purge of `inbox_root` would take, `None` when nothing is staged there. The
/// removal takes exactly `<inbox root>/<instance_id>`: a symlinked root or instance
/// directory is refused rather than followed, the directory must resolve under its
/// parent, and the walk that counts what goes never follows a link inside the tree.
fn staged_for_purge(inbox_root: &Path, instance_id: &str) -> Result<Option<StagedWalk>> {
    let Some(parent) = inbox_root.parent() else {
        bail!(
            "'{}' has no parent directory; nothing was removed.",
            inbox_root.display()
        );
    };
    if fs::symlink_metadata(parent).is_ok_and(|meta| meta.file_type().is_symlink()) {
        bail!(
            "'{}' is a symlink; the inbox is only purged under a real directory.",
            parent.display()
        );
    }
    match fs::symlink_metadata(inbox_root) {
        Ok(meta) if meta.file_type().is_symlink() => bail!(
            "'{}' is a symlink; the inbox is only purged under a real directory.",
            inbox_root.display()
        ),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(err)
                .with_context(|| format!("Failed to read metadata of '{}'", inbox_root.display()));
        }
    }
    let resolved_root = canonicalize(inbox_root)
        .with_context(|| format!("Failed to resolve '{}'", inbox_root.display()))?;
    let resolved_parent = canonicalize(parent)
        .with_context(|| format!("Failed to resolve '{}'", parent.display()))?;
    if !resolved_root.starts_with(&resolved_parent) {
        bail!(
            "'{}' does not resolve under {}; nothing was removed.",
            inbox_root.display(),
            parent.display()
        );
    }
    if inbox_root.file_name() != Some(std::ffi::OsStr::new(instance_id)) {
        bail!(
            "'{}' is not this session's inbox directory; nothing was removed.",
            inbox_root.display()
        );
    }
    let staged = walk_staged(inbox_root, DEFAULT_LIST_WALK_BOUND)
        .with_context(|| format!("Failed to read '{}'", inbox_root.display()))?;
    Ok((!staged.paths.is_empty()).then_some(staged))
}

/// What a purge would take: every non-directory entry under the root as a `/`-separated
/// path relative to it, sorted, and the bytes of the regular files among them. A symlink
/// is one entry of no bytes marked ` (symlink)`; its target is never read.
#[derive(Default)]
pub(crate) struct StagedWalk {
    paths: Vec<String>,
    bytes: u64,
    truncated: bool,
}

impl StagedWalk {
    fn count_text(&self) -> String {
        let files = plural(self.paths.len(), "file", "files");
        if self.truncated {
            format!("at least {files}")
        } else {
            files
        }
    }

    fn token(&self) -> String {
        let bytes = self.bytes.to_string();
        let truncated = self.truncated.to_string();
        snapshot_token(
            self.paths
                .iter()
                .map(String::as_str)
                .chain([bytes.as_str(), truncated.as_str()]),
        )
    }
}

fn walk_staged(root: &Path, bound: usize) -> std::io::Result<StagedWalk> {
    let mut walk = StagedWalk::default();
    let mut pending = vec![root.to_path_buf()];
    let mut visited = 0;
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            if visited == bound {
                walk.truncated = true;
                walk.paths.sort();
                return Ok(walk);
            }
            visited += 1;
            let path = entry?.path();
            let meta = fs::symlink_metadata(&path)?;
            if meta.is_dir() {
                pending.push(path);
                continue;
            }
            let relative: Vec<String> = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .components()
                .map(|part| part.as_os_str().to_string_lossy().into_owned())
                .collect();
            let shown = display_text(&relative.join("/"), WIRE_PATH_MAX_BYTES).unwrap_or_default();
            if meta.file_type().is_symlink() {
                walk.paths.push(format!("{shown} (symlink)"));
            } else {
                if meta.is_file() {
                    walk.bytes += meta.len();
                }
                walk.paths.push(shown);
            }
        }
    }
    walk.paths.sort();
    Ok(walk)
}

pub(super) fn pending(ctx: &RequestContext, list: PendingList) -> Result<()> {
    say_outcome_skipping_empty_plain(with_core_cx(ctx, |cx| {
        run_now(pending_core(cx, list, Consent::Yes))
    })?);
    Ok(())
}

/// Expired escalations are swept first, so their `[mesh:message]` lines are pushed
/// once and no row that just expired renders.
pub(super) async fn pending_core(
    cx: &CoreCx<'_>,
    list: PendingList,
    consent: Consent,
) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let runtime = live_runtime(cx.app)?;
    let now = SystemTime::now();
    cx.app.mesh.sweep_expired_pending(now);
    let namer = runtime.namer();
    let name_at =
        |destination: &str, identity: &str| namer.who(Some(identity), destination).to_string();
    let left_at = |destination: &str| runtime.peer_row(destination).and_then(|peer| peer.left_at);
    let mut asked: Vec<QuestionRow> = cx
        .app
        .mesh
        .correlations()
        .list()
        .iter()
        .map(|correlation| {
            QuestionRow::outbound(
                &correlation.record,
                name_at(
                    &correlation.record.peer_destination,
                    &correlation.record.peer_identity,
                ),
            )
            .waiting_on(
                &correlation.record,
                left_at(&correlation.record.peer_destination),
            )
        })
        .collect();
    asked.extend(
        runtime
            .other_sessions_asked(now)
            .iter()
            .map(|(ask, asker)| {
                let record = &ask.record;
                QuestionRow::other_session(
                    record,
                    name_at(&record.peer_destination, &record.peer_identity),
                    asker.as_ref(),
                )
                .waiting_on(record, left_at(&record.peer_destination))
            }),
    );
    let inbound = match cx.app.mesh.inbound_store() {
        Some(store) => match store.list(now) {
            Ok(records) => records,
            Err(err) if list == PendingList::Asked => {
                debug!(
                    "inbound store unreadable while listing the questions this node asked: {}",
                    redact_hashes(&format!("{err:#}"))
                );
                Vec::new()
            }
            Err(err) => return Err(err),
        },
        None => Vec::new(),
    };
    let (mut access, mut escalated) = (Vec::new(), Vec::new());
    for record in &inbound {
        let name = name_at(&record.peer_destination, &record.peer_identity);
        match record.kind {
            InboundKind::Access => access.push(QuestionRow::access(record, name, now)),
            InboundKind::Question => escalated.push(QuestionRow::inbound(record, name, now)),
        }
    }
    Ok(core_text(render_pending(
        list,
        &asked,
        &escalated,
        &access,
        now,
        terminal_width(),
        !*NO_COLOR,
    )))
}

/// What `.mesh envoy answer <id>` sends to: the destination of the peer whose escalated
/// question `id` names, or the question this node asked under `id`.
pub(crate) enum Answering {
    Peer(String),
    OwnQuestion(Box<Correlation>),
    /// A message this session sent whose reply already closed it: the follow-up goes as
    /// a new message into its thread, to the session that replied.
    ClosedThread(SentThread),
}

/// `envoy answer` (`wanted` Inbound) takes the questions peers escalated and
/// `messaging follow-up` (`wanted` Outbound) the ones this node asked; each refuses the
/// other kind. The attachment is judged before anything is printed, as every attach
/// refusal promises; then the question block, so the human reads what they are
/// answering before the prompt asks for the text (a refused `--attach` therefore never
/// lands after the answer was typed); `answer_core` sends last.
pub(super) async fn answer(
    ctx: &RequestContext,
    wanted: AnswerRoute,
    rest: Option<&str>,
) -> Result<()> {
    let (group, verb) = wanted.command();
    let Some(rest) = rest.map(str::trim).filter(|rest| !rest.is_empty()) else {
        MeshOutput.usage(group, verb);
        return Ok(());
    };
    let (id, rest) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (attach, rest) = take_attach(rest, group, verb)?;
    let given = message_text(&rest);
    let runtime = live(ctx)?;
    let now = SystemTime::now();
    ctx.app.mesh.sweep_expired_pending(now);
    let closed = if wanted == AnswerRoute::Outbound {
        closed_follow_up_ids(&ctx.app)
    } else {
        Vec::new()
    };
    let id = &pending_id_among(ctx, id, now, closed)?;
    let inbound = match ctx.app.mesh.inbound_store() {
        Some(store) => store.get(id)?,
        None => None,
    };
    let outbound = ctx.app.mesh.correlations().get(id);
    let route = answer_route(inbound.is_some(), outbound.is_some());
    let (row, answering, who) = match (route, inbound, outbound) {
        (AnswerRoute::Inbound, Some(record), _) if !record.is_expired(now) => {
            if record.kind == InboundKind::Access {
                return Err(access_not_a_question(id));
            }
            if wanted != AnswerRoute::Inbound {
                return Err(escalated_not_asked(id));
            }
            if attach.is_some() {
                ctx.app.mesh.refuse_held_by_envoy(id)?;
            }
            let name = ctx
                .app
                .mesh
                .who(&record.peer_identity, &record.peer_destination);
            (
                Some(QuestionRow::inbound(&record, name.clone(), now)),
                Answering::Peer(record.peer_destination),
                name,
            )
        }
        (AnswerRoute::Outbound, _, Some(_)) if wanted != AnswerRoute::Outbound => {
            return Err(asked_not_escalated(id));
        }
        (AnswerRoute::Outbound, _, Some(_)) | (_, None, None)
            if wanted == AnswerRoute::Outbound =>
        {
            let (answering, name) = follow_up_route(&ctx.app, id, now)?;
            let row = match &answering {
                Answering::OwnQuestion(correlation) => {
                    Some(QuestionRow::outbound(&correlation.record, name.clone()))
                }
                _ => None,
            };
            (row, answering, name)
        }
        _ => {
            return Err(asked_elsewhere(&ctx.app, id, now).unwrap_or_else(|| no_open_question(id)));
        }
    };
    let attachment = prepared_attachment(ctx, attach, &runtime)?;
    if let Some(row) = &row {
        MeshOutput.say(render_question_block(
            row,
            now,
            terminal_width(),
            !*NO_COLOR,
        ));
    }
    let text = match given {
        Some(text) => text.to_string(),
        None => match prompt_answer_text(wanted, id)? {
            Some(text) => text,
            None => {
                MeshOutput.say(nothing_sent(wanted, id));
                return Ok(());
            }
        },
    };
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_skipping_empty_plain(
        answer_core(&cx, id, answering, &who, &text, attachment, Consent::Yes).await?,
    );
    Ok(())
}

/// Sends `text` as the answer `answering` names, under the question `id`, to the session
/// `who` names. Each route says where the text goes, and what file travels with it, before
/// the send; an attached answer to a question the envoy holds is refused before that.
pub(crate) async fn answer_core(
    cx: &CoreCx<'_>,
    id: &str,
    answering: Answering,
    who: &str,
    text: &str,
    attachment: Option<Attachment>,
    consent: Consent,
) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let runtime = live_runtime(cx.app)?;
    // A reply to a swept session is asked for by the send but not retried as a first
    // contact; only a verb that asked for the session first does that.
    let first_contact = false;
    let line = match answering {
        Answering::Peer(destination) => {
            if attachment.is_some() {
                cx.app.mesh.refuse_held_by_envoy(id)?;
            }
            MeshOutput.say(sending_notice(who, &destination));
            if let Some(attachment) = &attachment {
                out_path_text(&attaching_notice(attachment, &destination));
            }
            result_follows();
            match attachment {
                Some(attachment) => {
                    cx.app
                        .mesh
                        .answer_inbound_with_file(id, text, attachment.part)
                        .await?;
                }
                None => cx.app.mesh.answer_inbound(id, text).await?,
            }
            answered_line(id)
        }
        Answering::OwnQuestion(correlation) => {
            let destination = &correlation.record.peer_destination;
            MeshOutput.say(follow_up_notice(who, destination));
            if let Some(attachment) = &attachment {
                out_path_text(&attaching_notice(attachment, destination));
            }
            result_follows();
            let out = outbound_answer(
                &correlation,
                text,
                parts_of(attachment),
                &runtime.part_limits(),
            )?;
            let outcome = runtime
                .send_peer_lending_reference(destination, &out, first_contact, None)
                .await
                .map_err(|err| quoted_send_failure(err, who))?;
            own_reply_sent_line(&outcome, destination, who, id, SystemTime::now())
        }
        Answering::ClosedThread(sent) => {
            let destination = &sent.destination;
            MeshOutput.say(follow_up_notice(who, destination));
            if let Some(attachment) = &attachment {
                out_path_text(&attaching_notice(attachment, destination));
            }
            result_follows();
            let out = OutboundPeer::with_parts(
                PeerKind::Message,
                text,
                None,
                None,
                None,
                parts_of(attachment),
                &runtime.part_limits(),
            )?
            .with_thread(Some(sent.thread.clone()))?;
            let (sent_out, ()) = cx
                .app
                .mesh
                .send_tracked(
                    &runtime,
                    ForegroundLending { first_contact },
                    TrackedSend {
                        open: Some(TrackedOpen::Message {
                            destination,
                            identity: &sent.identity,
                        }),
                        sent_by: SentBy::Human,
                        to: destination,
                        out: &out,
                        thread: Some(&sent.thread),
                    },
                    |_| (),
                    |()| {
                        sent.inferred.then_some((
                            sent.thread.as_str(),
                            destination.as_str(),
                            sent.identity.clone(),
                        ))
                    },
                )
                .await?;
            let outcome = match sent_out {
                Ok(outcome) => outcome,
                Err(err) => return Err(quoted_send_failure(err, who)),
            };
            thread_follow_up_line(&outcome, destination, who, &sent.thread, SystemTime::now())
        }
    };
    Ok(core_text(line))
}

/// A message this session sent whose reply closed it, as a follow-up continues it: the
/// thread it opened and the session that replied in it. `inferred` marks a session read
/// from the one reply in the thread rather than kept when the message went out, so it is
/// kept only once a follow-up reaches it.
pub(crate) struct SentThread {
    thread: String,
    destination: String,
    identity: String,
    inferred: bool,
}

/// The thread `id` names when this session sent it and a reply already closed it, and
/// the session a follow-up goes to. `id` is the thread itself, which is the id of the
/// message that opened it, or the id of a message the inbox holds in that thread, or the
/// id that message replied to. The session is the recipient kept for the thread when the
/// message went out. A thread sent before recipients were kept falls back to the one
/// session that replied in it, marked `inferred` and not yet kept; with no reply in the
/// inbox or replies from several sessions it is refused. `None` for a thread another
/// session sent, or one a session on the other side started.
fn closed_sent_thread(app: &AppState, id: &str) -> Option<Result<SentThread>> {
    let sent = app.mesh.sent_threads()?;
    let thread = if sent.was_sent(id) {
        id.to_string()
    } else {
        app.mesh
            .peer_inbox()
            .newest(|message| {
                !message.source_destination.is_empty()
                    && (message.message_id == id || message.in_reply_to.as_deref() == Some(id))
                    && sent.was_sent(message.thread())
            })?
            .thread()
            .to_string()
    };
    if let Some(recipient) = sent.recipient(&thread) {
        return Some(Ok(SentThread {
            thread: recipient.thread,
            destination: recipient.destination,
            identity: recipient.identity,
            inferred: false,
        }));
    }
    let mut repliers: Vec<(String, String)> = Vec::new();
    app.mesh.peer_inbox().newest(|message| {
        if message.kind == PeerKind::Reply
            && !message.source_destination.is_empty()
            && message.thread() == thread
            && !repliers.iter().any(|(destination, _)| {
                destination.eq_ignore_ascii_case(&message.source_destination)
            })
        {
            repliers.push((
                message.source_destination.clone(),
                message.source_identity.clone(),
            ));
        }
        false
    });
    let before = NoticeText::default()
        .frame("Message ")
        .peer(short(&thread))
        .frame(" was sent before this session kept where each message went, and ");
    Some(match repliers.as_slice() {
        [(destination, identity)] => Ok(SentThread {
            thread,
            destination: destination.clone(),
            identity: identity.clone(),
            inferred: true,
        }),
        [] => Err(QuotingError::wrap(before.frame(
            "no reply in its thread is in the inbox to say which session to follow up with. `.mesh messaging inbox` shows what came back; `.mesh messaging send <session> \"text\"` starts a new conversation.",
        ))),
        several => Err(QuotingError::wrap(before.frame(format!(
            "{} sessions replied in its thread, so a follow-up has no one session to go to. `.mesh messaging inbox` shows who answered; `.mesh messaging send <session> \"text\"` starts a new conversation with the one you mean.",
            several.len()
        )))),
    })
}

/// The ids `messaging follow-up` takes for a message this session sent whose reply
/// already closed it: each sent thread, and the ids of the messages the inbox holds in
/// those threads.
fn closed_follow_up_ids(app: &AppState) -> Vec<String> {
    let Some(sent) = app.mesh.sent_threads() else {
        return Vec::new();
    };
    let mut ids = sent.sent();
    app.mesh.peer_inbox().newest(|message| {
        if !message.source_destination.is_empty() && sent.was_sent(message.thread()) {
            ids.push(message.message_id.clone());
        }
        false
    });
    ids
}

/// The refusal for a follow-up whose id names nothing this session sent or asked.
fn no_open_follow_up(id: &str) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .frame("Nothing you asked or sent has id ")
            .peer(id)
            .frame(". `.mesh messaging sent` lists what is still open, and `.mesh messaging inbox` shows the thread a reply came in."),
    )
}

/// Where a follow-up on `id`, a question or message this session sent, goes and the
/// name of the session it goes to, as `.mesh messaging follow-up` routes it: the open
/// question, else the thread a reply closed.
pub(crate) fn follow_up_route(
    app: &AppState,
    id: &str,
    now: SystemTime,
) -> Result<(Answering, String)> {
    if let Some(correlation) = app.mesh.correlations().get(id) {
        let who = app.mesh.who(
            &correlation.record.peer_identity,
            &correlation.record.peer_destination,
        );
        return Ok((Answering::OwnQuestion(Box::new(correlation)), who));
    }
    match closed_sent_thread(app, id) {
        Some(Ok(sent)) => {
            let who = app.mesh.who(&sent.identity, &sent.destination);
            Ok((Answering::ClosedThread(sent), who))
        }
        Some(Err(refusal)) => Err(refusal),
        None => Err(asked_elsewhere(app, id, now).unwrap_or_else(|| no_open_follow_up(id))),
    }
}

/// The line a follow-up on a message whose reply already closed it ends with: the new
/// message went into that message's thread, where its reply lands too; when the session
/// had gone, the propagation node holds it, as `own_reply_sent_line` says.
pub(super) fn thread_follow_up_line(
    outcome: &SendOutcome,
    destination: &str,
    name: &str,
    thread: &str,
    now: SystemTime,
) -> NoticeText {
    let line = NoticeText::from_template(
        "Sent {sent} to {name}{hash} in thread {thread} ({route}); its reply lands in that thread, and `.mesh messaging inbox` shows it.",
        &[
            ("sent", short(&outcome.id)),
            ("hash", &hash_after(name, destination)),
            ("route", &route_text(outcome.via)),
        ],
        &[("name", name), ("thread", short(thread))],
    );
    match outcome.departed {
        Some(departed) => line.frame(" ").peer(name).frame(format!(
            "{}{HELD_REPLY_FOR_DEPARTED}. {SEE_WHEN_IT_IS_BACK}",
            departed.status(now)
        )),
        None => line,
    }
}

/// `reply_sent_line` for a follow-up on this node's own question, saying, when the peer
/// had gone, that the propagation node holds it for the session that asked. `name` is how
/// the session goes by here, quoted as it stands.
fn own_reply_sent_line(
    outcome: &SendOutcome,
    destination: &str,
    name: &str,
    id: &str,
    now: SystemTime,
) -> NoticeText {
    let line = reply_sent_line(&outcome.id, destination, name, id, &route_text(outcome.via));
    match outcome.departed {
        Some(departed) => line.frame(" ").peer(name).frame(format!(
            "{}{HELD_REPLY_FOR_DEPARTED}. {SEE_WHEN_IT_IS_BACK}",
            departed.status(now)
        )),
        None => line,
    }
}

/// The id a peer chose for its question is quoted as it stands.
fn answered_line(id: &str) -> NoticeText {
    NoticeText::from_template("Answered {id}.", &[], &[("id", short(id))])
}

/// The line a reply into one of this node's own questions ends with, the question's id
/// quoted as `.mesh messaging sent` lists it.
pub(super) fn reply_sent_line(
    sent: &str,
    destination: &str,
    name: &str,
    id: &str,
    route: &str,
) -> NoticeText {
    NoticeText::from_template(
        "Sent {sent} to {name}{hash} as a reply to {id} ({route}).",
        &[
            ("sent", short(sent)),
            ("hash", &hash_after(name, destination)),
            ("route", route),
        ],
        &[("name", name), ("id", short(id))],
    )
}

/// The human's reply into one of this node's own open questions, in that question's
/// thread, worded as answered like a reply from `answer_inbound`.
fn outbound_answer(
    correlation: &Correlation,
    text: &str,
    parts: Vec<RawPart>,
    limits: &PartLimits,
) -> Result<OutboundPeer> {
    let record = &correlation.record;
    Ok(OutboundPeer::with_parts(
        PeerKind::Reply,
        text,
        None,
        Some(&record.id),
        None,
        parts,
        limits,
    )?
    .with_thread(Some(record.thread.clone()))?
    .with_disposition(Disposition::Answered, None))
}

/// `.mesh envoy dismiss`: closes an escalated question without answering it. The asker hears
/// a `refused` reply saying the human declined, or nothing with `--silent`; `--all`
/// closes every open question at once and leaves access requests to `files grant`/`files refuse`.
pub(super) async fn dismiss(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest.map(str::trim).filter(|rest| !rest.is_empty()) else {
        MeshOutput.usage("envoy", "dismiss");
        return Ok(());
    };
    let args = parse_mutation_args(rest, "envoy", "dismiss")?;
    if args.all {
        if let Some(token) = args.positional.first() {
            return Err(unexpected(token, "envoy", "dismiss"));
        }
        refuse_yes_with_dry_run(args.yes, args.dry_run, "envoy", "dismiss")?;
        return dismiss_all(ctx, args.silent, args.yes, args.dry_run).await;
    }
    if args.yes || args.dry_run {
        bail!(
            "`--yes` and `--dry-run` go with `--all`; pass it or drop them. {}",
            render_verb_help("envoy", "dismiss")
        );
    }
    let Some(id) = args.positional.first() else {
        bail!(
            "`.mesh envoy dismiss` takes an id or `--all`. {}",
            render_verb_help("envoy", "dismiss")
        );
    };
    dismiss_one(ctx, id, args.silent).await
}

/// Expired escalations are swept first, so an expired id reads as no question once its
/// expiry line has been pushed. The refusals come before the block, so a wrong id never
/// prints a question it then does nothing with; the block is printed before the send,
/// as `.mesh envoy answer` does. A question another process closes under the verb, in either
/// window (before the node's own lookup or between that and its take), is reported by
/// the one race sentence the node words it with.
async fn dismiss_one(ctx: &RequestContext, id: &str, silent: bool) -> Result<()> {
    live(ctx)?;
    let now = SystemTime::now();
    ctx.app.mesh.sweep_expired_pending(now);
    let record = open_escalated_question(ctx, id, now)?;
    ctx.app.mesh.refuse_dismiss_held_by_envoy(&record.id)?;
    let name = ctx
        .app
        .mesh
        .who(&record.peer_identity, &record.peer_destination);
    MeshOutput.say(render_question_block(
        &QuestionRow::inbound(&record, name, now),
        now,
        terminal_width(),
        !*NO_COLOR,
    ));
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_skipping_empty_plain(dismiss_one_core(&cx, record, silent, Consent::Yes).await?);
    Ok(())
}

/// Closes the escalated question `record` without answering it. A hold the envoy took on
/// it since it was looked up is refused before anything is sent.
pub(crate) async fn dismiss_one_core(
    cx: &CoreCx<'_>,
    record: InboundRecord,
    silent: bool,
    consent: Consent,
) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let id = &record.id;
    cx.app.mesh.refuse_dismiss_held_by_envoy(id)?;
    let name = cx
        .app
        .mesh
        .who(&record.peer_identity, &record.peer_destination);
    if silent {
        cx.app.mesh.dismiss_inbound(id, true).await?;
        return Ok(core_text(dismissed_line(id, &name, silent)));
    }
    MeshOutput.say(declining_notice(&record.peer_destination));
    result_follows();
    cx.app.mesh.dismiss_inbound(id, false).await?;
    Ok(core_text(dismissed_line(id, &name, silent)))
}

/// The line a dismissed question ends with. The id and the asker's name are quoted as
/// they stand, since a peer chose them.
fn dismissed_line(id: &str, name: &str, silent: bool) -> NoticeText {
    let template = if silent {
        DISMISSED_SILENT_TEMPLATE
    } else {
        DISMISSED_TOLD_TEMPLATE
    };
    NoticeText::from_template(
        template,
        &[("declined", HUMAN_DECLINED)],
        &[("id", short(id)), ("name", name)],
    )
}

pub(crate) const DISMISSED_SILENT_TEMPLATE: &str =
    "Dismissed {id} without telling {name}. .mesh envoy questions shows what is still open.";
pub(crate) const DISMISSED_TOLD_TEMPLATE: &str =
    "Dismissed {id}; {name} hears that {declined}. .mesh envoy questions shows what is still open.";

/// Every open escalated question is listed first, one row each, so the person sees what
/// goes before confirming. Expired escalations are swept first, so none is listed.
async fn dismiss_all(ctx: &RequestContext, silent: bool, yes: bool, dry_run: bool) -> Result<()> {
    live(ctx)?;
    let now = SystemTime::now();
    ctx.app.mesh.sweep_expired_pending(now);
    let questions = escalated_questions(&ctx.app, now)?;
    if questions.is_empty() {
        MeshOutput.say(
            "No open questions to dismiss; `.mesh envoy questions` lists what you know about.",
        );
        return Ok(());
    }
    let confirm = dismiss_all_confirm(&ctx.app, &questions, now);
    if dry_run {
        MeshOutput.say(
            confirm
                .text()
                .clone()
                .frame("\n")
                .then(NoticeText::from(DRY_RUN_NOTHING_CHANGED)),
        );
        return Ok(());
    }
    let rows = confirm.text().render(live_prefix());
    out_path_text(&rows);
    let count = questions.len();
    let open_questions = plural(count, "open question", "open questions");
    let question = if silent {
        format!("{DISMISS_ALL_LEAD}{open_questions}{DISMISS_ALL_SILENT_TAIL}")
    } else {
        format!("{DISMISS_ALL_LEAD}{open_questions}{DISMISS_ALL_TOLD_TAIL}{HUMAN_DECLINED}.")
    };
    if !confirm_preview_or_flag(ctx.prompter.as_ref(), &rows, &question, "--yes", yes)? {
        MeshOutput.say(NOTHING_CHANGED);
        return Ok(());
    }
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    let consent = confirm.consent_for(None);
    say_outcome_skipping_empty_plain(dismiss_all_core(&cx, questions, silent, consent).await?);
    Ok(())
}

/// The open escalated questions, newest first, as `--all` lists and dismisses them.
fn escalated_questions(app: &AppState, now: SystemTime) -> Result<Vec<InboundRecord>> {
    Ok(match app.mesh.inbound_store() {
        Some(store) => store.list(now)?,
        None => Vec::new(),
    }
    .into_iter()
    .filter(|record| record.kind == InboundKind::Question)
    .collect())
}

fn open_questions_token(questions: &[InboundRecord]) -> String {
    snapshot_token(questions.iter().map(|record| record.id.as_str()))
}

/// The rows `--all` lists before it asks, with the token of the questions they show. The
/// rows carry full ids: a question id resolves by exact key, so the id a row shows is the
/// one `.mesh envoy dismiss <id>` then takes.
pub(crate) fn dismiss_all_confirm(
    app: &AppState,
    questions: &[InboundRecord],
    now: SystemTime,
) -> Confirm {
    let lines = questions.iter().map(|record| {
        let asked = match record.received_at.time() {
            Some(when) => age_text(now, when),
            None => PENDING_UNKNOWN_AGE.to_string(),
        };
        dismiss_all_row(
            &record.id,
            &app.mesh
                .who(&record.peer_identity, &record.peer_destination),
            &record.peer_destination,
            &asked,
        )
    });
    Confirm::Preview {
        token: open_questions_token(questions),
        text: joined_text(lines, "\n"),
    }
}

/// Dismisses exactly `questions`, the ones the confirmation listed, refusing unless the
/// consent carries the token of that list. The open questions are then read again and
/// the dismissal is refused while one of them was filed since the list was shown, since
/// consent was never given for it. A listed question closed since is not a refusal: its
/// turn reports it. A send that fails or a hold the envoy has on the question leaves it
/// filed and the loop goes on, and the summary names what stayed and why. A question
/// that is gone by the time its turn comes (swept or closed meanwhile) is reported by the
/// race sentence but did not stay; any other failure, a put-back that failed included,
/// counts as stayed.
pub(crate) async fn dismiss_all_core(
    cx: &CoreCx<'_>,
    questions: Vec<InboundRecord>,
    silent: bool,
    consent: Consent,
) -> Result<CoreOutcome> {
    let refusal = "This confirmation was given for other questions than these; nothing was dismissed. List them again to see what is open now.";
    if open_questions_token(&questions) != preview_token(consent)? {
        bail!(refusal);
    }
    let filed_since = escalated_questions(cx.app, SystemTime::now())?
        .iter()
        .any(|open| !questions.iter().any(|listed| listed.id == open.id));
    if filed_since {
        bail!(refusal);
    }
    let count = questions.len();
    if !silent {
        MeshOutput.say(format!(
            "{DECLINING_LEAD}{}{DECLINING_TAIL}",
            plural(count, "asker", "askers")
        ));
        result_follows();
    }
    let mut dismissed = 0;
    let mut held: Vec<String> = Vec::new();
    let mut stayed: Vec<String> = Vec::new();
    for record in &questions {
        if let Err(err) = cx.app.mesh.refuse_dismiss_held_by_envoy(&record.id) {
            out_path_text(&dismiss_failure_line(&err, live_prefix()));
            held.push(record.id.clone());
            continue;
        }
        match cx.app.mesh.dismiss_inbound(&record.id, silent).await {
            Ok(()) => dismissed += 1,
            Err(err) => {
                out_path_text(&dismiss_failure_line(&err, live_prefix()));
                if err.downcast_ref::<AlreadyClosed>().is_none() {
                    stayed.push(record.id.clone());
                }
            }
        }
    }
    let summary = dismiss_all_summary(dismissed, &held, &stayed, silent);
    Ok(core_text(summary))
}

pub(crate) const DISMISS_ALL_LEAD: &str = "Dismiss ";
pub(crate) const DISMISS_ALL_SILENT_TAIL: &str = " without telling the askers?";
pub(crate) const DISMISS_ALL_TOLD_TAIL: &str = "? Each asker hears that ";

/// One question `--all` lists before it asks, carrying the full id `.mesh envoy dismiss <id>`
/// takes. The id and the asker's name are quoted as they stand, since a peer chose them.
pub(super) fn dismiss_all_row(id: &str, name: &str, destination: &str, asked: &str) -> NoticeText {
    NoticeText::from_template(
        "  {id} . {name}{hash} . asked {asked}",
        &[("hash", &hash_after(name, destination)), ("asked", asked)],
        &[("id", id), ("name", name)],
    )
}

/// The line `--all` prints for a question it could not dismiss, with the ids the error
/// quotes kept as they stand.
fn dismiss_failure_line(err: &anyhow::Error, prefix: CommandPrefix) -> String {
    error_notice(err).render(prefix)
}

/// The `--all` summary: the count dismissed, then a clause for the questions the envoy
/// held and one for those that stayed because their asker could not be told (worded
/// with the retry, or with the silent retry when nothing was being sent), each naming
/// its ids, quoted as they stand. Each clause ends in an instruction, so the one full
/// stop is the line's.
pub(super) fn dismiss_all_summary(
    dismissed: usize,
    held: &[String],
    stayed: &[String],
    silent: bool,
) -> NoticeText {
    let ids = |ids: &[String]| {
        joined_text(
            ids.iter().map(|id| NoticeText::default().peer(id.as_str())),
            ", ",
        )
    };
    let mut summary = NoticeText::from(format!(
        "Dismissed {dismissed}; .mesh envoy questions shows what is still open"
    ));
    if !held.is_empty() {
        summary = summary
            .frame(format!(
                "; {} still being answered by the envoy: ",
                held.len()
            ))
            .then(ids(held))
            .frame(". Dismiss each with .mesh envoy dismiss <id> once its hold lapses");
    }
    if !stayed.is_empty() {
        let (head, tail) = if silent {
            (
                "stay pending",
                "Retry with .mesh envoy dismiss --all --silent",
            )
        } else {
            (
                "could not be told and stay pending",
                "Retry, or .mesh envoy dismiss --all --silent",
            )
        };
        summary = summary
            .frame(format!("; {} {head}: ", stayed.len()))
            .then(ids(stayed))
            .frame(format!(". {tail}"));
    }
    summary.frame(".")
}

/// The escalated question `id` names, whole or by prefix, or the sentence for a missing
/// one, for an access request (which `files grant` and `files refuse` decide) or for a question this
/// node asked, which only the peer's reply or its timeout closes. A row past its expiry
/// that the sweep has not yet taken out is no question, as the node reads it.
pub(super) fn open_escalated_question(
    ctx: &RequestContext,
    id: &str,
    now: SystemTime,
) -> Result<InboundRecord> {
    let id = &pending_id(ctx, id, now)?;
    let record = match ctx.app.mesh.inbound_store() {
        Some(store) => store.get(id)?,
        None => None,
    };
    match record {
        Some(record) if record.is_expired(now) => Err(no_open_question(id)),
        Some(record) if record.kind == InboundKind::Access => Err(access_not_a_question(id)),
        Some(record) => Ok(record),
        None if ctx.app.mesh.correlations().get(id).is_some() => Err(asked_by_this_node(id)),
        None => Err(asked_elsewhere(&ctx.app, id, now).unwrap_or_else(|| no_open_question(id))),
    }
}

/// The id is quoted as typed, since a peer may have chosen one that reads as a command.
pub(super) fn asked_by_this_node(id: &str) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .peer(id)
            .frame(" is a question you asked, not one escalated to you; it closes when that session replies or its timeout passes. `.mesh messaging sent` shows it until then."),
    )
}

/// The id is quoted as typed, since a peer may have chosen one that reads as a command.
pub(crate) fn no_open_question(id: &str) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .frame("No open question has id ")
            .peer(id)
            .frame(". `.mesh envoy questions` and `.mesh messaging sent` list the ones you know about."),
    )
}

/// `messaging follow-up` given a peer's escalated question; the id is quoted as typed.
fn escalated_not_asked(id: &str) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .peer(id)
            .frame(" is a question another session escalated to you, not one you asked; answer it with `.mesh envoy answer ")
            .peer(id)
            .frame(" \"<text>\"`."),
    )
}

/// `envoy answer` given a question this node asked; the id is quoted as typed.
fn asked_not_escalated(id: &str) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .peer(id)
            .frame(" is a question you asked, not one escalated to you; follow up on it with `.mesh messaging follow-up ")
            .peer(id)
            .frame(" \"<text>\"`."),
    )
}

pub(super) async fn message(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let rest = rest.unwrap_or("");
    if send_target_missing(rest) {
        return message_picked(ctx, abort_signal, rest).await;
    }
    let (yes_first, rest) = take_flag(rest, "--yes");
    let Some((target, rest)) = rest.split_once(char::is_whitespace) else {
        MeshOutput.usage("messaging", "send");
        return Ok(());
    };
    let destination = destination_hash(ctx, target)?;
    let (attach, rest) = take_attach(rest, "messaging", "send")?;
    let Some(outgoing) = parse_outgoing(&rest) else {
        MeshOutput.usage("messaging", "send");
        return Ok(());
    };
    let send = MessageSend {
        target,
        destination,
        attach,
        text: outgoing.text,
        yes: yes_first || outgoing.yes,
    };
    send_message(ctx, abort_signal, send).await
}

/// Whether a `.mesh messaging send` line leaves `<who>` off: it is empty, carries only
/// the send's flags, or its text opens with a quote. Any other first word is the target,
/// and a flag that would be refused is left for the parse to refuse.
fn send_target_missing(rest: &str) -> bool {
    let (_, rest) = take_flag(rest, "--yes");
    if !(rest.is_empty() || rest.starts_with('"') || rest.starts_with("--")) {
        return false;
    }
    let Ok((_, rest)) = take_attach(rest, "messaging", "send") else {
        return false;
    };
    let (_, rest) = take_flag(&rest, "--yes");
    rest.is_empty() || rest.starts_with('"')
}

/// `.mesh messaging send` with `<who>` picked: the line is read as if the hash stood in
/// front of it, and a text it lacks is asked for and sent as typed, so no quote in it is
/// read as line syntax.
async fn message_picked(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: &str,
) -> Result<()> {
    let Some(target) = pick_missing(
        ctx,
        "messaging",
        "send",
        "Send to which session?",
        contactable_choices,
    )?
    else {
        return Ok(());
    };
    let destination = destination_hash(ctx, &target)?;
    let (attach, rest) = take_attach(rest, "messaging", "send")?;
    let typed;
    let (text, yes) = match parse_outgoing(&rest) {
        Some(outgoing) => (outgoing.text, outgoing.yes),
        None => {
            let Some(answer) = typed_answer(ctx, "messaging", "send", "Text to send:")? else {
                return Ok(());
            };
            typed = answer;
            (typed.as_str(), take_flag(&rest, "--yes").0)
        }
    };
    let send = MessageSend {
        target: &target,
        destination,
        attach,
        text,
        yes,
    };
    send_message(ctx, abort_signal, send).await
}

/// A `.mesh messaging send` read off the line: `target` as typed, for the failure line.
struct MessageSend<'a> {
    target: &'a str,
    destination: String,
    attach: Option<AttachArgs>,
    text: &'a str,
    yes: bool,
}

async fn send_message(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    send: MessageSend<'_>,
) -> Result<()> {
    let MessageSend {
        target,
        destination,
        attach,
        text,
        yes,
    } = send;
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    let Some((confirm, mut message)) =
        prepare_message(&cx, target, &destination, text, |runtime| {
            prepared_attachment(ctx, attach, runtime)
        })
        .await?
    else {
        return Ok(());
    };
    let preview = confirm.text().render(live_prefix());
    for line in std::mem::take(&mut message.preview) {
        MeshOutput.say(line);
    }
    if !confirm_preview_or_flag(ctx.prompter.as_ref(), &preview, "Send it?", "--yes", yes)? {
        MeshOutput.say("Nothing was sent.");
        return Ok(());
    }
    say_outcome_skipping_empty_plain(message_core(&cx, message.take_send(), Consent::Yes).await?);
    Ok(())
}

/// The lines `.mesh messaging send` shows before it asks: where the text goes, then the
/// file that travels with it, whose line is printed byte for byte since it names a path.
fn send_preview(
    name: &str,
    destination: &str,
    trust: &str,
    attachment: Option<&Attachment>,
) -> Vec<NoticeText> {
    let mut lines = vec![send_confirmation(name, destination, trust)];
    if let Some(attachment) = attachment {
        lines.push(NoticeText::default().peer(attaching_notice(attachment, destination)));
    }
    lines
}

pub(crate) fn message_confirm(preview: &[NoticeText]) -> Confirm {
    Confirm::YesNo(joined_text(preview.iter().cloned(), "\n"))
}

/// What `message_core` sends: the text and its attachment, and the session it goes to,
/// as the human typed it and as the mesh resolved it.
pub(crate) struct MessageToSend<'a> {
    pub(crate) target: &'a str,
    pub(crate) destination: &'a str,
    pub(crate) identity: &'a str,
    /// This verb asked the mesh for the session's path first, so the send may retry it as
    /// a first contact.
    pub(crate) first_contact: bool,
    pub(crate) text: &'a str,
    pub(crate) attachment: Option<Attachment>,
}

/// A message `prepare_message` readied, owned, for `message_core` once the human agrees.
pub(crate) struct PreparedMessage {
    target: String,
    destination: String,
    identity: String,
    first_contact: bool,
    text: String,
    attachment: Option<Attachment>,
    /// The lines the question is made of, for a caller that prints them before it asks.
    preview: Vec<NoticeText>,
}

impl PreparedMessage {
    /// Hands the attachment over, so a second call sends none.
    pub(crate) fn take_send(&mut self) -> MessageToSend<'_> {
        MessageToSend {
            attachment: self.attachment.take(),
            target: &self.target,
            destination: &self.destination,
            identity: &self.identity,
            first_contact: self.first_contact,
            text: &self.text,
        }
    }
}

/// What `.mesh messaging send` runs before it asks: the pre-flight on the session at
/// `destination` (typed as `target`), then the question and the message that sends `text`
/// there. `attachment` is read only once the peer is known, so a bad path never shows
/// before the peer's refusal. `None` when Ctrl-C ended the wait for an unheard one.
pub(crate) async fn prepare_message(
    cx: &CoreCx<'_>,
    target: &str,
    destination: &str,
    text: &str,
    attachment: impl FnOnce(&MeshRuntime) -> Result<Option<Attachment>>,
) -> Result<Option<(Confirm, PreparedMessage)>> {
    let runtime = live_runtime(cx.app)?;
    let Some(Contact { peer, asked }) =
        peer_for_contact(&runtime, destination, MESSAGE_REFUSAL_TAIL, cx.abort).await?
    else {
        return Ok(None);
    };
    let attachment = attachment(&runtime)?;
    let trust = runtime.trust();
    let name = runtime.who_at(destination).to_string();
    let lines = send_preview(
        &name,
        destination,
        trust_label(
            trust.authorize(&peer.identity_hash, destination),
            trust.identity_standing(&peer.identity_hash),
        ),
        attachment.as_ref(),
    );
    let confirm = message_confirm(&lines);
    let message = PreparedMessage {
        target: target.to_string(),
        destination: destination.to_string(),
        identity: peer.identity_hash,
        first_contact: asked,
        text: text.to_string(),
        attachment,
        preview: lines,
    };
    Ok(Some((confirm, message)))
}

/// The warning for a send or a failed fetch to the session at `destination`, named `name`,
/// while it still holds this session's reply code, `tail` saying what follows from that;
/// `None` with no reply code waiting. A send reads it after it went, since an answer from
/// the session clears it.
pub(super) fn reply_code_waiting_warning(
    runtime: &MeshRuntime,
    destination: &str,
    name: &str,
    tail: String,
) -> Option<NoticeText> {
    runtime.pending_connect(destination)?;
    Some(
        NoticeText::default()
            .peer(with_hash(name, destination))
            .frame(tail),
    )
}

/// What follows the session's name in the note a send that failed with `err` carries
/// while the session still holds your reply code. The REPL and the tools both read it
/// here, so a refusal reads the same from either. It lives outside `crate::mesh`, whose
/// source may name the access refusal code only where a reply is matched.
pub(crate) fn reply_code_failure_tail(err: &SendError) -> String {
    match err {
        SendError::Declined(decline) if decline.kind() == DeclineKind::Refused => {
            reply_code_refused_tail()
        }
        SendError::Refused(RefusalCode::NoAccess | RefusalCode::NoIdentity) => {
            reply_code_refused_tail()
        }
        _ => reply_code_waiting_tail(),
    }
}

pub(crate) async fn message_core(
    cx: &CoreCx<'_>,
    message: MessageToSend<'_>,
    consent: Consent,
) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let runtime = live_runtime(cx.app)?;
    let MessageToSend {
        target,
        destination,
        identity,
        first_contact,
        text,
        attachment,
    } = message;
    let out = OutboundPeer::with_parts(
        PeerKind::Message,
        text,
        None,
        None,
        None,
        parts_of(attachment),
        &runtime.part_limits(),
    )?;
    let who = runtime.who_at(destination);
    let name = who.to_string();
    let (sent, ()) = cx
        .app
        .mesh
        .send_tracked(
            &runtime,
            ForegroundLending { first_contact },
            TrackedSend {
                open: Some(TrackedOpen::Message {
                    destination,
                    identity,
                }),
                sent_by: SentBy::Human,
                to: destination,
                out: &out,
                thread: Some(&out.id),
            },
            |_| (),
            |()| Some((out.id.as_str(), destination, identity.to_string())),
        )
        .await?;
    let outcome = match sent {
        Ok(outcome) => outcome,
        Err(err) => {
            let tail = err
                .downcast_ref::<SendError>()
                .map_or_else(reply_code_waiting_tail, reply_code_failure_tail);
            let note = reply_code_waiting_warning(&runtime, destination, &name, tail);
            let failure = message_send_failure(err, &name, destination, target);
            // A core prints nothing, so the note rides on the error as its last line.
            return Err(match note {
                Some(note) => QuotingError::trailed_by(failure, note),
                None => failure,
            });
        }
    };
    // A delivery over a link was the session answering, which ends the wait.
    let warnings = match outcome.via {
        PeerVia::Direct => Vec::new(),
        PeerVia::StoreAndForward => {
            reply_code_waiting_warning(&runtime, destination, &name, reply_code_waiting_tail())
                .into_iter()
                .collect()
        }
    };
    Ok(CoreOutcome {
        text: sent_line(&outcome, destination, &name, &who.user, SystemTime::now()),
        warnings,
    })
}

/// The line `.mesh messaging send` ends with: where the message went, or, for a peer that had
/// gone, that the propagation node holds it and for whom. `name` is how the session goes by
/// here and `user` how its user does, each quoted as it stands.
pub(super) fn sent_line(
    outcome: &SendOutcome,
    destination: &str,
    name: &str,
    user: &str,
    now: SystemTime,
) -> NoticeText {
    match outcome.departed {
        Some(departed) => NoticeText::from_template(
            "Sent {sent} to {name}{hash}: ",
            &[
                ("sent", short(&outcome.id)),
                ("hash", &hash_after(name, destination)),
            ],
            &[("name", name)],
        )
        .peer(name)
        .frame(format!("{}{HELD_FOR_DEPARTED}", departed.status(now)))
        .peer(user)
        .frame(format!("{HELD_FOR_DEPARTED_END}. {SEE_WHEN_IT_IS_BACK}")),
        None => NoticeText::from_template(
            "Sent {sent} to {name} ({hash}{route}).",
            &[
                ("sent", short(&outcome.id)),
                (
                    "hash",
                    &if hash_after(name, destination).is_empty() {
                        String::new()
                    } else {
                        format!("{}, ", short(destination))
                    },
                ),
                ("route", &route_text(outcome.via)),
            ],
            &[("name", name)],
        ),
    }
}

/// The next step after a message held for a peer that had gone.
const SEE_WHEN_IT_IS_BACK: &str = ".mesh people list shows when it is seen again.";

/// The line `.mesh messaging send` shows before it asks to send, with the name the peer goes
/// by here quoted as it stands.
pub(super) fn send_confirmation(name: &str, destination: &str, trust: &str) -> NoticeText {
    NoticeText::from_template(
        "This sends your text to {name} ({hash}trust: {trust}) over the mesh.",
        &[
            (
                "hash",
                &if hash_after(name, destination).is_empty() {
                    String::new()
                } else {
                    format!("{}, ", short(destination))
                },
            ),
            ("trust", trust),
        ],
        &[("name", name)],
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttachForm {
    Inline,
    Reference,
}

pub(crate) struct Attachment {
    pub(crate) part: RawPart,
    pub(crate) name: String,
    pub(crate) size: u64,
    pub(crate) form: AttachForm,
}

fn prepared_attachment(
    ctx: &RequestContext,
    args: Option<AttachArgs>,
    runtime: &MeshRuntime,
) -> Result<Option<Attachment>> {
    args.map(|args| {
        attachment(
            &ctx.app,
            &args.path,
            args.force,
            &runtime.part_limits(),
            runtime.serving().serving_limit(),
        )
    })
    .transpose()
}

/// The file at `path_text` as `--attach` carries it on an answer, `--force` left to the
/// command line.
pub(crate) fn answer_attachment(app: &AppState, path_text: &str) -> Result<Attachment> {
    let runtime = live_runtime(app)?;
    attachment(
        app,
        path_text,
        false,
        &runtime.part_limits(),
        runtime.serving().serving_limit(),
    )
}

fn parts_of(attachment: Option<Attachment>) -> Vec<RawPart> {
    attachment
        .map(|attachment| vec![attachment.part])
        .unwrap_or_default()
}

/// The file at `path_text` under the share root, read as a file part: inline up to the
/// node's inline limit, by reference above it. Inline, the share rules are not consulted
/// since the human named the file, but the directories nothing serves out of still
/// refuse, and the built-in deny refuses until `--force` says the name was meant; the
/// checks run in the order `.mesh files allow` judges a pattern: the text alone, the protected
/// directories, the disk, then the built-in deny. By reference the peer's fetch delivers
/// the file, so one the serving side would refuse (by size, by a rule the one-off grant
/// never lifts, or because the share list was refused at load) is refused here rather
/// than sent as a dead reference.
pub(crate) fn attachment(
    app: &AppState,
    path_text: &str,
    force: bool,
    limits: &PartLimits,
    serving_limit: u64,
) -> Result<Attachment> {
    let Some((root, locations)) = share_locations_of(app) else {
        bail!(SHARE_ROOT_UNKNOWN);
    };
    let shown = shown_pattern(path_text);
    if Path::new(path_text).is_absolute() || path_text.starts_with('/') || path_text.contains('\\')
    {
        return Err(QuotingError::wrap(
            NoticeText::default()
                .frame("`--attach` takes a path relative to ")
                .peer(root.display().to_string())
                .frame(", as `.mesh files allow` does; '")
                .peer(shown)
                .frame("' is not one."),
        ));
    }
    if let Err(invalid) = WirePath::parse(path_text) {
        return Err(attach_path_error(
            &shown,
            format!(
                " is not a path the mesh carries (rule `{}`), so it cannot travel as a file part; rename or move the file and attach it again.",
                invalid.rule
            ),
        ));
    }
    let (set, _warning) = ShareSet::load_quietly(locations);
    if let Some(head) = set.protected_head(path_text) {
        bail!(never_sent_sentence(path_text, &head));
    }
    let file_path = root.join(path_text);
    let metadata = match fs::symlink_metadata(&file_path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Err(attach_path_error(
                &shown,
                NoticeText::default()
                    .frame(" is not under ")
                    .peer(root.display().to_string())
                    .frame("; nothing was sent."),
            ));
        }
        Err(err) => {
            return Err(err)
                .with_context(|| format!("Failed to read metadata of '{}'", file_path.display()));
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(QuotingError::wrap(
            NoticeText::default()
                .frame("'")
                .peer(shown)
                .frame("' is a symlink; attach the file it points to instead."),
        ));
    }
    if metadata.is_dir() {
        return Err(attach_path_error(
            &shown,
            " is a directory; attach one file.",
        ));
    }
    if !metadata.is_file() {
        return Err(attach_path_error(&shown, " is not a regular file."));
    }
    let (file, metadata) = open_attachment(&file_path)?;
    if !metadata.is_file() {
        return Err(attach_path_error(&shown, " is not a regular file."));
    }
    let canonical = canonicalize(&root)
        .and_then(|canonical_root| {
            let canonical = canonicalize(&file_path)?;
            Ok(canonical.starts_with(canonical_root).then_some(canonical))
        })
        .ok()
        .flatten();
    let Some(canonical) = canonical else {
        return Err(attach_path_error(
            &shown,
            NoticeText::default()
                .frame(" lies outside ")
                .peer(root.display().to_string())
                .frame(" once its symlinks are followed; nothing was sent."),
        ));
    };
    if !opened_the_judged_file(&metadata, &canonical) {
        return Err(attach_path_error(
            &shown,
            " changed while it was being read; nothing was sent.",
        ));
    }
    let case_insensitive = root_case_of(app, &root)?.unwrap_or(false);
    match (set.builtin_denies(path_text, case_insensitive)?, force) {
        (Some(BuiltinHit::ByText), false) => {
            return Err(attach_path_error(
                &shown,
                " is under the built-in deny (secret-looking name); `--force` attaches it anyway, since you named it.",
            ));
        }
        (Some(BuiltinHit::ByText), true) | (None, false) => {}
        (Some(BuiltinHit::ByResolution { resolved }), _) => {
            return Err(attach_path_error(
                &shown,
                NoticeText::default()
                    .frame(" resolves to `")
                    .peer(shown_pattern(&resolved))
                    .frame("`, which the built-in deny names; attach that file by its own name with `--force` if you mean it."),
            ));
        }
        (Some(BuiltinHit::LinkNamedLikeASecret { resolved }), _) => {
            let resolved = shown_pattern(&resolved);
            return Err(attach_path_error(
                &shown,
                NoticeText::default()
                    .frame(" is a symlink to `")
                    .peer(resolved.clone())
                    .frame("`, which the built-in deny does not name; attach `")
                    .peer(resolved)
                    .frame("` by that name; nothing was sent."),
            ));
        }
        (Some(BuiltinHit::UnresolvableLink), _) => {
            return Err(attach_path_error(
                &shown,
                " is reached through a symlink to nothing, so it cannot be sent; nothing was sent.",
            ));
        }
        (None, true) => {
            return Err(attach_path_error(
                &shown,
                " is not under the built-in deny, so there is nothing for `--force` to lift; drop `--force`.",
            ));
        }
    }
    let size = metadata.len();
    if size == 0 {
        return Err(attach_path_error(&shown, " is empty; nothing to attach."));
    }
    let name = path_text.to_string();
    if size <= limits.inline_max_bytes {
        let mut bytes = Vec::with_capacity(size as usize);
        (&file)
            .read_to_end(&mut bytes)
            .with_context(|| format!("Failed to read '{}'", file_path.display()))?;
        let size = bytes.len() as u64;
        return Ok(Attachment {
            part: RawPart::File {
                name: name.clone(),
                size,
                sha256: Sha256::digest(&bytes).into(),
                bytes: Some(bytes),
                reference: None,
            },
            name,
            size,
            form: AttachForm::Inline,
        });
    }
    if size > serving_limit {
        return Err(attach_path_error(
            &shown,
            format!(
                " is {} and you serve at most {serving_limit} bytes by reference; nothing was sent.",
                human_size(size)
            ),
        ));
    }
    if let Some(refusal) = set.refusal() {
        return Err(refused_at_load(refusal, " Nothing was sent."));
    }
    if let Some(reason) = set
        .verdict_for(&PeerRef::unscoped(), path_text, case_insensitive)?
        .and_then(|(verdict, _)| unserved_reason(verdict))
    {
        return Err(attach_path_error(
            &shown,
            format!(
                " would travel as a reference, which you would not serve ({reason}); lift the rule first; nothing was sent."
            ),
        ));
    }
    let mut hasher = Sha256::new();
    std::io::copy(&mut std::io::BufReader::new(file), &mut hasher)
        .with_context(|| format!("Failed to read '{}'", file_path.display()))?;
    Ok(Attachment {
        part: RawPart::File {
            name: name.clone(),
            size,
            sha256: hasher.finalize().into(),
            bytes: None,
            reference: Some(name.clone()),
        },
        name,
        size,
        form: AttachForm::Reference,
    })
}

/// An `--attach` error that opens with the path the human typed, quoted as typed; the
/// rest follows the prefix but for any quoted runs of its own.
pub(super) fn attach_path_error(shown: &str, rest: impl Into<NoticeText>) -> anyhow::Error {
    QuotingError::wrap(
        NoticeText::default()
            .frame("`")
            .peer(shown)
            .frame("`")
            .then(rest.into()),
    )
}

/// `path` opened for reading, with the metadata of that very handle, so what is sized,
/// hashed and sent is one file. On unix the open never follows a final symlink, so a link
/// swapped in after `attachment` judged the path is refused rather than read.
fn open_attachment(path: &Path) -> Result<(fs::File, fs::Metadata)> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options
        .open(path)
        .with_context(|| format!("Failed to read '{}'", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("Failed to read metadata of '{}'", path.display()))?;
    Ok((file, metadata))
}

/// Whether the handle `attachment` opened is the file at `canonical`, the one the root
/// boundary was judged on, so a file swapped between the open and that judgement is not
/// sent on the other's verdict.
#[cfg(unix)]
fn opened_the_judged_file(opened: &fs::Metadata, canonical: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    fs::metadata(canonical)
        .is_ok_and(|judged| (judged.dev(), judged.ino()) == (opened.dev(), opened.ino()))
}

#[cfg(not(unix))]
fn opened_the_judged_file(_opened: &fs::Metadata, _canonical: &Path) -> bool {
    true
}

pub(super) fn attaching_notice(attachment: &Attachment, destination: &str) -> String {
    let shown = shown_pattern(&attachment.name);
    let size = human_size(attachment.size);
    match attachment.form {
        AttachForm::Inline => format!("Attaching `{shown}` ({size}) inline."),
        AttachForm::Reference => format!(
            "Attaching `{shown}` ({size}) as a reference; {} may fetch it once within {}m.",
            short(destination),
            DEFAULT_GRANT_TTL.as_secs() / 60
        ),
    }
}

pub(super) async fn broadcast(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(outgoing) = rest.and_then(parse_outgoing) else {
        MeshOutput.usage("messaging", "broadcast");
        return Ok(());
    };
    live(ctx)?;
    let notice = out_text_shown(&broadcast_confirm().text().plain());
    if !confirm_preview_or_flag(
        ctx.prompter.as_ref(),
        &notice,
        "Send the bulletin?",
        "--yes",
        outgoing.yes,
    )? {
        out_text("Nothing was sent.");
        return Ok(());
    }
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_skipping_empty_plain(broadcast_core(&cx, outgoing.text, Consent::Yes).await?);
    Ok(())
}

pub(crate) fn broadcast_confirm() -> Confirm {
    Confirm::YesNo(BROADCAST_NOTICE.into())
}

pub(crate) async fn broadcast_core(
    cx: &CoreCx<'_>,
    text: &str,
    consent: Consent,
) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let runtime = live_runtime(cx.app)?;
    let out = OutboundPeer::new(PeerKind::Bulletin, text, None, None, None)?;
    let outcome = runtime.broadcast(&out).await?;
    let namer = runtime.namer();
    let who = |destination: &str| {
        namer
            .who(runtime.identity_at(destination).as_deref(), destination)
            .to_string()
    };
    Ok(core_text(render_broadcast(&outcome, who)))
}

pub(super) async fn sync(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    parse_args(rest, &[], "messaging", "sync")?;
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_skipping_empty_plain(sync_core(&cx, Consent::Yes).await?);
    Ok(())
}

/// The automatic sync runs on the idle-time driver's interval; this runs one now. A
/// fetch already running, here or in another process of this identity, is reported and
/// left to finish rather than treated as a failure. With several configured propagation
/// nodes on file it asks each of them in turn, and a node that fails does not keep the
/// next from being asked. Each node's line is printed as its fetch ends, so the text
/// comes back empty unless the sync was interrupted.
pub(crate) async fn sync_core(cx: &CoreCx<'_>, consent: Consent) -> Result<CoreOutcome> {
    yes_only(consent)?;
    let runtime = live_runtime(cx.app)?;
    // Each pinned node is asked by name, so none is asked twice whatever the automatic
    // rotation does meanwhile; with fewer than two, the usual pick.
    let pinned = runtime.propagation_nodes().pinned_nodes();
    let targets: Vec<Option<_>> = if pinned.len() > 1 {
        pinned.into_iter().map(Some).collect()
    } else {
        vec![None]
    };
    let rounds = targets.len();
    if rounds == 1 {
        out_text(SYNC_PROGRESS_LINE);
    } else {
        out_text(&format!("{SYNC_EACH_LEAD}{rounds}{SYNC_EACH_TAIL}"));
    }
    result_follows();
    let mut failed = 0;
    for target in targets {
        let outcome = tokio::select! {
            outcome = runtime.fetch_propagated_from(&LoggingInboundSink, target, true) => outcome,
            _ = wait_user_interrupt(Some(cx.abort)) => return Ok(core_text("Sync interrupted.")),
        };
        // Another fetch holds the mailbox: every later round would say so again.
        let held = matches!(
            outcome,
            Err(SyncError::AlreadyRunning | SyncError::HeldByOtherProcess { .. })
        );
        match sync_outcome_text(outcome) {
            Ok(text) => out_text(&text),
            Err(err) if rounds == 1 => return Err(err),
            Err(err) => {
                out_text(&err.to_string());
                failed += 1;
            }
        }
        if held {
            break;
        }
    }
    if rounds > 1 && failed == rounds {
        bail!(
            "None of your {rounds} configured mailbox servers could be synced from; each one's reason is above."
        );
    }
    Ok(core_text(NoticeText::default()))
}

pub(crate) const SYNC_PROGRESS_LINE: &str =
    "Asking the nearest mailbox server for held messages; Ctrl-C cancels...";
pub(crate) const SYNC_EACH_LEAD: &str = "Asking each of your ";
pub(crate) const SYNC_EACH_TAIL: &str =
    " configured mailbox servers for held messages; Ctrl-C cancels...";

/// What `.mesh messaging sync` prints for a fetch that ended: the report, or a notice for a fetch
/// already running here or in another process. Every other failure, a propagation node
/// that refused or did not answer included, is the command's error in the fetch's words.
pub(super) fn sync_outcome_text(outcome: Result<FetchReport, SyncError>) -> Result<String> {
    match outcome {
        Ok(report) => Ok(render_sync(&report)),
        Err(SyncError::AlreadyRunning) => {
            Ok("A sync is already running; wait for it to finish.".to_string())
        }
        Err(err @ SyncError::HeldByOtherProcess { .. }) => Ok(err.to_string()),
        Err(err) => bail!(err.to_string()),
    }
}

pub(super) fn render_sync(report: &FetchReport) -> String {
    let node = short(&report.node);
    let left = report.left_for_session;
    if report.listed > 0 && report.wanted == 0 {
        if left > 0 {
            let processed = report.listed.saturating_sub(left);
            let processed = if processed > 0 {
                format!("{processed}{QUIET_SYNC_PROCESSED}")
            } else {
                String::new()
            };
            return format!(
                "{QUIET_SYNC_LEAD}{node}: {}{QUIET_SYNC_LISTED}{processed}{left} {LEFT_FOR_ANOTHER_SESSION}.",
                report.listed
            );
        }
        return format!(
            "{QUIET_SYNC_LEAD}{node}: {}{QUIET_SYNC_LISTED}{QUIET_SYNC_ALL_PROCESSED}",
            report.listed
        );
    }
    if report.wanted > 0 && report.received == 0 {
        let mut line = format!(
            "Mailbox server {node} lists {} for you and {} were asked for, but none were served; run .mesh messaging sync again or check its logs.",
            plural(report.listed, "message", "messages"),
            report.wanted
        );
        if report.wanted == MAX_WANTS_PER_FETCH {
            line.push_str(" More may be held.");
        }
        if left > 0 {
            line.push_str(&format!(" {left} {LEFT_FOR_ANOTHER_SESSION}."));
        }
        return line;
    }
    if report.received == 0 {
        return format!("{NOTHING_HELD_LEAD}{node}.");
    }
    let presence = if report.presence > 0 {
        format!(", {} presence", report.presence)
    } else {
        String::new()
    };
    let mut line = format!(
        "Fetched from mailbox server {node}: {} listed, {} wanted, {} received, {} delivered{presence}, {} duplicates, {} discarded, {} deferred",
        report.listed,
        report.wanted,
        report.received,
        report.delivered,
        report.duplicates,
        report.discarded,
        report.deferred
    );
    if let Some(suffix) = sync_ask_suffix(report.deferred, report.deferred_after_ask) {
        line.push_str(&format!(": {suffix}"));
    }
    line.push('.');
    if left > 0 {
        line.push_str(&format!(" {left} {LEFT_FOR_ANOTHER_SESSION}."));
    }
    if report.wanted == MAX_WANTS_PER_FETCH {
        line.push_str(" More may be held; run .mesh messaging sync again.");
    }
    format!("{line}\n{}", help_pointer("messaging", "the sync counts"))
}

pub(crate) const QUIET_SYNC_LEAD: &str = "Nothing new held for you at mailbox server ";
pub(crate) const QUIET_SYNC_LISTED: &str = " listed, ";
pub(crate) const QUIET_SYNC_PROCESSED: &str = " already processed, ";
pub(crate) const QUIET_SYNC_ALL_PROCESSED: &str = "all already processed.";
pub(crate) const NOTHING_HELD_LEAD: &str = "Nothing held for you at mailbox server ";

/// `never_shared_sentence` for a file to send: `--force` lifts the built-in deny, not
/// this, and the outcome is a send that did not happen.
fn never_sent_sentence(path: &str, head: &str) -> String {
    never_shared_with(path, head, "not even with `--force`", "nothing was sent.")
}

/// The refusal for `id` when another session on this config dir asked it, naming that
/// session and what to run to reach it; `None` when none did. The id and the session
/// name are quoted as they stand.
fn asked_elsewhere(app: &AppState, id: &str, now: SystemTime) -> Option<anyhow::Error> {
    let runtime = app.mesh.get()?;
    let (ask, asker) = runtime
        .other_sessions_asked(now)
        .into_iter()
        .find(|(ask, _)| ask.record.id == id)?;
    let (noun, verb, only) = match ask.record.kind {
        CorrelationKind::Ask => (
            "Question ",
            "asked",
            ", and only the session that asked it can collect the reply or follow up",
        ),
        CorrelationKind::Task => (
            "Task ",
            "sent",
            "; only the session that sent it can collect the result",
        ),
        CorrelationKind::Message => (
            "Message ",
            "sent",
            "; only the session that sent it can follow up",
        ),
    };
    let head = NoticeText::default().frame(noun).peer(id);
    let answer_there = |session: &str| match ask.record.kind {
        CorrelationKind::Task => NoticeText::default()
            .frame("collect it from session ")
            .peer(session),
        CorrelationKind::Ask | CorrelationKind::Message => NoticeText::default()
            .frame("run `.mesh messaging follow-up ")
            .peer(id)
            .frame(" \"<text>\"` in session ")
            .peer(session),
    };
    let text = match &asker {
        Some(InstanceSession::Running(session)) => head
            .frame(format!(" was {verb} by "))
            .peer(own_session_name(session))
            .frame(format!(", not this session{only}: "))
            .then(answer_there(session))
            .frame("."),
        Some(InstanceSession::Gone(session)) => head
            .frame(format!(" was {verb} by "))
            .peer(format!("{}{ENDED_SESSION_MARK}", own_session_name(session)))
            .frame(format!(", which is no longer running{only}: resume it with `.session "))
            .peer(session.as_str())
            .frame("` and `.mesh on`, then ")
            .then(answer_there(session))
            .frame("."),
        None => head.frame(format!(
            " was {verb} by another session this computer no longer lists{only}, so none here can; it expires {} days after it was sent.",
            PENDING_TTL.as_secs() / 86_400
        )),
    };
    Some(QuotingError::wrap(text))
}

/// An id held by both stores answers the peer: their question is the one waiting on a human.
fn answer_route(inbound: bool, outbound: bool) -> AnswerRoute {
    match (inbound, outbound) {
        (true, _) => AnswerRoute::Inbound,
        (false, true) => AnswerRoute::Outbound,
        (false, false) => AnswerRoute::Unknown,
    }
}

fn declining_notice(destination: &str) -> String {
    format!("{DECLINING_LEAD}{}{DECLINING_TAIL}", short(destination))
}

pub(crate) const DECLINING_LEAD: &str = "Telling ";
pub(crate) const DECLINING_TAIL: &str = " that you declined over the mesh...";

pub(super) fn dropped_warning(dropped: usize) -> String {
    format!("{WARNING_LEAD}{dropped}{DROPPED_WARNING_TAIL}")
}

pub(crate) const DROPPED_WARNING_TAIL: &str =
    " message(s) were dropped before you read them because the inbox was full.";

/// What a blank or cancelled `Your answer:` prompt leaves behind: the question stays
/// open, so the line carries the full id, quoted as the peer chose it, for the one-line
/// form.
pub(super) fn nothing_sent(route: AnswerRoute, id: &str) -> NoticeText {
    let (group, verb) = route.command();
    NoticeText::from_template(
        &format!("{NOTHING_SENT_LEAD}{group} {verb} {NOTHING_SENT_TAIL}"),
        &[],
        &[("id", id)],
    )
}

pub(crate) const NOTHING_SENT_LEAD: &str =
    "Nothing was sent: the answer was left blank or cancelled. Answer later with .mesh ";
/// A template: `{id}` is filled with the question's full id.
pub(crate) const NOTHING_SENT_TAIL: &str = "{id} \"<text>\".";

/// One `.mesh messaging inbox` block: a peer message, who put it in the inbox, when it
/// landed, and whether the person had not been shown it before.
struct InboxRow {
    sender: InboxSender,
    received: DateTime<Utc>,
    new: bool,
    message: PeerMessage,
}

/// Who sent an inbox message: a peer, by its resolved name, or this node itself (its
/// envoy or `.mesh envoy answer`; the inbox cannot tell them apart), with the resolved name of
/// the peer whose message it answered.
enum InboxSender {
    Peer(String),
    ThisNode { answered: String },
}

/// Each message's content is rendered in full: it was capped at
/// `PEER_CONTENT_MAX_CHARS` on decode, is flattened to one line and
/// word-wrapped under its header at `width`, breaking at spaces and never at a hyphen;
/// a token wider than the line is still split. Only the header is painted, and every
/// body, part and disposition line is indented and wrapped the same way, so peer text
/// can never pass for a header and no row soft-wraps to column zero.
fn render_inbox(
    rows: &[InboxRow],
    awaiting_collect: &[String],
    width: usize,
    colour: bool,
) -> String {
    let mut unmatched: Vec<&str> = awaiting_collect.iter().map(String::as_str).collect();
    let mut blocks = Vec::new();
    for row in rows {
        let message = &row.message;
        let header = inbox_header(row);
        let mut lines = vec![if colour {
            tool_name_text_forced(&header)
        } else {
            header
        }];
        let title = peer_line(message.title.as_deref(), INBOX_CONTENT_MAX_CHARS);
        let content = peer_line(Some(&message.content), PEER_CONTENT_MAX_CHARS);
        for text in [title, content].into_iter().flatten() {
            lines.extend(indented_rows("", &text, width));
        }
        for part in &message.parts {
            match part {
                Part::Text { text } => {
                    let text = peer_line(Some(text), PEER_CONTENT_MAX_CHARS).unwrap_or_default();
                    lines.extend(indented_rows(INBOX_TEXT_LABEL, &text, width));
                }
                Part::Data { data } => {
                    let row = format!("{} bytes", data.to_string().len());
                    lines.extend(indented_rows(INBOX_DATA_LABEL, &row, width));
                }
                Part::File {
                    name,
                    size,
                    staged,
                    reference,
                    ..
                } => {
                    let shown =
                        |path: &str| display_text(path, WIRE_PATH_MAX_BYTES).unwrap_or_default();
                    let location = match (staged, reference) {
                        (Some(path), _) => format!("-> {}", home_relative(path)),
                        (None, Some(path)) => format!("fetchable as {}", shown(path)),
                        (None, None) => "not kept".to_string(),
                    };
                    let name = shown(name);
                    let row = format!("{name} ({size} B) {location}");
                    lines.extend(indented_rows(INBOX_FILE_LABEL, &row, width));
                }
                Part::Artifact {
                    id,
                    title,
                    kind,
                    version,
                } => {
                    let title = peer_line(Some(title), TITLE_MAX).unwrap_or_default();
                    let row = format!(
                        "shared artifact \"{title}\" ({}, v{version}) id {id}",
                        kind.label()
                    );
                    lines.extend(indented_rows("", &row, width));
                }
            }
        }
        if message.dropped_parts > 0 {
            lines.extend(indented_rows(
                "",
                &format!(
                    "({} dropped)",
                    plural(message.dropped_parts as usize, "part", "parts")
                ),
                width,
            ));
        }
        // A reply this node sent into an awaited thread is not the answer it waits for.
        let answered = match &row.sender {
            InboxSender::Peer(_) => [message.in_reply_to.as_deref(), Some(message.thread())]
                .into_iter()
                .flatten()
                .find(|id| awaiting_collect.iter().any(|waiting| waiting == id)),
            InboxSender::ThisNode { .. } => None,
        };
        if let Some(disposition) = message.disposition {
            lines.extend(indented_rows(
                INBOX_DISPOSITION_LABEL,
                &format!(
                    "{} ({})",
                    disposition.wire_name(),
                    disposition_clause(disposition, &row.sender, answered.is_some())
                ),
                width,
            ));
        }
        if let Some(seconds) = message.retry_after {
            lines.extend(indented_rows(
                INBOX_RETRY_AFTER_LABEL,
                &format!("{seconds} s"),
                width,
            ));
        }
        if let Some(id) = answered {
            lines.push(format!("  {AWAITING_THE_MODEL}"));
            unmatched.retain(|waiting| *waiting != id);
        }
        blocks.push(lines.join("\n"));
    }
    if blocks.is_empty() {
        blocks.push("Inbox is empty.".to_string());
    }
    if !unmatched.is_empty() {
        let ids: Vec<&str> = unmatched.iter().map(|id| short(id)).collect();
        blocks.push(format!("{AWAITING_THE_MODEL}: {}", ids.join(", ")));
    }
    blocks.join("\n\n")
}

pub(crate) const INBOX_TEXT_LABEL: &str = "text: ";
pub(crate) const INBOX_DATA_LABEL: &str = "data: ";
pub(crate) const INBOX_FILE_LABEL: &str = "file: ";
pub(crate) const INBOX_DISPOSITION_LABEL: &str = "disposition: ";
pub(crate) const INBOX_RETRY_AFTER_LABEL: &str = "retry after: ";

/// `text` as block rows no wider than `width`: the first opens with two spaces and
/// `label`, the rest hang under it at the two-space indent. Breaks at spaces, never at
/// a hyphen; a token wider than a row is still split.
fn indented_rows(label: &str, text: &str, width: usize) -> Vec<String> {
    let first = format!("  {label}");
    let options = textwrap::Options::new(width.max(3))
        .initial_indent(&first)
        .subsequent_indent("  ")
        .word_separator(textwrap::WordSeparator::AsciiSpace)
        .word_splitter(textwrap::WordSplitter::NoHyphenation);
    textwrap::wrap(text, &options)
        .into_iter()
        .map(|row| row.into_owned())
        .collect()
}

/// A block's first line, dot-separated: for a peer's message its kind, sender, route,
/// arrival time and thread, plus the id it answers when that is not the thread root;
/// for a message you sent, the session it answered and the id of what it answered. The
/// sender reads `<user> / <session>`, then its session's short hash; an empty name means
/// there was no destination either and reads `unknown`. A message the person had not
/// been shown before ends with ` . new`.
fn inbox_header(row: &InboxRow) -> String {
    let message = &row.message;
    let via = match message.via {
        PeerVia::Direct => VIA_DIRECT.to_owned(),
        PeerVia::StoreAndForward => format!("via {VIA_STORE_AND_FORWARD}"),
    };
    let time = row.received.format("%H:%M UTC");
    let mut header = match &row.sender {
        InboxSender::Peer(name) => {
            let name = if name.is_empty() { "unknown" } else { name };
            let thread = short(message.thread());
            let mut header = format!(
                "{}{INBOX_FROM}{name} ({}) . {via} . {time}{INBOX_THREAD}{thread}",
                message.kind,
                short(&message.source_destination),
            );
            if let Some(id) = message
                .in_reply_to
                .as_deref()
                .filter(|id| *id != message.thread())
            {
                header.push_str(&format!("{INBOX_REPLY_TO}{}", short(id)));
            }
            header
        }
        InboxSender::ThisNode { answered } => {
            let id = short(message.in_reply_to.as_deref().unwrap_or(message.thread()));
            format!(
                "{INBOX_OWN_LEAD}{answered} ({}) . {via} . {time}{INBOX_ANSWERING}{id}",
                short(&message.destination),
            )
        }
    };
    if row.new {
        header.push_str(INBOX_NEW_MARK);
    }
    header
}

pub(crate) const INBOX_FROM: &str = " . from ";
pub(crate) const INBOX_THREAD: &str = " . thread ";
pub(crate) const INBOX_REPLY_TO: &str = " . reply to ";
pub(crate) const INBOX_OWN_LEAD: &str = "you -> ";
pub(crate) const INBOX_ANSWERING: &str = " . answering ";
pub(crate) const INBOX_NEW_MARK: &str = " . new";

/// What a reply's disposition means for the reader, after its wire name: from the
/// sending session's side for its reply, from this node's for its own copy of what the
/// user sent with `.mesh envoy answer` or `.mesh envoy dismiss`, the only dispositions an
/// own copy carries. Only a reply to a question this node still waits to collect
/// (`awaited`) closes a question; one answering a message leaves nothing open.
fn disposition_clause(
    disposition: Disposition,
    sender: &InboxSender,
    awaited: bool,
) -> &'static str {
    match (sender, disposition, awaited) {
        (InboxSender::ThisNode { .. }, Disposition::Answered, _) => {
            "you answered; the question is closed"
        }
        (InboxSender::ThisNode { .. }, Disposition::Refused, _) => "you declined to answer",
        (_, Disposition::Answered, true) => "the session answered; the question is closed",
        (_, Disposition::Answered, false) => "the session answered; nothing is left open",
        (_, Disposition::Escalated, _) => "the session asked its user; the answer comes later",
        (_, Disposition::Refused, _) => "the session declined to answer",
        (_, Disposition::BudgetExhausted, _) => {
            "the session's envoy is out of budget for you; wait before asking again"
        }
        (_, Disposition::Accepted, _) => "the worker accepted the task; its result comes later",
        (_, Disposition::Failed, _) => "the worker could not finish the task",
    }
}

fn answer_footer(route: AnswerRoute, id: &str) -> NoticeText {
    let (group, verb) = route.command();
    NoticeText::from_template(
        &format!("{ANSWER_FOOTER_LEAD}{group} {verb} {ANSWER_FOOTER_TAIL}"),
        &[],
        &[("id", id)],
    )
}

pub(crate) const ANSWER_FOOTER_LEAD: &str = "answer: .mesh ";
/// A template: `{id}` is filled with the question's full id.
pub(crate) const ANSWER_FOOTER_TAIL: &str = "{id} \"<text>\"";

/// A question block in the `.mesh messaging inbox` shape: a header the colour paints, then the
/// body, the envoy's framing and the extra rows, each indented and word-wrapped at
/// `width` through `indented_rows`, then the answer footer on its own indented line.
/// The escalation idle line points cut text at `.mesh envoy questions`, so the envoy's question
/// is rendered at the length the store keeps it, never shorter. The footer is this
/// node's own text and carries the full id, so it is neither wrapped nor shortened. The
/// peer's name, id and words are quoted as they stand; only this node's hints follow the
/// prefix.
pub(super) fn render_question_block(
    row: &QuestionRow,
    now: SystemTime,
    width: usize,
    colour: bool,
) -> NoticeText {
    let header = question_header(row, now);
    let mut lines = vec![if colour {
        painted_header(header)
    } else {
        header
    }];
    if let Some(body) = peer_line(Some(&row.body), PENDING_QUESTION_MAX_CHARS) {
        lines.extend(quoted_rows("", &body, width));
    }
    if let Some(question) = peer_line(Some(&row.envoy_question), INBOUND_ENVOY_QUESTION_MAX_CHARS) {
        lines.extend(quoted_rows(ENVOY_ASKS_LABEL, &question, width));
    }
    for (label, text) in &row.extra {
        lines.extend(
            indented_rows(label, text, width)
                .into_iter()
                .map(NoticeText::from),
        );
    }
    lines.push(NoticeText::from("  ").then(answer_footer(row.route, &row.id)));
    joined_text(lines, "\n")
}

pub(crate) const ENVOY_ASKS_LABEL: &str = "envoy asks: ";

/// A question block's first line, dot-separated: state, peer, when it was asked or
/// sent as a relative age, the short id, and the time left when that is known.
fn question_header(row: &QuestionRow, now: SystemTime) -> NoticeText {
    let age = match row.when {
        Some(when) => age_text(now, when),
        None => PENDING_UNKNOWN_AGE.to_string(),
    };
    let mut header = NoticeText::default()
        .frame(format!("{} . ", row.state))
        .peer(row.name.clone())
        .frame(format!(
            "{} . {} {age}{PENDING_ID_LEAD}",
            hash_after(&row.name, &row.destination),
            row.when_label
        ))
        .peer(short(&row.id));
    if let Some(left) = row.expires_in {
        header = header.frame(format!("{PENDING_EXPIRES_IN_LEAD}{}", span_text(left)));
    }
    header
}

pub(crate) const PENDING_UNKNOWN_AGE: &str = "at an unknown time";
pub(crate) const PENDING_ID_LEAD: &str = " . id ";
pub(crate) const PENDING_EXPIRES_IN_LEAD: &str = " . expires in ";

/// `header` painted as `tool_name_text_forced` paints a line, its runs kept apart so the
/// peer's part is still quoted as it stands.
fn painted_header(header: NoticeText) -> NoticeText {
    let plain = header.plain();
    let painted = tool_name_text_forced(&plain);
    match painted.split_once(plain.as_str()) {
        Some((open, close)) => NoticeText::from(open).then(header).frame(close),
        None => header,
    }
}

/// `indented_rows` over peer text: every row is quoted as it stands. The label and the
/// indent wrap with the text and carry no command hint.
fn quoted_rows(label: &str, text: &str, width: usize) -> Vec<NoticeText> {
    indented_rows(label, text, width)
        .into_iter()
        .map(|row| NoticeText::default().peer(row))
        .collect()
}

/// The `list` section: a header carrying the count and the commands its ids go to
/// (`<title>: none` when empty), then its numbered entries. Entries show only the short
/// id, which those commands take as a prefix. The header commands start in the column
/// the longest of the three headers would need, so the three listings line up alike.
/// An id whose short form another open id shares, in any of the three lists, is shown
/// at the length that tells them apart, since every verb resolves an id across all
/// three; so every printed id picks its entry when typed back, except an id that is the
/// whole of one entry's id and also how another's begins, or one that differs from
/// another only in case. Those stay ambiguous on purpose, so a peer cannot mint an id
/// that takes the place of another, and the refusal names how the entries clear. Peer
/// names, ids and words are quoted as they stand; the header's hints follow the prefix.
/// The asked list puts the messages its sessions sent in a section of their own after
/// the questions, shown only when there is one, since a message has no reply to collect;
/// the tasks they sent get a section between the two the same way.
pub(super) fn render_pending(
    list: PendingList,
    asked: &[QuestionRow],
    escalated: &[QuestionRow],
    access: &[QuestionRow],
    now: SystemTime,
    width: usize,
    colour: bool,
) -> NoticeText {
    let of_kind = |kind: CorrelationKind| -> Vec<&QuestionRow> {
        asked.iter().filter(|row| row.kind == kind).collect()
    };
    let sections = [
        (
            PendingList::Escalated,
            PENDING_ESCALATED_TITLE,
            PENDING_ESCALATED_COMMANDS,
            escalated.iter().collect::<Vec<_>>(),
            false,
        ),
        (
            PendingList::Access,
            PENDING_ACCESS_TITLE,
            PENDING_ACCESS_COMMANDS,
            access.iter().collect(),
            false,
        ),
        (
            PendingList::Asked,
            PENDING_ASKED_TITLE,
            PENDING_ASKED_COMMANDS,
            of_kind(CorrelationKind::Ask),
            true,
        ),
        (
            PendingList::Asked,
            PENDING_TASKS_TITLE,
            PENDING_TASKS_COMMANDS,
            of_kind(CorrelationKind::Task),
            true,
        ),
        (
            PendingList::Asked,
            PENDING_SENT_TITLE,
            PENDING_SENT_COMMANDS,
            of_kind(CorrelationKind::Message),
            true,
        ),
    ];
    let column = sections
        .iter()
        .map(|(_, title, _, rows, _)| format!("{title} ({})", rows.len()).len())
        .max()
        .unwrap_or(0)
        + 2;
    let ids: Vec<String> = sections
        .iter()
        .flat_map(|(_, _, _, rows, _)| rows.iter().map(|row| row.id.to_ascii_lowercase()))
        .collect();
    let mut lines = Vec::new();
    let mut listed = false;
    for (index, (_, title, commands, rows, outbound)) in sections
        .into_iter()
        .filter(|(shown, ..)| *shown == list)
        .enumerate()
    {
        if index > 0 && rows.is_empty() {
            continue;
        }
        let header = if rows.is_empty() {
            format!("{title}{PENDING_NONE_TAIL}")
        } else {
            format!("{:<column$}{commands}", format!("{title} ({})", rows.len()))
        };
        lines.push(NoticeText::from(if colour {
            tool_name_text_forced(&header)
        } else {
            header
        }));
        for (index, row) in rows.iter().enumerate() {
            let id_len = shown_id_len(&row.id, &ids);
            lines.extend(pending_entry(index + 1, row, outbound, id_len, now, width));
        }
        listed |= !rows.is_empty();
    }
    if listed {
        lines.push(NoticeText::from(match list {
            PendingList::Escalated => help_pointer("envoy", "escalated questions and their states"),
            PendingList::Access => help_pointer("files", "access requests and grants"),
            PendingList::Asked => help_pointer("messaging", "the states of a question"),
        }));
    }
    joined_text(lines, "\n")
}

pub(crate) const PENDING_ESCALATED_TITLE: &str = "Waiting for YOU";
pub(crate) const PENDING_ESCALATED_COMMANDS: &str =
    "answer: .mesh envoy answer <id> \"<text>\" . dismiss: .mesh envoy dismiss <id>";
pub(crate) const PENDING_ACCESS_TITLE: &str = "Access requests";
pub(crate) const PENDING_ACCESS_COMMANDS: &str =
    "grant: .mesh files grant <id> [--standing] . refuse: .mesh files refuse <id>";
pub(crate) const PENDING_ASKED_TITLE: &str = "Asked by your sessions";
pub(crate) const PENDING_ASKED_COMMANDS: &str = "collect: mesh__collect --id <id> (the model) . follow up: .mesh messaging follow-up <id> \"<text>\"";
pub(crate) const PENDING_TASKS_TITLE: &str = "Tasks by your sessions";
pub(crate) const PENDING_TASKS_COMMANDS: &str = "collect: mesh__collect --id <id> (the model)";
pub(crate) const PENDING_SENT_TITLE: &str = "Sent by your sessions";
pub(crate) const PENDING_SENT_COMMANDS: &str =
    "follow up: .mesh messaging follow-up <id> \"<text>\"";
pub(crate) const PENDING_NONE_TAIL: &str = ": none";

/// The three lists one after another, in the order the escalation, access and asked
/// verbs are listed, for the rendering tests that check how the lists line up.
#[cfg(test)]
pub(super) fn render_pending_lists(
    asked: &[QuestionRow],
    escalated: &[QuestionRow],
    access: &[QuestionRow],
    now: SystemTime,
    width: usize,
    colour: bool,
) -> NoticeText {
    joined_text(
        [
            PendingList::Escalated,
            PendingList::Access,
            PendingList::Asked,
        ]
        .map(|list| render_pending(list, asked, escalated, access, now, width, colour)),
        "\n",
    )
}

/// How many characters of `id` tell it apart, without regard to case, from every id in
/// `ids` that shares its short form; the short form itself when none does.
fn shown_id_len(id: &str, ids: &[String]) -> usize {
    let head = |text: &str| {
        text.get(..HASH_PREFIX_MIN_CHARS)
            .unwrap_or(text)
            .to_ascii_lowercase()
    };
    let own = head(id);
    let sharing: Vec<String> = ids
        .iter()
        .filter(|other| head(other.as_str()) == own)
        .cloned()
        .collect();
    distinguishing_len(&sharing)
}

/// One numbered entry of `.mesh envoy questions`, `.mesh messaging sent` and `.mesh files requests`. The first line is
/// `-> <name> (<dest8>) <age> . <state> . id <id>` for a question this node asked, with
/// ` . session left <age>` after the state while its peer has said it left, and
/// `<name> (<dest8>) asked <age> . expires in <span> . id <id>` for a peer's question or
/// access request, with ` . steer . turn begun`, ` . steer . handed to your model` or
/// ` . steer . no turn yet` before the id on a question filed as a steer, the id cut to
/// `id_len` characters; the quoted question, the envoy's framing and the extra rows
/// follow, word-wrapped at `width` and indented under the entry's text. The envoy's
/// question is kept at the length the store holds, as the escalation idle line points
/// here for it.
fn pending_entry(
    number: usize,
    row: &QuestionRow,
    outbound: bool,
    id_len: usize,
    now: SystemTime,
    width: usize,
) -> Vec<NoticeText> {
    let age = match row.when {
        Some(when) => age_text(now, when),
        None => PENDING_UNKNOWN_AGE.to_string(),
    };
    let marker = format!("  {number}. ");
    let peer = NoticeText::default()
        .peer(row.name.clone())
        .frame(hash_after(&row.name, &row.destination));
    let id = row.id.get(..id_len).unwrap_or(&row.id);
    let head = if outbound {
        let left = row
            .peer_left
            .map(|at| format!("{PENDING_SESSION_LEFT_LEAD}{}", age_text(now, at)))
            .unwrap_or_default();
        NoticeText::from(format!("{marker}{PENDING_OWN_MARK}"))
            .then(peer)
            .frame(format!(" {age} . {}{left}{PENDING_ID_LEAD}", row.state))
    } else {
        let expires = row
            .expires_in
            .map(|left| format!("{PENDING_EXPIRES_IN_LEAD}{}", span_text(left)))
            .unwrap_or_default();
        let steer = match row.steer {
            Some(SteerProgress::TurnBegun) => PENDING_STEER_TURN_BEGUN,
            Some(SteerProgress::Handed) => PENDING_STEER_HANDED,
            Some(SteerProgress::NoTurnYet) => PENDING_STEER_NO_TURN_YET,
            None => "",
        };
        NoticeText::from(marker.clone()).then(peer).frame(format!(
            " {} {age}{expires}{steer}{PENDING_ID_LEAD}",
            row.when_label
        ))
    };
    let mut lines = vec![head.peer(id)];
    let indent = " ".repeat(marker.len() - 2);
    let inner = width.saturating_sub(indent.len());
    let mut push = |label: &str, text: &str, quoted: bool| {
        lines.extend(indented_rows(label, text, inner).into_iter().map(|row| {
            if quoted {
                NoticeText::from(indent.as_str()).peer(row)
            } else {
                NoticeText::from(format!("{indent}{row}"))
            }
        }));
    };
    if let Some(body) = peer_line(Some(&row.body), PENDING_QUESTION_MAX_CHARS) {
        push("", &format!("\"{body}\""), true);
    }
    if let Some(question) = peer_line(Some(&row.envoy_question), INBOUND_ENVOY_QUESTION_MAX_CHARS) {
        push(ENVOY_ASKS_LABEL, &question, true);
    }
    for (label, text) in &row.extra {
        push(label, text, false);
    }
    lines
}

pub(crate) const PENDING_SESSION_LEFT_LEAD: &str = " . session left ";
pub(crate) const PENDING_OWN_MARK: &str = "-> ";
pub(crate) const PENDING_STEER_TURN_BEGUN: &str = " . steer . turn begun";
pub(crate) const PENDING_STEER_HANDED: &str = " . steer . handed to your model";
pub(crate) const PENDING_STEER_NO_TURN_YET: &str = " . steer . no turn yet";

/// The `.mesh messaging broadcast` report: one row per recipient, named by `who` from its
/// destination as every other line names a session, then the tally.
/// The peers' names and their owners' remedies are quoted as they stand; the counts and
/// this node's own hints follow the prefix. A throttled or unreachable reason that opens
/// on the words standing for the row's session drops them, since the row already names
/// it. A refused reason keeps them: there the session is half of a joint subject ("Session
/// <hash> and this Coyote speak ..."), so the rest cannot stand without it.
pub(super) fn render_broadcast(
    outcome: &BroadcastOutcome,
    who: impl Fn(&str) -> String,
) -> NoticeText {
    if outcome.recipients.is_empty() {
        return "No trusted session is reachable right now; nothing was sent. `.mesh people list` lists the sessions you have seen.".into();
    }
    let mut report = NoticeText::default();
    for recipient in &outcome.recipients {
        let after_lead = recipient
            .outcome
            .session_lead(&recipient.destination)
            .and_then(|(reason, lead)| session_tail(reason, &lead)?.strip_prefix(' '));
        let status = match &recipient.outcome {
            RecipientOutcome::Delivered => NoticeText::from("delivered"),
            RecipientOutcome::StoreAndForward => NoticeText::from("through a mailbox server"),
            RecipientOutcome::Unreachable { reason } => {
                NoticeText::from(format!("unreachable: {}", after_lead.unwrap_or(reason)))
            }
            RecipientOutcome::Refused { reason } => NoticeText::from(format!("refused: {reason}")),
            RecipientOutcome::NotTrustedByPeer(refusal) => {
                NoticeText::default().peer(refusal.unnamed_text())
            }
            RecipientOutcome::NoAnswer(no_answer) => {
                NoticeText::default().peer(no_answer.unnamed_text())
            }
            RecipientOutcome::Throttled { reason } => NoticeText::from(format!(
                "throttled, not stored: {}",
                after_lead.unwrap_or(reason)
            )),
            RecipientOutcome::RetryLater { reason } => {
                NoticeText::from(format!("not stored: {reason}"))
            }
        };
        let named = who(&recipient.destination);
        report = report
            .frame("  ")
            .peer(named.as_str())
            .frame(format!("{}: ", hash_after(&named, &recipient.destination)))
            .then(status)
            .frame("\n");
    }
    let tally = outcome.tally();
    let mut later = String::new();
    if tally.throttled > 0 {
        later.push_str(&format!(", {} throttled", tally.throttled));
    }
    if tally.retry_later > 0 {
        later.push_str(&format!(", {} to retry", tally.retry_later));
    }
    report.frame(format!(
        "Bulletin {}: {} delivered, {} through a mailbox server, {} unreachable, {} refused{later}.",
        short(&outcome.id),
        tally.delivered,
        tally.stored,
        tally.unreachable,
        tally.refused
    ))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod core_tests;
