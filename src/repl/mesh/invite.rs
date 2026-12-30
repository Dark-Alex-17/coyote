use super::*;

use crate::mesh::invite::{AcceptOutcome, AcceptRefusal, InviteCode, ReplyCode, accept_reply};
use crate::mesh::invites::{InviteRecord, InviteScope, InviteStore, NewInvite};
use crate::mesh::span_text_nearest;

pub(super) const INVITE_MAX_USES: u32 = 100;
pub(super) const INVITE_MAX_LIFETIME: Duration = Duration::from_secs(30 * 86_400);
const INVITE_DEFAULT_LIFETIME: Duration = Duration::from_secs(24 * 3_600);

pub(super) const INVITE_NOT_FOUND: &str =
    "That code does not match an open invite. Invites expire, get used up and can be cancelled.";
pub(super) const INVITE_CANCELLED: &str = "Invite cancelled; its code no longer works.";
pub(super) const NO_OPEN_INVITES: &str = "No open invites; make one with `.mesh invite`.";
const INVITE_LIST_FOOTER: &str = "Codes are never kept, so only whoever holds one can cancel it with `.mesh invite cancel <code>`; the rest expire on their own.";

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
    let runtime = live(ctx)?;
    let address = own_address(&runtime)?;
    let scope = if args.user {
        InviteScope::User
    } else {
        InviteScope::Session
    };
    let lifetime = args.expires.unwrap_or(INVITE_DEFAULT_LIFETIME);
    let uses = args.uses.unwrap_or(1);
    let now = SystemTime::now();
    let invite = NewInvite {
        scope,
        lifetime,
        uses,
        label: args.label.clone(),
    };
    let code = InviteStore::new(runtime.cache_dir()).create(address, invite, now)?;
    MeshOutput.say(created_text(
        &code,
        args.label.as_deref(),
        scope,
        uses,
        lifetime,
        now,
    ));
    Ok(())
}

fn own_address(runtime: &MeshRuntime) -> Result<[u8; 16]> {
    decode_hex(&runtime.current_destination_hash())
        .and_then(|bytes| <[u8; 16]>::try_from(bytes).ok())
        .ok_or_else(|| {
            anyhow!(
                "This session's address could not be read; run `.mesh off` and `.mesh on`, then try again."
            )
        })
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
        InviteScope::Session => "the one session that answered",
        InviteScope::User => "every session of the user who answered",
    };
    let code = code.to_string();
    let head = match label {
        Some(_) => "Invite code for {label} {terms}:",
        None => "Invite code {terms}:",
    };
    NoticeText::from_template(
        &format!(
            "{head}\n\n  {{code}}\n\nSend it to them yourself. They answer it from their Coyote and send you back a reply code; accepting that reply with `.mesh invite accept <reply-code>` trusts {{trusts}}.\nAnyone holding this code can answer it, so share it only with them and accept only a reply code they sent you.\nIt names this session's address: after `.mesh on --fresh` it no longer reaches you. `.mesh invite list` shows your open invites."
        ),
        &[("terms", &terms), ("trusts", trusts)],
        &[("label", label.unwrap_or_default()), ("code", &code)],
    )
}

/// `older_than_text`, except that a lifetime under two days reads in hours, so the
/// default reads `24h` as the help says.
fn lifetime_text(lifetime: Duration) -> String {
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
    let now = SystemTime::now();
    let records = invite_store(ctx).list(now)?;
    MeshOutput.say(list_text(&records, now));
    Ok(())
}

/// The open invites as a table, the labels quoted as they stand, then how to cancel one.
pub(super) fn list_text(records: &[InviteRecord], now: SystemTime) -> NoticeText {
    if records.is_empty() {
        return NoticeText::from(NO_OPEN_INVITES);
    }
    let mut table = mesh_table(&["label", "trusts", "uses left", "expires", "made"]);
    for record in records {
        let expires = record
            .expires
            .time()
            .and_then(|expires| expires.duration_since(now).ok())
            .map(|left| format!("in {}", span_text_nearest(left)))
            .unwrap_or_else(|| "unknown".to_string());
        let made = record
            .created
            .time()
            .map(|created| age_text(now, created))
            .unwrap_or_else(|| "unknown".to_string());
        let trusts = match record.scope {
            InviteScope::Session => "one session",
            InviteScope::User => "every session of their user",
        };
        table.add_row([
            record
                .label
                .clone()
                .unwrap_or_else(|| "(no label)".to_string()),
            trusts.to_string(),
            record.uses_left.to_string(),
            expires,
            made,
        ]);
    }
    NoticeText::default()
        .peer(table.to_string())
        .frame(format!("\n{INVITE_LIST_FOOTER}"))
}

