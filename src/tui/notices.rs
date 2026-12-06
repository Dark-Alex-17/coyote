//! Notices in the full-screen UI: the store the footer counts, a toast for
//! each notice filed during the run, and the mute that stops the toasts.
//! The store lives on the context; the changes made while a turn holds the
//! context wait here and reach it when the context comes back.

use super::FOOTER_SEPARATOR;
use super::theme::Theme;
use crate::config::RequestContext;
use crate::config::notices::{
    ELLIPSIS, NOTICES_MAX, Notice, NoticeChange, NoticeSource, NoticeStore,
};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::Span;
use ratatui::widgets::{Clear, Widget};
use std::time::{Duration, Instant};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub(super) const TOAST_WIDTH: u16 = 38;
/// Narrowest transcript area a toast is drawn over.
pub(super) const TOAST_MIN_COLUMNS: u16 = 60;
const TOAST_TEXT_LINES: usize = 2;
/// The top border carrying the title, the sender, the text and the bottom
/// border.
const TOAST_MAX_ROWS: u16 = 3 + TOAST_TEXT_LINES as u16;
pub(super) const TOAST_SHOW: Duration = Duration::from_millis(5000);
/// The end of `TOAST_SHOW` during which the toast is drawn dim.
pub(super) const TOAST_FADE: Duration = Duration::from_millis(600);
/// Toasts waiting behind the one on screen; older ones are dropped from the
/// queue but stay in the store.
pub(super) const TOAST_QUEUE_MAX: usize = 9;
pub(super) const NEEDS_YOU_MARK: &str = "●";
const FOOTER_LABEL: &str = "notifications";
const MUTED_SUFFIX: &str = " (muted)";
pub(super) const OPEN_KEY: &str = "Alt+A";

#[derive(Default)]
pub(super) struct Notices {
    store: NoticeStore,
    /// Made since the context was last in hand, oldest first.
    unsynced: Vec<NoticeChange>,
    toasts: Toasts,
    /// For the run only. Notices filed while muted are kept and counted but
    /// never toasted, so unmuting replays nothing.
    muted: bool,
}

impl Notices {
    pub(super) fn file(&mut self, notice: Notice) {
        if !self.muted {
            self.toasts.push(notice.clone());
        }
        self.change(NoticeChange::Filed(notice));
    }

    /// Makes `change` to the store the UI shows and keeps it for the
    /// context's. A notice read or dismissed is not toasted any more. A read
    /// or dismissal, of one notice or all, replaces the kept changes it
    /// overrides for the notices it names, and past `NOTICES_MAX` kept
    /// filings only the oldest filing is dropped, so the context never
    /// misses a read or a dismissal and cannot bring a dismissed notice back.
    pub(super) fn change(&mut self, change: NoticeChange) {
        match &change {
            NoticeChange::Read(id) | NoticeChange::Dismissed(id) => self.toasts.forget(id),
            NoticeChange::ReadAll(ids) | NoticeChange::DismissAll(ids) => {
                for id in ids {
                    self.toasts.forget(id);
                }
            }
            NoticeChange::Filed(_) => {}
        }
        self.store.apply(change.clone());
        match &change {
            NoticeChange::Dismissed(id) => self.drop_overridden(std::slice::from_ref(id), true),
            NoticeChange::DismissAll(ids) => self.drop_overridden(ids, true),
            NoticeChange::Read(id) => self.drop_overridden(std::slice::from_ref(id), false),
            NoticeChange::ReadAll(ids) => self.drop_overridden(ids, false),
            NoticeChange::Filed(_) => {}
        }
        self.unsynced.push(change);
        let is_filed = |kept: &NoticeChange| matches!(kept, NoticeChange::Filed(_));
        while self.unsynced.iter().filter(|kept| is_filed(kept)).count() > NOTICES_MAX {
            let Some(oldest) = self.unsynced.iter().position(is_filed) else {
                break;
            };
            self.unsynced.remove(oldest);
        }
    }

