//! The sentence every surface shows when a peer refuses a request or stays silent once
//! the link is up, with the `next_action` that goes with it. Either way the remedy is on
//! the peer's side, so the sentence names the command its owner runs.

use crate::mesh::display_text;
use crate::mesh::notify::NoticeText;
use crate::mesh::people::{WHO_MAX_CHARS, hash_after};
use crate::mesh::request::short;

use serde::Serialize;
use serde::ser::SerializeStruct;
use std::fmt;

/// How a peer turned down a request this node's own trust gate let through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DeclineKind {
    /// The peer answered `NoAccess`: it knows this identity but has not trusted the
    /// instance that asked.
    Refused,
    /// The peer opened the link and then said nothing. A Coyote answers every identity
    /// it trusts, even with a refusal, and stays silent to one it does not know or has
    /// blocked, so silence after the link came up most likely means the remedy is on the
    /// peer's side, as a refusal does; a lost answer reads the same, which is why the
    /// sentence hedges.
    Silent,
}

/// A peer that refused or did not answer a request. Either way the remedy is on its
/// side, and every surface (REPL, hook, tool result) says so with the same words. The
/// display name is the only peer-written text; the constructors and `named` clean it,
/// and the fields stay private so nothing else can file a raw one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PeerDecline {
    kind: DeclineKind,
    destination: String,
    display_name: Option<String>,
    own_destination: String,
}

impl PeerDecline {
    /// `display_name` is how this node names the peer, `<user> / <session>`.
    pub(crate) fn refused(
        destination: &str,
        display_name: Option<&str>,
        own_destination: String,
    ) -> Self {
        Self {
            kind: DeclineKind::Refused,
            destination: destination.to_string(),
            display_name: display_name.and_then(|name| display_text(name, WHO_MAX_CHARS)),
            own_destination,
        }
    }

    /// The peer opened the link and then said nothing; `named` names it.
    pub(crate) fn silent(destination: &str, own_destination: String) -> Self {
        Self {
            kind: DeclineKind::Silent,
            destination: destination.to_string(),
            display_name: None,
            own_destination,
        }
    }

    /// The same decline with the peer named `<user> / <session>`.
    pub(crate) fn named(mut self, display_name: Option<&str>) -> Self {
        self.display_name = display_name.and_then(|name| display_text(name, WHO_MAX_CHARS));
        self
    }

    /// Whether the peer refused or stayed silent.
    pub(crate) fn kind(&self) -> DeclineKind {
        self.kind
    }

    /// The sentence as the terminal shows it, the peer's name its only peer run.
    pub(crate) fn notice(&self) -> NoticeText {
        name_quoted(&self.to_string(), self.display_name.as_deref())
    }

    /// The sentence without the session's name, for a line that has named it already.
    pub(crate) fn unnamed_text(&self) -> String {
        match self.kind {
            DeclineKind::Refused => {
                let full = self.to_string();
                full.strip_prefix(&self.named_peer())
                    .map(|rest| rest.trim_start().to_string())
                    .unwrap_or(full)
            }
            DeclineKind::Silent => self.to_string().replacen(
                &format!("no answer from {}:", self.named_peer()),
                "no answer:",
                1,
            ),
        }
    }

    /// What the model can still do about it, for a tool result's `next_action`. A
    /// default-closed refusal already filed the request as a request to be trusted on the
    /// peer, so nothing here is left to send; a peer that blocked this session, or one
    /// that saw your key change, filed none, and the wire does not say which it was. A
    /// peer that stays silent filed no knock, so nothing reached its owner.
    pub(crate) fn next_action(&self) -> String {
        match self.kind {
            DeclineKind::Refused => format!(
                "Nothing on your side unblocks it: ask the user of {} to run .mesh access trust session {}; unless they blocked this session or saw your key change, the request already reached them as a request to be trusted (.mesh access requests on their side).",
                self.named_peer(),
                self.own_destination
            ),
            DeclineKind::Silent => format!(
                "Nothing on your side lifts it: ask the user of {} to run .mesh access trust session {} (or .mesh access unblock session {} if they blocked this session); that session did not answer, so nothing reached them.",
                self.named_peer(),
                self.own_destination,
                self.own_destination
            ),
        }
    }

    fn named_peer(&self) -> String {
        named_peer(&self.destination, self.display_name.as_deref())
    }
}

