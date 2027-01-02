use super::*;

use crate::mesh::invite::{
    AcceptOutcome, AcceptRefusal, CodeError, InviteCode, ReplyCode, accept_reply,
};
use crate::mesh::invites::{InviteRecord, InviteScope, InviteStore, LabelOrIdCancel, NewInvite};
use crate::mesh::span_text_nearest;
use crate::utils::create_abort_signal;

pub(crate) const INVITE_MAX_USES: u32 = 100;
pub(crate) const INVITE_MAX_LIFETIME: Duration = Duration::from_secs(30 * 86_400);
pub(crate) const INVITE_DEFAULT_LIFETIME: Duration = Duration::from_secs(24 * 3_600);
pub(crate) const SESSION_INVITE_TRUSTS: &str = "the one session that answered";
pub(crate) const USER_INVITE_TRUSTS: &str = "every session of the user who answered";
/// How `.mesh invite` tells whom to send the code to and what comes back,
/// up to where its sentence goes on to the accept command.
pub(crate) const INVITE_EXCHANGE: &str =
    "Send it to them yourself. They answer it from their Coyote and send you back a reply code";
pub(crate) const ADDRESS_UNREADABLE: &str =
    "This session's address could not be read; run `.mesh off` and `.mesh on`, then try again.";

pub(crate) const INVITE_NOT_FOUND: &str =
    "That code does not match an open invite. Invites expire, get used up and can be cancelled.";
pub(crate) const INVITE_CANCELLED: &str = "Invite cancelled; its code no longer works.";
pub(crate) const NO_OPEN_INVITES: &str = "No open invites; make one with `.mesh invite`.";
pub(crate) const INVITE_NO_LABEL: &str = "(no label)";
const INVITE_LIST_FOOTER: &str = "Codes are never kept: cancel an invite with `.mesh invite cancel <label or id>`, or with its code; the rest expire on their own.";

/// The refusal of `.mesh invite cancel` when `word` names several open invites, which
/// stay open.
fn ambiguous_invite_refusal(word: &str, ids: &[String]) -> String {
    format!(
        "More than one open invite matches '{word}': {}. Cancel it by its id.",
        ids.join(", ")
    )
}

fn said(text: impl Into<NoticeText>) -> CoreOutcome {
    CoreOutcome {
        text: text.into(),
        warnings: Vec::new(),
    }
}

/// The flags are read before the mesh is checked, so a bad flag is refused while it is
/// off too.
pub(super) fn invite_create(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let args = parse_mutation_args(rest.unwrap_or(""), "invite", "create")?;
    if let Some(word) = args.positional.first() {
        return Err(unexpected(word, "invite", "create"));
    }
    if args.user && args.session {
        bail!(
            "`--user` trusts every session of their user and `--session` the one session that answers; pass one or neither. {}",
            render_verb_help("invite", "create")
        );
    }
    let scope = if args.user {
        InviteScope::User
    } else {
        InviteScope::Session
    };
    let invite = NewInvite {
        scope,
        lifetime: args.expires.unwrap_or(INVITE_DEFAULT_LIFETIME),
        uses: args.uses.unwrap_or(1),
        label: args.label,
    };
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_always(invite_create_core(&cx, invite)?);
    Ok(())
}

/// Makes the invite and reports its code, which lives only in the outcome's text: the
/// store keeps its hash alone.
pub(crate) fn invite_create_core(cx: &CoreCx<'_>, invite: NewInvite) -> Result<CoreOutcome> {
    let runtime = live_runtime(cx.app)?;
    let address = own_address(&runtime)?;
    let now = SystemTime::now();
    let (scope, uses, lifetime) = (invite.scope, invite.uses, invite.lifetime);
    let label = invite.label.clone();
    let code = InviteStore::new(runtime.cache_dir()).create(address, invite, now)?;
    Ok(said(created_text(
        &code,
        label.as_deref(),
        scope,
        uses,
        lifetime,
        now,
    )))
}

fn own_address(runtime: &MeshRuntime) -> Result<[u8; 16]> {
    decode_hex(&runtime.current_destination_hash())
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .ok_or_else(|| anyhow!(ADDRESS_UNREADABLE))
}