    /// Drops the kept changes about `ids` that a read of them, or with
    /// `dismissal` a dismissal of them, makes pointless; a read leaves a
    /// kept filing or dismissal alone.
    fn drop_overridden(&mut self, ids: &[String], dismissal: bool) {
        self.unsynced.retain_mut(|kept| match kept {
            NoticeChange::Read(id) => !ids.contains(id),
            NoticeChange::ReadAll(kept_ids) => {
                kept_ids.retain(|id| !ids.contains(id));
                !kept_ids.is_empty()
            }
            NoticeChange::Filed(notice) => !(dismissal && ids.contains(&notice.id)),
            NoticeChange::Dismissed(id) => !(dismissal && ids.contains(id)),
            NoticeChange::DismissAll(kept_ids) if dismissal => {
                kept_ids.retain(|id| !ids.contains(id));
                !kept_ids.is_empty()
            }
            NoticeChange::DismissAll(_) => true,
        });
    }

    /// Hands `ctx` the changes made since the last call, then shows the
    /// context's store, which a session switch may have replaced. Notices
    /// a session brought back are counted but never toasted.
    pub(super) fn sync_with(&mut self, ctx: &mut RequestContext) {
        ctx.apply_notice_changes(self.unsynced.drain(..));
        self.store = ctx.notices.clone();
    }

    pub(super) fn toggle_mute(&mut self) {
        self.muted = !self.muted;
        if self.muted {
            self.toasts = Toasts::default();
        }
    }

    pub(super) fn store(&self) -> &NoticeStore {
        &self.store
    }

    #[cfg(test)]
    pub(super) fn unsynced(&self) -> &[NoticeChange] {
        &self.unsynced
    }

    /// Moves the toast clock to `now` and draws the toast at the top right
    /// of `area`. With no area, or one too small, nothing is drawn and the
    /// clock stands still until the toast can be seen again.
    pub(super) fn draw_toast(
        &mut self,
        buf: &mut Buffer,
        area: Option<Rect>,
        now: Instant,
        wall: i64,
        theme: &Theme,
    ) {
        let area = area
            .map(|area| area.intersection(*buf.area()))
            .filter(|area| area.height >= TOAST_MAX_ROWS && area.width >= TOAST_WIDTH + 2);
        self.toasts.advance(now, area.is_some());
        if let (Some(area), Some(notice)) = (area, &self.toasts.shown) {
            draw_card(
                buf,
                area,
                notice,
                self.toasts.fading(),
                self.toasts.waiting.len(),
                &age(wall, notice.received),
                theme,
            );
        }
    }

    /// How long until the toast on screen starts to fade or gives way, while
    /// its clock runs.
    pub(super) fn next_wakeup(&self) -> Option<Duration> {
        self.toasts.since?;
        let fade_at = TOAST_SHOW - TOAST_FADE;
        let elapsed = self.toasts.elapsed;
        Some(if elapsed < fade_at {
            fade_at - elapsed
        } else {
            TOAST_SHOW.saturating_sub(elapsed)
        })
    }

    /// The footer's notice field, led by its separator, in at most `room`
    /// columns: the label goes first when it does not fit, then the mute.
    /// Nothing while no notice is unread and the toasts are on, or when even
    /// the mark and the whole count do not fit.
    pub(super) fn footer_spans(&self, room: usize, theme: &Theme) -> Vec<Span<'static>> {
        let Some(bare) = self.footer_bare() else {
            return Vec::new();
        };
        if bare.width() > room {
            return Vec::new();
        }
        let unread = self.store.unread();
        let count = unread.to_string();
        let suffix = if self.muted { MUTED_SUFFIX } else { "" };
        let label = format!("{FOOTER_LABEL} ");
        let short = format!("{bare}{suffix}");
        let show_label = short.width() + label.width() <= room;
        let show_suffix = short.width() <= room;
        let mark = if self.store.unread_needing_you() > 0 {
            theme.notice_needs_you
        } else {
            theme.faded
        };
        let count_style = if unread > 0 {
            Style::new().add_modifier(Modifier::BOLD)
        } else {
            Style::new()
        };
        let mut spans = vec![Span::styled(FOOTER_SEPARATOR, theme.footer_separator)];
        if show_label {
            spans.push(Span::styled(label, theme.faded));
        }
        spans.push(Span::styled(NEEDS_YOU_MARK, mark));
        spans.push(Span::raw(" "));
        spans.push(Span::styled(count, count_style));
        if show_suffix && self.muted {
            spans.push(Span::styled(MUTED_SUFFIX, theme.faded));
        }
        spans
    }

    /// The columns the footer's notice field takes at its narrowest, which
    /// the footer keeps for it before its other fields; 0 when it shows
    /// nothing.
    pub(super) fn footer_min_width(&self) -> usize {
        self.footer_bare().map_or(0, |bare| bare.width())
    }

    fn footer_bare(&self) -> Option<String> {
        let unread = self.store.unread();
        (unread > 0 || self.muted).then(|| format!("{FOOTER_SEPARATOR}{NEEDS_YOU_MARK} {unread}"))
    }
}