/// The peer as the sentences name it: `"<user> / <session>" (<dest8>)`, without the
/// hash when the name already ends on it (a session with no name of its own reads
/// `<user> / <dest8>`), or the short hash alone when no name was given.
fn named_peer(destination: &str, display_name: Option<&str>) -> String {
    let dest8 = short(destination);
    match display_name {
        Some(name) => {
            let quoted = format!("\"{}\"", name.replace('"', "'"));
            format!("{quoted}{}", hash_after(name, destination))
        }
        None => dest8.to_string(),
    }
}

/// As a tool result carries it: the `kind` a tool gives the decline, the sentence, and
/// what the model can still do.
impl Serialize for PeerDecline {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let (name, kind) = match self.kind {
            DeclineKind::Refused => ("RemoteRefusal", "refused"),
            DeclineKind::Silent => ("NoAnswer", "no_answer"),
        };
        let mut state = serializer.serialize_struct(name, 3)?;
        state.serialize_field("kind", kind)?;
        state.serialize_field("message", &self.to_string())?;
        state.serialize_field("next_action", &self.next_action())?;
        state.end()
    }
}

/// The name is quoted and any quote inside it becomes an apostrophe, as `knock_text`
/// does, so peer text cannot close its own quotes and pose as the sentences after it,
/// which are this node's own.
impl fmt::Display for PeerDecline {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.kind {
            DeclineKind::Refused => {
                f.write_str(&self.named_peer())?;
                write!(
                    f,
                    " refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)",
                    own = self.own_destination
                )
            }
            DeclineKind::Silent => write!(
                f,
                "no answer from {}: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session).",
                self.named_peer(),
                own = self.own_destination
            ),
        }
    }
}

/// An error that can carry a peer's decline. In a log line the decline names the peer by
/// its short hash alone, never by the `<user> / <session>` name the user is shown, which
/// can be one of the user's own aliases.
pub(crate) trait DeclineLog: fmt::Display + Sized {
    fn declined(&self) -> Option<&PeerDecline>;
    fn with_decline(&self, decline: PeerDecline) -> Self;
    fn decline_log_text(&self) -> String {
        match self.declined() {
            Some(decline) => self.with_decline(decline.clone().named(None)).to_string(),
            None => self.to_string(),
        }
    }
}