/// What `.mesh invite` prints: the code alone on an indented line, then who it is for,
/// how it is used and what it trusts. The label and the code are quoted as they stand.
pub(super) fn created_text(
    code: &InviteCode,
    label: Option<&str>,
    scope: InviteScope,
    uses: u32,
    lifetime: Duration,
    now: SystemTime,
) -> NoticeText {
    let uses = if uses == 1 {
        "one use".to_string()
    } else {
        plural(uses as usize, "use", "uses")
    };
    let expires_at = DateTime::<Utc>::from(now + lifetime).format("%Y-%m-%d %H:%M UTC");
    let terms = format!(
        "({uses}, expires in {} at {expires_at})",
        lifetime_text(lifetime)
    );
    let trusts = match scope {
        InviteScope::Session => SESSION_INVITE_TRUSTS,
        InviteScope::User => USER_INVITE_TRUSTS,
    };
    let code = code.to_string();
    let head = match label {
        Some(_) => "Invite code for {label} {terms}:",
        None => "Invite code {terms}:",
    };
    NoticeText::from_template(
        &format!(
            "{head}\n\n  {{code}}\n\n{INVITE_EXCHANGE}; accepting that reply with `.mesh invite accept <reply-code>` trusts {{trusts}}.\nAnyone holding this code can answer it, so share it only with them and accept only a reply code they sent you.\nIt names this session's address: after `.mesh on --fresh` it no longer reaches you. `.mesh invite list` shows your open invites."
        ),
        &[("terms", &terms), ("trusts", trusts)],
        &[("label", label.unwrap_or_default()), ("code", &code)],
    )
}

/// `older_than_text`, except that a lifetime under two days reads in hours, so the
/// default reads `24h` as the help says.
pub(crate) fn lifetime_text(lifetime: Duration) -> String {
    let secs = lifetime.as_secs();
    if secs < 2 * 86_400 && secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else {
        older_than_text(lifetime)
    }
}

/// Works with the mesh off: the invites live under the cache dir, not in the running node.
pub(super) fn invite_list(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    parse_args(rest, &[], "invite", "list")?;
    MeshOutput.say(list_text(&invite_list_rows(&ctx.app, SystemTime::now())?));
    Ok(())
}

/// One open invite as `.mesh invite list` shows it. A time the record does not hold as
/// RFC 3339 is `None`.
pub(crate) struct InviteRow {
    pub(crate) label: Option<String>,
    pub(crate) trusts: InviteScope,
    pub(crate) uses_left: u32,
    pub(crate) expires_in: Option<Duration>,
    pub(crate) made_ago: Option<Duration>,
    pub(crate) id: String,
}

impl InviteRow {
    fn new(record: &InviteRecord, now: SystemTime) -> Self {
        Self {
            label: record.label.clone(),
            trusts: record.scope,
            uses_left: record.uses_left,
            expires_in: record
                .expires
                .time()
                .and_then(|expires| expires.duration_since(now).ok()),
            made_ago: record
                .created
                .time()
                .map(|created| now.duration_since(created).unwrap_or_default()),
            id: record.id().to_string(),
        }
    }
}

/// The open invites in file order. Works with the mesh off.
pub(crate) fn invite_list_rows(app: &AppState, now: SystemTime) -> Result<Vec<InviteRow>> {
    Ok(invite_store(app)
        .list(now)?
        .iter()
        .map(|record| InviteRow::new(record, now))
        .collect())
}

/// The open invites as a table, the labels quoted as they stand, then how to cancel one.
pub(super) fn list_text(rows: &[InviteRow]) -> NoticeText {
    if rows.is_empty() {
        return NoticeText::from(NO_OPEN_INVITES);
    }
    let mut table = mesh_table(&["label", "trusts", "uses left", "expires", "made", "id"]);
    for row in rows {
        table.add_row([
            row.label
                .clone()
                .unwrap_or_else(|| INVITE_NO_LABEL.to_string()),
            invite_trusts_text(row.trusts).to_string(),
            row.uses_left.to_string(),
            invite_expires_text(row.expires_in),
            invite_made_text(row.made_ago),
            row.id.clone(),
        ]);
    }
    NoticeText::default()
        .peer(table.to_string())
        .frame(format!("\n{INVITE_LIST_FOOTER}"))
}

/// Whom accepting a reply to an invite of `scope` trusts, as the list's column says it.
pub(crate) fn invite_trusts_text(scope: InviteScope) -> &'static str {
    match scope {
        InviteScope::Session => "one session",
        InviteScope::User => "every session of their user",
    }
}

pub(crate) fn invite_expires_text(expires_in: Option<Duration>) -> String {
    expires_in
        .map(|left| format!("in {}", span_text_nearest(left)))
        .unwrap_or_else(|| "unknown".to_string())
}

pub(crate) fn invite_made_text(made_ago: Option<Duration>) -> String {
    made_ago
        .map(|ago| format!("{} ago", span_text(ago)))
        .unwrap_or_else(|| "unknown".to_string())
}

/// Works with the mesh off. The whole of `rest` is the code, label or id, since a
/// pasted code and a label may carry spaces.
pub(super) fn invite_cancel(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("invite", "cancel");
        return Ok(());
    };
    let abort = create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_always(invite_cancel_core(&cx, rest)?);
    Ok(())
}