/// One toast on screen at a time; its clock counts only while it can be
/// seen.
#[derive(Default)]
struct Toasts {
    shown: Option<Notice>,
    /// Oldest first; the newest is shown next.
    waiting: Vec<Notice>,
    /// How long `shown` has been on screen.
    elapsed: Duration,
    /// When the clock last moved while the toast was visible; None while it
    /// stands still. The time up to the next frame counts as the state at
    /// this one, and every change of state asks for a frame.
    since: Option<Instant>,
}

impl Toasts {
    /// Keeps `TOAST_QUEUE_MAX` waiting behind the toast on screen, or behind
    /// the one the next frame shows. Over that, the oldest that does not
    /// need the user goes first, so a burst of other notices cannot push out
    /// one that does.
    fn push(&mut self, notice: Notice) {
        self.waiting.push(notice);
        let kept = TOAST_QUEUE_MAX + usize::from(self.shown.is_none());
        while self.waiting.len() > kept {
            let oldest = self
                .waiting
                .iter()
                .position(|waiting| !waiting.needs_you)
                .unwrap_or(0);
            self.waiting.remove(oldest);
        }
    }

    fn advance(&mut self, now: Instant, visible: bool) {
        if let Some(since) = self.since.take() {
            self.elapsed += now.saturating_duration_since(since);
        }
        if self.shown.is_some() && self.elapsed >= TOAST_SHOW {
            self.shown = None;
        }
        if self.shown.is_none() {
            self.shown = self.waiting.pop();
            self.elapsed = Duration::ZERO;
        }
        self.since = (visible && self.shown.is_some()).then_some(now);
    }

    fn fading(&self) -> bool {
        self.elapsed >= TOAST_SHOW - TOAST_FADE
    }

    fn forget(&mut self, id: &str) {
        self.waiting.retain(|notice| notice.id != id);
        if self.shown.as_ref().is_some_and(|notice| notice.id == id) {
            self.shown = None;
        }
    }
}

pub(super) fn source_style(source: NoticeSource, theme: &Theme) -> Style {
    match source {
        NoticeSource::Message | NoticeSource::Reply => theme.notice_accent,
        NoticeSource::Knock | NoticeSource::Access | NoticeSource::Escalation => {
            theme.notice_orange
        }
        NoticeSource::Propagation | NoticeSource::Relay => theme.faded,
        NoticeSource::Mesh | NoticeSource::Job | NoticeSource::Unknown => theme.notice_green,
        NoticeSource::JobFailed => theme.thread_failed,
    }
}

/// "now" under a minute, then whole minutes, hours and days.
pub(super) fn age(wall: i64, received: i64) -> String {
    let secs = wall.saturating_sub(received).max(0);
    match secs {
        0..60 => "now".to_string(),
        60..3_600 => format!("{}m", secs / 60),
        3_600..86_400 => format!("{}h", secs / 3_600),
        _ => format!("{}d", secs / 86_400),
    }
}

/// `text` in at most `width` columns, its end replaced by an ellipsis when cut.
pub(super) fn cut(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    if width == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    out.push(ELLIPSIS);
    out
}