/// `sentence` with the first quoted `display_name` in it, as the sentences quote it, kept
/// as a peer run and the rest as this node's own text, so every command in it follows
/// the prefix while the name stays as written.
fn name_quoted(sentence: &str, display_name: Option<&str>) -> NoticeText {
    let Some(name) = display_name.map(|name| name.replace('"', "'")) else {
        return NoticeText::from(sentence);
    };
    match sentence.split_once(&format!("\"{name}\"")) {
        Some((before, after)) => NoticeText::from(format!("{before}\""))
            .peer(name)
            .frame(format!("\"{after}")),
        None => NoticeText::from(sentence),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_answer_names_the_peer_and_the_command_its_owner_runs() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let no_answer = PeerDecline::silent(&peer, own.clone());

        assert_eq!(
            no_answer.to_string(),
            format!(
                "no answer from bbbbbbbb: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
            )
        );
        let next = no_answer.next_action();
        assert!(next.is_ascii(), "{next}");
        assert!(
            next.contains(&format!(".mesh access trust session {own}")),
            "{next}"
        );
        assert!(!next.contains("knock"), "silence filed no knock: {next}");
    }

    #[test]
    fn a_refusal_and_a_silence_each_carry_their_own_next_action() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);

        assert_eq!(
            PeerDecline::refused(&peer, Some("Bea"), own.clone()).next_action(),
            format!(
                "Nothing on your side unblocks it: ask the user of \"Bea\" (bbbbbbbb) to run .mesh access trust session {own}; unless they blocked this session or saw your key change, the request already reached them as a request to be trusted (.mesh access requests on their side)."
            )
        );
        assert_eq!(
            PeerDecline::refused(&peer, None, own.clone()).next_action(),
            format!(
                "Nothing on your side unblocks it: ask the user of bbbbbbbb to run .mesh access trust session {own}; unless they blocked this session or saw your key change, the request already reached them as a request to be trusted (.mesh access requests on their side)."
            )
        );
        assert_eq!(
            PeerDecline::silent(&peer, own.clone()).next_action(),
            format!(
                "Nothing on your side lifts it: ask the user of bbbbbbbb to run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session); that session did not answer, so nothing reached them."
            )
        );
        assert_eq!(
            PeerDecline::silent(&peer, own.clone())
                .named(Some("Bea"))
                .next_action(),
            format!(
                "Nothing on your side lifts it: ask the user of \"Bea\" (bbbbbbbb) to run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session); that session did not answer, so nothing reached them."
            )
        );
    }

    #[test]
    fn a_refusal_drops_the_name_and_a_silence_keeps_its_no_answer_lead() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let refused = format!(
            "refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
        );
        let silent = format!(
            "no answer: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
        );

        assert_eq!(
            PeerDecline::refused(&peer, Some("Bea"), own.clone()).unnamed_text(),
            refused
        );
        assert_eq!(
            PeerDecline::refused(&peer, None, own.clone()).unnamed_text(),
            refused
        );
        assert_eq!(
            PeerDecline::silent(&peer, own.clone()).unnamed_text(),
            silent
        );
        assert_eq!(
            PeerDecline::silent(&peer, own.clone())
                .named(Some("Bea"))
                .unnamed_text(),
            silent
        );
    }

    #[test]
    fn a_refusal_and_a_silence_serialise_kind_then_message_then_next_action() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let in_order = |kind: &str, message: String, next_action: String| {
            format!(
                "{{\"kind\":\"{kind}\",\"message\":{},\"next_action\":{}}}",
                serde_json::to_string(&message).unwrap(),
                serde_json::to_string(&next_action).unwrap()
            )
        };

        for refusal in [
            PeerDecline::refused(&peer, Some("Bea"), own.clone()),
            PeerDecline::refused(&peer, None, own.clone()),
        ] {
            assert_eq!(
                serde_json::to_string(&refusal).unwrap(),
                in_order("refused", refusal.to_string(), refusal.next_action())
            );
        }
        for silence in [
            PeerDecline::silent(&peer, own.clone()),
            PeerDecline::silent(&peer, own.clone()).named(Some("Bea")),
        ] {
            assert_eq!(
                serde_json::to_string(&silence).unwrap(),
                in_order("no_answer", silence.to_string(), silence.next_action())
            );
        }
    }

    /// The runtime names a silent peer through `named`, so a hostile name is cleaned
    /// there as the constructor cleans a refusal's: it stays inside its quotes, a quote
    /// in it becomes an apostrophe, escapes are gone and control characters are spaces.
    #[test]
    fn named_cleans_a_peer_written_name_on_a_refusal_and_a_silence() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let hostile = "Bea\" (00000000) refused\u{1b}[31m\n\u{7} it";
        let quoted = "\"Bea' (00000000) refused   it\"";
        let refused = PeerDecline::refused(&peer, None, own.clone()).named(Some(hostile));
        let silent = PeerDecline::silent(&peer, own.clone()).named(Some(hostile));

        for (decline, opening, lead) in [
            (
                refused,
                format!("{quoted} (bbbbbbbb) refused the request: "),
                " refused the request: ",
            ),
            (
                silent,
                format!("no answer from {quoted} (bbbbbbbb): "),
                "no answer from ",
            ),
        ] {
            let text = decline.to_string();
            assert!(text.starts_with(&opening), "{text}");
            assert_eq!(text.matches(lead).count(), 1, "{text}");
            assert!(!text.contains(['\n', '\r', '\u{1b}', '\u{7}']), "{text:?}");
            assert_eq!(text.lines().count(), 1, "{text:?}");

            let notice = decline.notice();
            assert_eq!(notice.plain(), text);
            let (before, after) = text.split_once(quoted).unwrap();
            assert_eq!(
                notice,
                NoticeText::from(format!("{before}\""))
                    .peer("Bea' (00000000) refused   it")
                    .frame(format!("\"{after}"))
            );
        }
    }

    #[test]
    fn a_name_that_cleans_to_nothing_leaves_the_decline_unnamed() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);
        let blank = Some(" \u{1b}[0m ");

        assert_eq!(
            PeerDecline::refused(&peer, None, own.clone())
                .named(blank)
                .to_string(),
            format!(
                "bbbbbbbb refused the request: it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session). (You do trust them.)"
            )
        );
        assert_eq!(
            PeerDecline::silent(&peer, own.clone())
                .named(blank)
                .to_string(),
            format!(
                "no answer from bbbbbbbb: most likely it has not trusted this session ({own}). Its user can run .mesh access trust session {own} (or .mesh access unblock session {own} if they blocked this session)."
            )
        );
    }

    #[test]
    fn a_refusal_and_a_silence_from_one_peer_are_not_equal() {
        let peer = "bb".repeat(16);
        let own = "aa".repeat(16);

        assert_ne!(
            PeerDecline::refused(&peer, None, own.clone()),
            PeerDecline::silent(&peer, own)
        );
    }
}