/// Cancels the one open invite `word` names. It is read as a code first, so a code
/// pasted with spaces still cancels and a reply code or one from a newer coyote gets the
/// decoder's refusal; any other text is tried as an exact label, then as an id prefix.
pub(crate) fn invite_cancel_core(cx: &CoreCx<'_>, word: &str) -> Result<CoreOutcome> {
    let store = invite_store(cx.app);
    let now = SystemTime::now();
    let not_a_code = match InviteCode::decode(word) {
        Ok(code) => {
            if !store.cancel(code.token(), now)? {
                bail!(INVITE_NOT_FOUND);
            }
            return Ok(said(INVITE_CANCELLED));
        }
        Err(err @ (CodeError::WrongKind { .. } | CodeError::UnknownVersion)) => {
            return Err(err.into());
        }
        Err(err) => err,
    };
    let word = word.trim();
    match store.cancel_by_label_or_id(word, now)? {
        LabelOrIdCancel::Cancelled => Ok(said(INVITE_CANCELLED)),
        LabelOrIdCancel::Ambiguous(ids) => bail!(ambiguous_invite_refusal(word, &ids)),
        LabelOrIdCancel::NoMatch if meant_as_code(word) => Err(not_a_code.into()),
        LabelOrIdCancel::NoMatch => bail!(INVITE_NOT_FOUND),
    }
}

/// Whether `text` starts the way every invite code does, so cancel reads
/// it as a code and never as a label.
pub(crate) fn meant_as_code(text: &str) -> bool {
    text.get(.."mesh-".len())
        .is_some_and(|head| head.eq_ignore_ascii_case("mesh-"))
}

/// The whole of `rest` is the reply code, as for `invite_cancel`.
pub(super) async fn invite_accept(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("invite", "accept");
        return Ok(());
    };
    let pending = invite_accept_confirm(&ctx.app, rest)?;
    let cx = CoreCx {
        app: &ctx.app,
        abort: abort_signal,
        prompter: ctx.prompter.as_ref(),
    };
    say_outcome_skipping_default(invite_accept_core(&cx, pending).await?);
    Ok(())
}

/// A reply code that passed the checks made before the mesh is asked about its session.
pub(crate) struct PendingAccept {
    runtime: Arc<MeshRuntime>,
    own_session: [u8; 16],
    reply: ReplyCode,
    destination: String,
}

/// The checks `.mesh invite accept` makes before it waits on the mesh. The command shows
/// no preview and asks nothing, so what passed goes straight to `invite_accept_core`. A
/// blocked session is refused because trusting it would lift the block.
pub(crate) fn invite_accept_confirm(app: &AppState, text: &str) -> Result<PendingAccept> {
    let reply = ReplyCode::decode(text)?;
    let runtime = live_runtime(app)?;
    let own_session = own_address(&runtime)?;
    if *reply.session_address() == own_session {
        bail!(AcceptRefusal::OwnSession.to_string());
    }
    let destination = hex_lower(reply.session_address());
    let store = runtime.trust();
    if session_blocked(&store, &destination) {
        bail!(
            "You blocked this session ({}). Unblock it with `.mesh access unblock session {}` first if you want to accept their reply code.",
            session_who(app, &store, &destination),
            short(&destination)
        );
    }
    Ok(PendingAccept {
        runtime,
        own_session,
        reply,
        destination,
    })
}

/// Waits to hear the reply's session when it is unheard, then spends a use of the
/// invite and trusts the session or its user. Every refusal before `accept_reply` spends
/// no use. Ctrl-C during the wait, which has been said, reports nothing more.
pub(crate) async fn invite_accept_core(
    cx: &CoreCx<'_>,
    pending: PendingAccept,
) -> Result<CoreOutcome> {
    let PendingAccept {
        runtime,
        own_session,
        reply,
        destination,
    } = pending;
    let store = runtime.trust();
    if runtime.peer_row(&destination).is_none() {
        match heard_or_missed(&runtime, &destination, TRUST_REFUSAL_TAIL, cx.abort).await? {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(CoreOutcome::empty()),
            Err(FirstContactMiss::NoAnswer) => bail!(
                "{} is not reachable yet; try again once both sessions are on the mesh. The invite was not used.",
                short(&destination)
            ),
            Err(miss) => bail!(miss.refusal(&destination)),
        }
    }
    let outcome = accept_reply(
        &InviteStore::new(runtime.cache_dir()),
        &store,
        &*cx.app.mesh,
        &own_session,
        &reply,
        SystemTime::now(),
    )?;
    let (scope, identity, label) = match outcome {
        AcceptOutcome::Refused(refusal) => bail!(refusal.to_string()),
        AcceptOutcome::Trusted {
            scope,
            identity_hash,
            label,
            ..
        } => (scope, identity_hash, label),
    };
    reset_knock_surfacing(cx.app, &identity);
    let who = match scope {
        InviteScope::Session => {
            fetch_cards_after_grant(cx.app, &identity, Some(&destination));
            session_who(cx.app, &store, &destination).to_string()
        }
        InviteScope::User => {
            fetch_cards_after_grant(cx.app, &identity, None);
            runtime.namer().user(Some(&identity))
        }
    };
    Ok(said(accepted_text(scope, &who, label.as_deref())))
}