/// A bordered card `TOAST_WIDTH` wide at the top right of `area`, one
/// column in from the edge, with a blank column on its left so it never
/// touches the transcript's text, and `+N more` under it while others wait.
/// The text is the body, or the summary when there is no body.
fn draw_card(
    buf: &mut Buffer,
    area: Rect,
    notice: &Notice,
    fading: bool,
    waiting: usize,
    age: &str,
    theme: &Theme,
) {
    let inner = usize::from(TOAST_WIDTH - 2);
    let words = if notice.body.is_empty() {
        &notice.summary
    } else {
        &notice.body
    };
    let wrapped = textwrap::wrap(words, inner);
    let mut text: Vec<String> = wrapped
        .iter()
        .take(TOAST_TEXT_LINES)
        .map(|line| line.to_string())
        .collect();
    if wrapped.len() > TOAST_TEXT_LINES
        && let Some(last) = text.last_mut()
    {
        *last = cut(&format!("{last} {ELLIPSIS}"), inner);
    }
    let rows = 3 + u16::try_from(text.len()).unwrap_or(0);
    let more = (waiting > 0 && area.height > rows).then(|| format!("+{waiting} more . {OPEN_KEY}"));
    let x = area.right() - TOAST_WIDTH - 1;
    let y = area.y;
    let gutter = Rect {
        x: x - 1,
        y,
        width: TOAST_WIDTH + 1,
        height: rows + u16::from(more.is_some()),
    };
    Clear.render(gutter, buf);
    buf.set_style(gutter, theme.surface_base);
    let card = Rect {
        x,
        y,
        width: TOAST_WIDTH,
        height: rows,
    };
    buf.set_style(card, theme.surface_raised);

    let dim = |style: Style| {
        if fading {
            style.patch(theme.faded).add_modifier(Modifier::DIM)
        } else {
            style
        }
    };
    let colour = source_style(notice.source, theme);
    let border = dim(colour);
    let right = x + TOAST_WIDTH - 1;
    let bottom = y + rows - 1;
    for column in x + 1..right {
        buf[(column, y)].set_symbol("─").set_style(border);
        buf[(column, bottom)].set_symbol("─").set_style(border);
    }
    for row in y + 1..bottom {
        buf[(x, row)].set_symbol("│").set_style(border);
        buf[(right, row)].set_symbol("│").set_style(border);
    }
    for (column, row, corner) in [
        (x, y, "┌"),
        (right, y, "┐"),
        (x, bottom, "└"),
        (right, bottom, "┘"),
    ] {
        buf[(column, row)].set_symbol(corner).set_style(border);
    }

    let bold = |style: Style| {
        if fading {
            dim(style)
        } else {
            style.add_modifier(Modifier::BOLD)
        }
    };
    let title = format!("{} {} ", notice.source.glyph(), notice.source.label());
    let (after_title, _) = buf.set_stringn(x + 1, y, &title, inner, bold(colour));
    if notice.needs_you {
        let mark = if fading {
            theme.notice_needs_you.add_modifier(Modifier::DIM)
        } else {
            theme.notice_needs_you
        };
        let (after_mark, _) = buf.set_stringn(after_title, y, NEEDS_YOU_MARK, 1, mark);
        buf.set_stringn(after_mark, y, " ", 1, bold(colour));
    }
    let age = format!(" {age} ");
    let age_x = right.saturating_sub(u16::try_from(age.width()).unwrap_or(0));
    buf.set_stringn(age_x, y, &age, age.width(), dim(theme.faded));

    buf.set_stringn(
        x + 1,
        y + 1,
        cut(&notice.who, inner),
        inner,
        bold(Style::new()),
    );
    for (row, line) in (y + 2..).zip(&text) {
        buf.set_stringn(x + 1, row, line, inner, dim(Style::new()));
    }
    if let Some(more) = more {
        let more_x = x + TOAST_WIDTH - u16::try_from(more.width()).unwrap_or(0);
        buf.set_stringn(more_x, y + rows, &more, more.width(), theme.faded);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_age_reads_now_then_minutes_hours_and_days() {
        assert_eq!(age(100, 100), "now");
        assert_eq!(age(159, 100), "now");
        assert_eq!(age(160, 100), "1m");
        assert_eq!(age(100 + 3_600 * 2, 100), "2h");
        assert_eq!(age(100 + 86_400 * 3, 100), "3d");
        assert_eq!(age(50, 100), "now");
    }

    #[test]
    fn a_cut_line_ends_in_an_ellipsis_within_the_width() {
        assert_eq!(cut("short", 10), "short");
        assert_eq!(cut("exactly ten", 11), "exactly ten");
        let cut_line = cut("a line that is longer than ten", 10);
        assert_eq!(cut_line, format!("a line th{ELLIPSIS}"));
        assert_eq!(cut_line.width(), 10);
    }
}
