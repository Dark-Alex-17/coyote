use super::memory::NotSharedReason;
use crate::mesh::notify::NoticeText;
use crate::mesh::rfc3339_utc;

/// Appended to an `AlreadyFetched` refusal when the staged copy has since been
/// removed, by the REPL and the tool alike.
pub(crate) const GONE_COPY_TAIL: &str = " That copy is no longer at that path.";

/// The refusal the REPL prints for a `not_shared` answer: `peer` names the session as
/// `<user> / <session> (<dest8>)`, `dest8` is the short destination a command takes,
/// `shown` the path as the REPL displays it and `path` the raw one a `.mesh files allow`
/// would take. The name, the paths and the staged location are the peer's words, so they
/// are quoted as they stand while the rest follows the command prefix.
pub(crate) fn not_shared_sentence(
    peer: &str,
    dest8: &str,
    shown: &str,
    path: &str,
    reason: &NotSharedReason,
) -> NoticeText {
    let quoted = [("peer", peer), ("shown", shown), ("path", path)];
    match reason {
        NotSharedReason::AlreadyFetched { staged, .. } => NoticeText::from_template(
            "`{shown}` was a one-time attachment from {peer} and you already fetched it (staged at {staged}). Ask for it again with .mesh messaging send {dest8} if you need a fresh copy.",
            &[("dest8", dest8)],
            &[
                ("peer", peer),
                ("shown", shown),
                ("staged", &staged.display().to_string()),
            ],
        ),
        NotSharedReason::GrantExpired { expires } => NoticeText::from_template(
            "The grant for `{shown}` from {peer} expired at {expires}; ask again with mesh__request_access, or ask the user of {peer} to run .mesh files allow {path}.",
            &[("expires", &rfc3339_utc(*expires))],
            &quoted,
        ),
        NotSharedReason::PeerWithoutFetch => NoticeText::from_template(
            "{peer} does not share files; it may run an older Coyote or have sharing off. .mesh people info {dest8} shows what its last status card advertises; ask the user of {peer} to upgrade or turn sharing on, then try again.",
            &[("dest8", dest8)],
            &[("peer", peer)],
        ),
        NotSharedReason::Unknown => NoticeText::from_template(
            "{peer} did not serve `{shown}`: either it is not shared with you or it does not exist there - a session never says which. To get it, ask the user of {peer} to run .mesh files allow {path}, or let the model request access with mesh__request_access.",
            &[],
            &quoted,
        ),
    }
}

/// The `message` the mesh__fetch tool gives the model for a `not_shared` answer: each
/// arm names the one thing to do next and the `mesh__request_access` call the result's
/// `next_action` spells out. `PeerWithoutFetch` reads as `Unknown`, since a `not_shared`
/// answer never carries it; the tool reports a peer without file service from the
/// refusal that says so. `peer` names the session in local words only.
pub(crate) fn not_shared_tool_message(peer: &str, shown: &str, reason: &NotSharedReason) -> String {
    match reason {
        NotSharedReason::AlreadyFetched { .. } => format!(
            "`{shown}` was a one-time attachment from {peer} and you already fetched it; read it at `already_staged_at`. A fresh copy needs that session to attach it again; the mesh__request_access call in next_action asks its human."
        ),
        NotSharedReason::GrantExpired { expires } => format!(
            "The grant for `{shown}` from {peer} expired at {expires}; ask again with the mesh__request_access call in next_action; its human decides.",
            expires = rfc3339_utc(*expires)
        ),
        NotSharedReason::PeerWithoutFetch | NotSharedReason::Unknown => format!(
            "{peer} did not serve `{shown}`: either it is not shared with you or it does not exist there - a session never says which. Ask for it with the mesh__request_access call in next_action; its human decides. Do not ask that session's envoy for the file in free text."
        ),
    }
}