/// Works with the mesh off. The whole of `rest` is the code, since a pasted code may
/// carry spaces.
pub(super) fn invite_cancel(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("invite", "cancel");
        return Ok(());
    };
    let code = InviteCode::decode(rest)?;
    if !invite_store(ctx).cancel(code.token(), SystemTime::now())? {
        bail!(INVITE_NOT_FOUND);
    }
    out_text(INVITE_CANCELLED);
    Ok(())
}

/// The whole of `rest` is the reply code, as for `invite_cancel`. Every refusal before
/// `accept_reply` spends no use; a blocked session is refused because trusting it would
/// lift the block.
pub(super) async fn invite_accept(
    ctx: &RequestContext,
    abort_signal: &AbortSignal,
    rest: Option<&str>,
) -> Result<()> {
    let Some(rest) = rest else {
        MeshOutput.usage("invite", "accept");
        return Ok(());
    };
    let reply = ReplyCode::decode(rest)?;
    let runtime = live(ctx)?;
    let own_session = own_address(&runtime)?;
    if *reply.session_address() == own_session {
        bail!(AcceptRefusal::OwnSession.to_string());
    }
    let destination = hex_lower(reply.session_address());
    let store = runtime.trust();
    if session_blocked(&store, &destination) {
        bail!(
            "You blocked this session ({}). Unblock it with `.mesh access unblock session {}` first if you want to accept their reply code.",
            session_who(&ctx.app, &store, &destination),
            short(&destination)
        );
    }
    if runtime.peer_row(&destination).is_none() {
        match heard_or_missed(&runtime, &destination, TRUST_REFUSAL_TAIL, abort_signal).await? {
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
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
        &*ctx.app.mesh,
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
    reset_knock_surfacing(&ctx.app, &identity);
    let who = match scope {
        InviteScope::Session => {
            fetch_cards_after_grant(&ctx.app, &identity, Some(&destination));
            session_who(&ctx.app, &store, &destination).to_string()
        }
        InviteScope::User => {
            fetch_cards_after_grant(&ctx.app, &identity, None);
            runtime.namer().user(Some(&identity))
        }
    };
    MeshOutput.say(accepted_text(scope, &who, label.as_deref()));
    Ok(())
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
fn invite_store(ctx: &RequestContext) -> InviteStore {
    let cache_dir = ctx
        .app
        .mesh
        .get()
        .map(|runtime| runtime.cache_dir().to_path_buf())
        .unwrap_or_else(|| MeshPaths::from_env().cache_dir);
    InviteStore::new(&cache_dir)
}

/// How many invites are open now, for the `.mesh on --fresh` preview; a store that
/// cannot be read counts as none, since the preview only points at `.mesh invite list`.
pub(super) fn open_invite_count(ctx: &RequestContext) -> usize {
    invite_store(ctx)
        .list(SystemTime::now())
        .map_or(0, |records| records.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::t_epoch;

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
        let text = list_text(
            &[
                record(Some("Bob"), InviteScope::Session, 1),
                record(None, InviteScope::User, 3),
            ],
            t_epoch(1_000 + 3_600),
        )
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
                vec!["label", "trusts", "uses left", "expires", "made"],
                vec!["Bob", "one session", "1", "in 23h", "1h ago"],
                vec![
                    "(no label)",
                    "every session of their user",
                    "3",
                    "in 23h",
                    "1h ago"
                ],
            ]
        );
        assert_eq!(text.lines().last(), Some(INVITE_LIST_FOOTER));
    }

    #[test]
    fn list_text_of_no_invites_says_how_to_make_one() {
        assert_eq!(list_text(&[], t_epoch(0)).plain(), NO_OPEN_INVITES);
    }

    #[test]
    fn list_text_rounds_the_time_left_to_the_nearest_unit() {
        let now = t_epoch(1_000 + 86_400 - (2 * 3_600 - 1));
        let text = list_text(&[record(None, InviteScope::Session, 1)], now).plain();
        assert!(text.contains("in 2h"), "{text}");
        assert!(!text.contains("in 1h"), "{text}");
    }
}