/// What an accepted reply code prints. The names and the label are quoted as they stand.
pub(super) fn accepted_text(scope: InviteScope, who: &str, label: Option<&str>) -> NoticeText {
    let for_label = if label.is_some() {
        " (invite for {label})"
    } else {
        ""
    };
    let template = match scope {
        InviteScope::Session => format!(
            "{{who}} is now trusted{for_label}: that session can message you, ask your envoy and fetch the files you share."
        ),
        InviteScope::User => {
            format!("{{who}} is now trusted{for_label}, every session of theirs, now and later.")
        }
    };
    NoticeText::from_template(
        &template,
        &[],
        &[("who", who), ("label", label.unwrap_or_default())],
    )
}

/// The store under the running node's cache dir or, with the mesh off, the configured one.
fn invite_store(app: &AppState) -> InviteStore {
    let cache_dir = app
        .mesh
        .get()
        .map(|runtime| runtime.cache_dir().to_path_buf())
        .unwrap_or_else(|| MeshPaths::from_env().cache_dir);
    InviteStore::new(&cache_dir)
}

/// How many invites are open now, for the `.mesh on --fresh` preview; a store that
/// cannot be read counts as none, since the preview only points at `.mesh invite list`.
pub(super) fn open_invite_count(ctx: &RequestContext) -> usize {
    invite_store(&ctx.app)
        .list(SystemTime::now())
        .map_or(0, |records| records.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::{StartedRuntime, derived_sighting, started_runtime, t_epoch};
    use crate::prompt::ScriptedPrompter;
    use crate::testing::TestConfigDirGuard;
    use serial_test::serial;

    fn code() -> InviteCode {
        InviteCode::new([7; 16], [9; 10])
    }

    #[test]
    fn created_text_sets_the_code_alone_on_an_indented_line() {
        let text = created_text(
            &code(),
            Some("Bob"),
            InviteScope::Session,
            1,
            INVITE_DEFAULT_LIFETIME,
            t_epoch(0),
        )
        .plain();

        assert_eq!(
            text,
            format!(
                "Invite code for Bob (one use, expires in 24h at 1970-01-02 00:00 UTC):\n\n  {}\n\nSend it to them yourself. They answer it from their Coyote and send you back a reply code; accepting that reply with `.mesh invite accept <reply-code>` trusts the one session that answered.\nAnyone holding this code can answer it, so share it only with them and accept only a reply code they sent you.\nIt names this session's address: after `.mesh on --fresh` it no longer reaches you. `.mesh invite list` shows your open invites.",
                code()
            )
        );
    }

    #[test]
    fn created_text_follows_the_uses_the_lifetime_and_the_scope() {
        let text = created_text(
            &code(),
            None,
            InviteScope::User,
            3,
            Duration::from_secs(90 * 60),
            t_epoch(0),
        )
        .plain();

        let first = text.lines().next().unwrap();
        assert_eq!(
            first,
            "Invite code (3 uses, expires in 90m at 1970-01-01 01:30 UTC):"
        );
        assert!(
            text.contains(
                "accepting that reply with `.mesh invite accept <reply-code>` trusts every session of the user who answered."
            ),
            "{text}"
        );
    }

    #[test]
    fn created_text_quotes_the_label_and_the_code_as_they_stand() {
        let text = created_text(
            &code(),
            Some(".mesh off"),
            InviteScope::Session,
            1,
            INVITE_DEFAULT_LIFETIME,
            t_epoch(0),
        );

        let slash = text.render(CommandPrefix::Slash);
        assert!(slash.starts_with("Invite code for .mesh off ("), "{slash}");
        assert!(slash.contains("`/mesh invite list`"), "{slash}");
        assert!(
            slash.contains("`/mesh invite accept <reply-code>`"),
            "{slash}"
        );
    }

    #[test]
    fn accepted_text_names_who_is_trusted_by_scope() {
        assert_eq!(
            accepted_text(InviteScope::Session, "bob / laptop", None).plain(),
            "bob / laptop is now trusted: that session can message you, ask your envoy and fetch the files you share."
        );
        assert_eq!(
            accepted_text(InviteScope::User, "bob", None).plain(),
            "bob is now trusted, every session of theirs, now and later."
        );
    }

    #[test]
    fn accepted_text_quotes_the_label_as_it_stands_right_after_trusted() {
        let session = accepted_text(InviteScope::Session, "bob / laptop", Some(".mesh off"));
        assert_eq!(
            session.render(CommandPrefix::Slash),
            "bob / laptop is now trusted (invite for .mesh off): that session can message you, ask your envoy and fetch the files you share."
        );
        assert_eq!(
            accepted_text(InviteScope::User, "bob", Some("Bob")).plain(),
            "bob is now trusted (invite for Bob), every session of theirs, now and later."
        );
    }

    #[test]
    fn a_lifetime_under_two_days_reads_in_hours() {
        for (secs, text) in [
            (90 * 60, "90m"),
            (3_600, "1h"),
            (86_400, "24h"),
            (36 * 3_600, "36h"),
            (2 * 86_400, "2d"),
            (30 * 86_400, "30d"),
        ] {
            assert_eq!(lifetime_text(Duration::from_secs(secs)), text);
        }
    }

    fn record(label: Option<&str>, scope: InviteScope, uses_left: u32) -> InviteRecord {
        InviteRecord {
            version: crate::mesh::invites::INVITE_RECORD_VERSION,
            token_sha256: "ab".repeat(32),
            created: Rfc3339::at(t_epoch(1_000)),
            expires: Rfc3339::at(t_epoch(1_000 + 86_400)),
            uses_left,
            scope,
            label: label.map(str::to_string),
        }
    }

    #[test]
    fn list_text_shows_each_open_invite_then_how_to_cancel_one() {
        let text = list_text(&rows(
            &[
                record(Some("Bob"), InviteScope::Session, 1),
                record(None, InviteScope::User, 3),
            ],
            t_epoch(1_000 + 3_600),
        ))
        .plain();

        let rows: Vec<Vec<&str>> = text
            .lines()
            .filter_map(|line| line.strip_prefix('│'))
            .map(|row| {
                row.trim_end_matches('│')
                    .split('┆')
                    .map(str::trim)
                    .collect()
            })
            .collect();
        assert_eq!(
            rows,
            [
                vec!["label", "trusts", "uses left", "expires", "made", "id"],
                vec!["Bob", "one session", "1", "in 23h", "1h ago", "ababab"],
                vec![
                    "(no label)",
                    "every session of their user",
                    "3",
                    "in 23h",
                    "1h ago",
                    "ababab"
                ],
            ]
        );
        assert_eq!(text.lines().last(), Some(INVITE_LIST_FOOTER));
    }

    #[test]
    fn list_text_of_no_invites_says_how_to_make_one() {
        assert_eq!(list_text(&[]).plain(), NO_OPEN_INVITES);
    }

    #[test]
    fn list_text_rounds_the_time_left_to_the_nearest_unit() {
        let now = t_epoch(1_000 + 86_400 - (2 * 3_600 - 1));
        let text = list_text(&rows(&[record(None, InviteScope::Session, 1)], now)).plain();
        assert!(text.contains("in 2h"), "{text}");
        assert!(!text.contains("in 1h"), "{text}");
    }

    fn rows(records: &[InviteRecord], now: SystemTime) -> Vec<InviteRow> {
        records
            .iter()
            .map(|record| InviteRow::new(record, now))
            .collect()
    }

    #[test]
    fn the_list_footer_names_every_way_to_cancel() {
        assert_eq!(
            INVITE_LIST_FOOTER,
            "Codes are never kept: cancel an invite with `.mesh invite cancel <label or id>`, or with its code; the rest expire on their own."
        );
    }

    #[test]
    fn the_ambiguous_refusal_names_the_word_and_every_id() {
        assert_eq!(
            ambiguous_invite_refusal("Bob", &["abcd11".to_string(), "abcd22".to_string()]),
            "More than one open invite matches 'Bob': abcd11, abcd22. Cancel it by its id."
        );
    }

    /// A mesh-off app whose invites live under the guard's pinned cache dir.
    struct OffMesh {
        _guard: TestConfigDirGuard,
        app: AppState,
        abort: AbortSignal,
        prompter: ScriptedPrompter,
    }

    impl OffMesh {
        fn new(tag: &str) -> Self {
            let guard = TestConfigDirGuard::new(tag);
            Self {
                _guard: guard,
                app: AppState::test_default(),
                abort: create_abort_signal(),
                prompter: ScriptedPrompter::refusing(),
            }
        }

        fn cx(&self) -> CoreCx<'_> {
            CoreCx {
                app: &self.app,
                abort: &self.abort,
                prompter: &self.prompter,
            }
        }

        fn store(&self) -> InviteStore {
            invite_store(&self.app)
        }

        fn open(&self, label: Option<&str>) -> InviteCode {
            self.store()
                .create(
                    [7; 16],
                    NewInvite {
                        scope: InviteScope::Session,
                        lifetime: Duration::from_secs(3_600),
                        uses: 1,
                        label: label.map(str::to_string),
                    },
                    SystemTime::now(),
                )
                .unwrap()
        }

        /// Replaces the store's file with open invites whose hashes start with the given
        /// hex, so a test can choose their ids.
        fn plant(&self, invites: &[(&str, Option<&str>)]) {
            let now = SystemTime::now();
            let lines: String = invites
                .iter()
                .map(|(head, label)| {
                    let record = InviteRecord {
                        version: crate::mesh::invites::INVITE_RECORD_VERSION,
                        token_sha256: format!("{head}{}", "0".repeat(64 - head.len())),
                        created: Rfc3339::at(now - Duration::from_secs(60)),
                        expires: Rfc3339::at(now + Duration::from_secs(3_600)),
                        uses_left: 1,
                        scope: InviteScope::Session,
                        label: label.map(str::to_string),
                    };
                    format!("{}\n", serde_json::to_string(&record).unwrap())
                })
                .collect();
            let store = self.store();
            fs::create_dir_all(store.path().parent().unwrap()).unwrap();
            fs::write(store.path(), lines).unwrap();
        }

        fn open_ids(&self) -> Vec<String> {
            invite_list_rows(&self.app, SystemTime::now())
                .unwrap()
                .into_iter()
                .map(|row| row.id)
                .collect()
        }

        fn cancel(&self, word: &str) -> Result<String, String> {
            invite_cancel_core(&self.cx(), word)
                .map(|outcome| outcome.text.plain())
                .map_err(|err| err.to_string())
        }
    }

    #[test]
    #[serial]
    fn cancel_core_takes_a_full_code_and_one_pasted_with_spaces() {
        let mesh = OffMesh::new("invite-cancel-code");
        let code = mesh.open(Some("Bob"));
        let pasted = mesh.open(None).to_string().replace('-', " ");

        assert_eq!(mesh.cancel(&code.to_string()), Ok(INVITE_CANCELLED.into()));
        assert_eq!(mesh.cancel(&pasted), Ok(INVITE_CANCELLED.into()));
        assert_eq!(mesh.cancel(&code.to_string()), Err(INVITE_NOT_FOUND.into()));
        assert!(mesh.open_ids().is_empty());
    }

    #[test]
    #[serial]
    fn cancel_core_gives_a_reply_code_the_decoders_refusal_even_when_a_label_matches() {
        let mesh = OffMesh::new("invite-cancel-reply");
        let reply = ReplyCode::new([7; 16], [1; 10]).to_string();
        mesh.open(Some(&reply));

        assert_eq!(
            mesh.cancel(&reply),
            Err("This is a reply code, not an invite code.".into())
        );
        assert_eq!(mesh.open_ids().len(), 1);
    }

    /// An invite code from a newer release, found by asking the decoder: the version
    /// symbol is bumped and the two checksum symbols are searched until they fit.
    fn newer_version_code() -> String {
        const SYMBOLS: &str = "0123456789ABCDEFGHJKMNPQRSTVWXYZ";
        let current = code().to_string();
        let mut symbols: Vec<char> = current["mesh-".len()..]
            .chars()
            .filter(|&c| c != '-')
            .collect();
        symbols[0] = '1';
        let last = symbols.len() - 1;
        for first in SYMBOLS.chars() {
            for second in SYMBOLS.chars() {
                symbols[last - 1] = first;
                symbols[last] = second;
                let text = format!("mesh-{}", symbols.iter().collect::<String>());
                if InviteCode::decode(&text).err() == Some(CodeError::UnknownVersion) {
                    return text;
                }
            }
        }
        panic!("no checksum makes {current} a newer-version invite code");
    }

    #[test]
    #[serial]
    fn cancel_core_gives_a_newer_version_code_the_decoders_refusal_even_when_a_label_matches() {
        let mesh = OffMesh::new("invite-cancel-newer");
        let newer = newer_version_code();
        mesh.open(Some(&newer));

        assert_eq!(
            mesh.cancel(&newer),
            Err(CodeError::UnknownVersion.to_string())
        );
        assert_eq!(mesh.open_ids().len(), 1);
    }

    #[test]
    #[serial]
    fn cancel_core_takes_an_exact_label_no_code_could_be() {
        let mesh = OffMesh::new("invite-cancel-label");
        let long = "the laptop in the meeting room on the third floor, by the window";
        assert!(long.len() > mesh.open(None).to_string().len());
        mesh.open(Some("Sam's laptop"));
        mesh.open(Some(long));

        assert_eq!(mesh.cancel("sam's laptop"), Err(INVITE_NOT_FOUND.into()));
        assert_eq!(mesh.cancel("Sam's laptop"), Ok(INVITE_CANCELLED.into()));
        assert_eq!(mesh.cancel(long), Ok(INVITE_CANCELLED.into()));
        assert_eq!(mesh.open_ids().len(), 1);
    }

    #[test]
    #[serial]
    fn cancel_core_takes_an_id_prefix_of_at_least_four_hex() {
        let mesh = OffMesh::new("invite-cancel-prefix");
        mesh.open(None);
        let id = mesh.open_ids().remove(0);

        assert_eq!(mesh.cancel(&id[..3]), Err(INVITE_NOT_FOUND.into()));
        assert_eq!(mesh.cancel(&id[..4]), Ok(INVITE_CANCELLED.into()));
        assert!(mesh.open_ids().is_empty());
    }

    #[test]
    #[serial]
    fn an_exact_hex_label_wins_over_an_id_prefix() {
        let mesh = OffMesh::new("invite-cancel-hex-label");
        mesh.plant(&[("cafe01", None), ("123456", Some("cafe"))]);

        assert_eq!(mesh.cancel("cafe"), Ok(INVITE_CANCELLED.into()));
        assert_eq!(mesh.open_ids(), ["cafe01"]);
    }

    #[test]
    #[serial]
    fn cancel_core_refuses_a_label_or_prefix_naming_more_than_one_invite() {
        let mesh = OffMesh::new("invite-cancel-ambiguous");
        mesh.plant(&[("abcd11", Some("Bob")), ("abcd22", Some("Bob"))]);

        assert_eq!(
            mesh.cancel("Bob"),
            Err(
                "More than one open invite matches 'Bob': abcd11, abcd22. Cancel it by its id."
                    .into()
            )
        );
        assert_eq!(
            mesh.cancel("abcd"),
            Err(
                "More than one open invite matches 'abcd': abcd11, abcd22. Cancel it by its id."
                    .into()
            )
        );
        assert_eq!(mesh.open_ids(), ["abcd11", "abcd22"]);
        assert_eq!(mesh.cancel("abcd2"), Ok(INVITE_CANCELLED.into()));
        assert_eq!(mesh.open_ids(), ["abcd11"]);
    }

    #[test]
    #[serial]
    fn text_that_matches_nothing_gets_the_decoders_error_only_when_meant_as_a_code() {
        let mesh = OffMesh::new("invite-cancel-nothing");
        mesh.open(Some("Bob"));

        for garbage in ["mesh-bogus", "MESH-ab12-cd34"] {
            assert_eq!(
                mesh.cancel(garbage),
                Err(InviteCode::decode(garbage).unwrap_err().to_string()),
                "{garbage}"
            );
        }
        for word in ["bogus", "Bobby", "fff"] {
            assert_eq!(mesh.cancel(word), Err(INVITE_NOT_FOUND.into()), "{word}");
        }
        assert_eq!(mesh.open_ids().len(), 1);
    }

    #[test]
    #[serial]
    fn invite_list_rows_carry_each_open_invite_and_its_id() {
        let mesh = OffMesh::new("invite-list-rows");
        mesh.plant(&[("3fa9c1", Some("Sam")), ("abcdef", None)]);

        let rows = invite_list_rows(&mesh.app, SystemTime::now()).unwrap();

        let row = &rows[0];
        assert_eq!(row.label.as_deref(), Some("Sam"));
        assert_eq!(row.trusts, InviteScope::Session);
        assert_eq!(row.uses_left, 1);
        assert!(
            row.expires_in
                .is_some_and(|left| left <= Duration::from_secs(3_600))
        );
        assert!(
            row.made_ago
                .is_some_and(|ago| ago >= Duration::from_secs(60))
        );
        assert_eq!(row.id, "3fa9c1");
        assert_eq!(rows[1].label, None);
        assert_eq!(rows[1].id, "abcdef");
        let text = list_text(&rows).plain();
        assert!(text.contains("3fa9c1") && text.contains("abcdef"), "{text}");
    }

    #[test]
    #[serial]
    fn create_and_accept_refuse_with_the_mesh_off() {
        let mesh = OffMesh::new("invite-cores-off");
        let invite = NewInvite {
            scope: InviteScope::Session,
            lifetime: INVITE_DEFAULT_LIFETIME,
            uses: 1,
            label: None,
        };

        let Err(err) = invite_create_core(&mesh.cx(), invite) else {
            panic!("an invite was made with the mesh off");
        };
        assert_eq!(err.to_string(), MESH_OFF);
        let reply = ReplyCode::new([7; 16], [1; 10]).to_string();
        let Err(err) = invite_accept_confirm(&mesh.app, &reply) else {
            panic!("a reply was accepted with the mesh off");
        };
        assert_eq!(err.to_string(), MESH_OFF);
        let Err(err) = invite_accept_confirm(&mesh.app, &code().to_string()) else {
            panic!("an invite code was taken for a reply code");
        };
        assert_eq!(err.to_string(), "This is an invite code, not a reply code.");
        assert!(mesh.open_ids().is_empty());
    }

    /// A running node and the app it is installed in.
    struct OnMesh {
        _guard: TestConfigDirGuard,
        started: StartedRuntime,
        app: AppState,
        abort: AbortSignal,
        prompter: ScriptedPrompter,
    }

    impl OnMesh {
        async fn start(tag: &str) -> Self {
            let guard = TestConfigDirGuard::new(tag);
            let started = started_runtime(tag).await;
            let app = AppState::test_default();
            app.mesh.install(started.runtime.clone()).unwrap();
            Self {
                _guard: guard,
                started,
                app,
                abort: create_abort_signal(),
                prompter: ScriptedPrompter::refusing(),
            }
        }

        fn cx(&self) -> CoreCx<'_> {
            CoreCx {
                app: &self.app,
                abort: &self.abort,
                prompter: &self.prompter,
            }
        }

        fn invite(&self, label: Option<&str>) -> InviteCode {
            let invite = NewInvite {
                scope: InviteScope::Session,
                lifetime: INVITE_DEFAULT_LIFETIME,
                uses: 1,
                label: label.map(str::to_string),
            };
            code_in(&invite_create_core(&self.cx(), invite).unwrap().text.plain())
        }

        fn own_address(&self) -> [u8; 16] {
            decode_hex(&self.started.runtime.current_destination_hash())
                .unwrap()
                .try_into()
                .unwrap()
        }

        async fn stop(self) {
            assert!(self.app.mesh.stop().await.unwrap());
            self.started.relay_handle.abort();
        }
    }

    /// The code `created_text` sets alone on its indented line.
    fn code_in(text: &str) -> InviteCode {
        let line = text.lines().find_map(|line| line.strip_prefix("  "));
        InviteCode::decode(line.expect("the text has no code line")).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn create_core_makes_the_invite_and_reports_its_code() {
        let mesh = OnMesh::start("invite-create-core").await;
        let invite = NewInvite {
            scope: InviteScope::User,
            lifetime: Duration::from_secs(3_600),
            uses: 2,
            label: Some("Bob".to_string()),
        };

        let outcome = invite_create_core(&mesh.cx(), invite).unwrap();

        let text = outcome.text.plain();
        assert!(outcome.warnings.is_empty());
        assert!(
            text.starts_with("Invite code for Bob (2 uses, expires in 1h at "),
            "{text}"
        );
        let code = code_in(&text);
        assert_eq!(code.session_address(), &mesh.own_address());
        let rows = invite_list_rows(&mesh.app, SystemTime::now()).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].label.as_deref(), Some("Bob"));
        assert_eq!(rows[0].trusts, InviteScope::User);
        assert_eq!(rows[0].uses_left, 2);
        assert_eq!(rows[0].id, hex_lower(&Sha256::digest(code.token()))[..6]);
        mesh.stop().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn accept_refuses_its_own_session_and_a_closed_invite_then_trusts_who_answered() {
        let mesh = OnMesh::start("invite-accept-core").await;
        let code = mesh.invite(Some("Bob"));
        let sighting = derived_sighting("invite-accept-core-bob", Some("Bob"));
        let bob = sighting.destination_hash.clone();
        mesh.started
            .runtime
            .peers()
            .observe(sighting, SystemTime::now());
        let reply_from = |address: [u8; 16], code: &InviteCode| {
            ReplyCode::new(address, *code.token()).to_string()
        };
        let bob_address: [u8; 16] = decode_hex(&bob).unwrap().try_into().unwrap();

        let Err(err) = invite_accept_confirm(&mesh.app, &reply_from(mesh.own_address(), &code))
        else {
            panic!("this session's own reply was taken");
        };
        assert_eq!(err.to_string(), AcceptRefusal::OwnSession.to_string());

        let never_made = InviteCode::new([7; 16], [3; 10]);
        let pending =
            invite_accept_confirm(&mesh.app, &reply_from(bob_address, &never_made)).unwrap();
        let Err(err) = invite_accept_core(&mesh.cx(), pending).await else {
            panic!("a reply to no open invite was accepted");
        };
        assert_eq!(err.to_string(), AcceptRefusal::NoOpenInvite.to_string());
        assert_eq!(
            invite_list_rows(&mesh.app, SystemTime::now()).unwrap()[0].uses_left,
            1
        );

        let pending = invite_accept_confirm(&mesh.app, &reply_from(bob_address, &code)).unwrap();
        let outcome = invite_accept_core(&mesh.cx(), pending).await.unwrap();

        let who = session_who(&mesh.app, &mesh.started.runtime.trust(), &bob).to_string();
        assert_eq!(
            outcome.text.plain(),
            accepted_text(InviteScope::Session, &who, Some("Bob")).plain()
        );
        assert!(outcome.warnings.is_empty());
        assert!(
            invite_list_rows(&mesh.app, SystemTime::now())
                .unwrap()
                .is_empty()
        );
        mesh.stop().await;
    }
}