/// The mesh__fetch tool's `message` for a spent attachment `spent_attachment` answered
/// before the peer was asked; the result's `next_action` is the mesh__list call named
/// here, since only a fresh listing can show the peer serving the path another way.
pub(crate) fn spent_attachment_tool_message(
    peer: &str,
    shown: &str,
    staged_present: bool,
) -> String {
    let gone = if staged_present { "" } else { GONE_COPY_TAIL };
    format!(
        "`{shown}` was a one-time attachment from {peer} and you already fetched it; read it at `already_staged_at`.{gone} This was answered from your own records without asking that session. If it now shares the file some other way, a mesh__list call that lists the path (start with the one in next_action and follow its cursor if needed) lets a fetch after that ask the session; a fresh one-time copy needs that session to attach it again, which mesh__request_access asks its human for."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn the_not_shared_sentence_names_what_you_know_in_session_words() {
        let expires = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let sentence = |reason| {
            not_shared_sentence(
                "Alice / notes (abcd1234)",
                "abcd1234",
                "docs/a.md",
                "docs/a.md",
                &reason,
            )
            .plain()
        };
        assert_eq!(
            sentence(NotSharedReason::Unknown),
            "Alice / notes (abcd1234) did not serve `docs/a.md`: either it is not shared with you or it does not exist there - a session never says which. To get it, ask the user of Alice / notes (abcd1234) to run .mesh files allow docs/a.md, or let the model request access with mesh__request_access."
        );
        assert_eq!(
            sentence(NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from("/inbox/peer/docs/a.md"),
            }),
            "`docs/a.md` was a one-time attachment from Alice / notes (abcd1234) and you already fetched it (staged at /inbox/peer/docs/a.md). Ask for it again with .mesh messaging send abcd1234 if you need a fresh copy."
        );
        assert_eq!(
            sentence(NotSharedReason::GrantExpired { expires }),
            format!(
                "The grant for `docs/a.md` from Alice / notes (abcd1234) expired at {}; ask again with mesh__request_access, or ask the user of Alice / notes (abcd1234) to run .mesh files allow docs/a.md.",
                rfc3339_utc(expires)
            )
        );
        assert_eq!(
            sentence(NotSharedReason::PeerWithoutFetch),
            "Alice / notes (abcd1234) does not share files; it may run an older Coyote or have sharing off. .mesh people info abcd1234 shows what its last status card advertises; ask the user of Alice / notes (abcd1234) to upgrade or turn sharing on, then try again."
        );
        for reason in [
            NotSharedReason::Unknown,
            NotSharedReason::PeerWithoutFetch,
            NotSharedReason::GrantExpired { expires },
            NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from("/inbox/peer/docs/a.md"),
            },
        ] {
            let text = sentence(reason).to_ascii_lowercase();
            for word in ["this node", "that node", "instance", "knock"] {
                assert!(!text.contains(word), "{word:?}: {text}");
            }
        }
    }

    mod not_shared_quoting_tests {
        use super::*;
        use crate::config::CommandPrefix;

        #[test]
        fn a_peer_named_path_keeps_its_dots_while_the_hints_slash() {
            let expires = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
            let sentence = |reason| {
                not_shared_sentence(".mesh / x", "abcd1234", ".vault", ".session", &reason)
            };
            let unknown = sentence(NotSharedReason::Unknown);
            let today = ".mesh / x did not serve `.vault`: either it is not shared with you or it does not exist there - a session never says which. To get it, ask the user of .mesh / x to run .mesh files allow .session, or let the model request access with mesh__request_access.";
            assert_eq!(unknown.render(CommandPrefix::Dot), today);
            assert_eq!(
                unknown.render(CommandPrefix::Slash),
                today.replace(".mesh files allow", "/mesh files allow")
            );
            let fetched = sentence(NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from(".mesh access trust x"),
            });
            assert_eq!(
                fetched.render(CommandPrefix::Slash),
                "`.vault` was a one-time attachment from .mesh / x and you already fetched it (staged at .mesh access trust x). Ask for it again with /mesh messaging send abcd1234 if you need a fresh copy."
            );
            let expired = sentence(NotSharedReason::GrantExpired { expires });
            assert_eq!(
                expired.render(CommandPrefix::Slash),
                format!(
                    "The grant for `.vault` from .mesh / x expired at {}; ask again with mesh__request_access, or ask the user of .mesh / x to run /mesh files allow .session.",
                    rfc3339_utc(expires)
                )
            );
        }
    }

    #[test]
    fn the_tool_message_gives_the_model_one_next_step_per_reason() {
        let expires = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let message = |reason| not_shared_tool_message("abcd1234", "docs/a.md", &reason);
        let unknown = "abcd1234 did not serve `docs/a.md`: either it is not shared with you or it does not exist there - a session never says which. Ask for it with the mesh__request_access call in next_action; its human decides. Do not ask that session's envoy for the file in free text.";
        assert_eq!(message(NotSharedReason::Unknown), unknown);
        assert_eq!(
            message(NotSharedReason::PeerWithoutFetch),
            unknown,
            "a not_shared answer never carries PeerWithoutFetch; the tool reads it as unknown"
        );
        assert_eq!(
            message(NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from("/inbox/peer/docs/a.md"),
            }),
            "`docs/a.md` was a one-time attachment from abcd1234 and you already fetched it; read it at `already_staged_at`. A fresh copy needs that session to attach it again; the mesh__request_access call in next_action asks its human."
        );
        assert_eq!(
            message(NotSharedReason::GrantExpired { expires }),
            format!(
                "The grant for `docs/a.md` from abcd1234 expired at {}; ask again with the mesh__request_access call in next_action; its human decides.",
                rfc3339_utc(expires)
            )
        );
        for reason in [
            NotSharedReason::Unknown,
            NotSharedReason::AlreadyFetched {
                message_id: "m-1".to_string(),
                staged: PathBuf::from("/inbox/peer/docs/a.md"),
            },
            NotSharedReason::GrantExpired { expires },
        ] {
            assert_eq!(
                message(reason.clone())
                    .matches("mesh__request_access")
                    .count(),
                1,
                "{reason:?} names the call once"
            );
        }
    }

    /// The REPL's `not_shared` sentence and the tool's message open each reason with the
    /// same words and speak of sessions and their users, never of a peer; so do the
    /// REPL's sentence for a session that serves no files and the tool's message for an
    /// attachment already fetched.
    #[test]
    fn the_not_shared_sentence_and_tool_message_read_as_twins() {
        let speaks_of_a_peer = |text: &str| {
            let text = format!(" {}", text.to_ascii_lowercase());
            [" peer ", " peer.", " peer,", " peer;", "peer's", "the peer"]
                .iter()
                .any(|word| text.contains(word))
        };
        let expires = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let fetched = NotSharedReason::AlreadyFetched {
            message_id: "m-1".to_string(),
            staged: PathBuf::from("/inbox/abcd1234/docs/a.md"),
        };
        for (reason, head) in [
            (
                NotSharedReason::Unknown,
                "abcd1234 did not serve `docs/a.md`: either it is not shared with you or it does not exist there - a session never says which. ".to_string(),
            ),
            (
                fetched,
                "`docs/a.md` was a one-time attachment from abcd1234 and you already fetched it".to_string(),
            ),
            (
                NotSharedReason::GrantExpired { expires },
                format!(
                    "The grant for `docs/a.md` from abcd1234 expired at {}; ask again with ",
                    rfc3339_utc(expires)
                ),
            ),
        ] {
            let sentence =
                not_shared_sentence("abcd1234", "abcd1234", "docs/a.md", "docs/a.md", &reason)
                    .plain();
            let message = not_shared_tool_message("abcd1234", "docs/a.md", &reason);
            for text in [&sentence, &message] {
                assert!(text.starts_with(&head), "{reason:?}: {text}");
                assert!(!speaks_of_a_peer(text), "{text}");
            }
        }
        let without_fetch = not_shared_sentence(
            "abcd1234",
            "abcd1234",
            "docs/a.md",
            "docs/a.md",
            &NotSharedReason::PeerWithoutFetch,
        )
        .plain();
        for staged_present in [true, false] {
            let spent = spent_attachment_tool_message("abcd1234", "docs/a.md", staged_present);
            assert!(!speaks_of_a_peer(&spent), "{spent}");
        }
        assert!(!speaks_of_a_peer(&without_fetch), "{without_fetch}");
        let message = not_shared_tool_message("abcd1234", "docs/a.md", &NotSharedReason::Unknown);
        assert!(
            message.ends_with("Do not ask that session's envoy for the file in free text."),
            "{message}"
        );
    }
}
