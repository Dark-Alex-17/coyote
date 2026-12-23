//! The marks the area draws beside people, messages and files to show their state.

use super::view::{MessageKind, Presence, RequestKind, SentKind};

pub(super) const OPEN: &str = "▾"; // debris-exempt: the glyph is drawn
pub(super) const FOLDED: &str = "▸"; // debris-exempt: the glyph is drawn
pub(super) const NEW: &str = "●"; // debris-exempt: the glyph is drawn
pub(super) const MODEL_UNREAD: &str = "◌"; // debris-exempt: the glyph is drawn
pub(super) const BULLET: &str = "•"; // debris-exempt: the glyph is drawn

pub(super) fn presence(presence: Presence) -> &'static str {
    match presence {
        Presence::ThisSession => "◆", // debris-exempt: the glyph is drawn
        Presence::Online => "●",      // debris-exempt: the glyph is drawn
        Presence::Quiet => "◐",       // debris-exempt: the glyph is drawn
        Presence::Left | Presence::Unheard => "○", // debris-exempt: the glyph is drawn
    }
}

pub(super) fn received(kind: MessageKind) -> &'static str {
    match kind {
        MessageKind::Message => "✉", // debris-exempt: the glyph is drawn
        MessageKind::Question => "?",
        MessageKind::Reply => "↩",    // debris-exempt: the glyph is drawn
        MessageKind::Bulletin => "»", // debris-exempt: the glyph is drawn
    }
}

pub(super) fn request(kind: &RequestKind) -> &'static str {
    match kind {
        RequestKind::Question { .. } => "?",
        RequestKind::Files { .. } => "▣", // debris-exempt: the glyph is drawn
        RequestKind::Contact { .. } => "⚑", // debris-exempt: the glyph is drawn
    }
}

pub(super) fn sent(kind: SentKind) -> &'static str {
    match kind {
        SentKind::Message => "✉", // debris-exempt: the glyph is drawn
        SentKind::Question => "?",
    }
}
