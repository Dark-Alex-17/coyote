//! The status line: the last action's result on the frame's row above the
//! hint row, cut to that row, with its whole text in a dialog on demand or,
//! for a tab whose jobs exist to show what they return, at once.

use super::State;
use crate::tui::popups::kit::detail::{Banner, BannerKind};
use crate::tui::popups::kit::dialog::{Dialog, DialogAnswer};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::{PopupKey, PopupOutcome};
use crate::tui::theme::Theme;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use unicode_width::UnicodeWidthStr;

/// No action table takes it and the shared keys leave it to the pop-up.
const MORE_KEY: char = '+';
pub(super) const MORE_HINT: &str = "+ more";
const DIALOG_WIDTH: u16 = 78;
const DIALOG_HINTS: HintLadder = &[&["Esc close"]];

impl State {
    /// Shows `banner` on the status line, in place of the one shown.
    pub(super) fn show_status(&mut self, banner: Option<Banner>) {
        self.status_dialog = None;
        self.banner = banner;
    }

    /// Clears the status line; true when it showed a result.
    pub(super) fn clear_status(&mut self) -> bool {
        self.status_dialog = None;
        self.banner.take().is_some()
    }

    /// Opens the status line's whole text in a dialog over the menu. The
    /// dialog is kept while open, since it holds how far it is paged.
    pub(super) fn open_status(&mut self) {
        self.status_dialog = self
            .banner
            .as_ref()
            .map(|banner| Box::new(status_dialog(banner)));
        self.menu = false;
    }

    /// What `key` does to the status line: while its whole text is open
    /// that dialog takes every key, PgUp and PgDn page it and Esc closes
    /// it, keeping the line; the more key opens it over a shown line.
    /// `None` for a key the line leaves to the area.
    pub(super) fn status_key(&mut self, key: PopupKey) -> Option<PopupOutcome> {
        if let Some(dialog) = &mut self.status_dialog {
            if dialog.on_key(key) == Some(DialogAnswer::Dismissed) {
                self.status_dialog = None;
            }
            return Some(PopupOutcome::None);
        }
        if key == PopupKey::Act(MORE_KEY) && self.banner.is_some() {
            self.open_status();
            return Some(PopupOutcome::None);
        }
        None
    }
}

/// Draws `banner`'s glyph and first paragraph on `row` in its kind's
/// style, and the more hint at the right edge when the row cannot hold
/// the whole result.
pub(super) fn draw_status(row: Rect, buf: &mut Buffer, banner: &Banner, theme: &Theme) {
    let style = banner.kind.style(theme);
    let first = banner.paragraphs.first().map_or("", String::as_str);
    let lead = format!("{} ", banner.kind.glyph());
    let x = row.x + 1;
    let room = usize::from(row.right().saturating_sub(x));
    let more = banner.paragraphs.len() > 1 || lead.width() + first.width() > room;
    let hint_width = u16::try_from(MORE_HINT.width()).unwrap_or(u16::MAX);
    let hint_x = row.right().saturating_sub(hint_width + 1);
    let end = if more {
        hint_x.saturating_sub(1)
    } else {
        row.right()
    };
    let x = buf
        .set_stringn(x, row.y, lead, usize::from(end.saturating_sub(x)), style)
        .0;
    buf.set_stringn(x, row.y, first, usize::from(end.saturating_sub(x)), style);
    if more && hint_x > row.x {
        buf.set_string(hint_x, row.y, MORE_HINT, theme.faded);
    }
}

/// The dialog holding `banner`'s whole text, each paragraph wrapped to the
/// box and paged by PgUp and PgDn when it does not fit, closed by Esc.
fn status_dialog(banner: &Banner) -> Dialog {
    let title = match banner.kind {
        BannerKind::Ok => "Result",
        BannerKind::Warn => "Warning",
        BannerKind::Error => "Error",
    };
    Dialog::new(title, banner.paragraphs.clone(), Vec::new(), DIALOG_HINTS)
        .quoted("")
        .width(DIALOG_WIDTH)
}
