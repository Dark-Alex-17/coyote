//! The notifications list Alt+A opens over the transcript, and the
//! notification opened from it: a box over the list on a narrow frame, a
//! panel beside a narrowed list on a wide one. Which of the two is worked
//! out from the width on every frame, so a resize moves it at once.

use super::cells::LineCache;
use super::help::{MARGIN, fitting_hint};
use super::keys::{NoticeFocus, OverlayKind};
use super::notices::{NEEDS_YOU_MARK, age, cut, source_style};
use super::render::{self, Renderer};
use super::theme::{DIM, Theme};
use super::thread_tree::window_start;
use crate::config::CommandPrefix;
use crate::config::notices::{Notice, NoticeSource, NoticeStore};
use ratatui::buffer::Buffer;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Widget};
use std::collections::HashSet;
use unicode_width::UnicodeWidthStr;

const TITLE: &str = "Notifications";
const EMPTY: &str = "No notifications";
const SELECTED_MARK: &str = "▸";
/// The narrowest frame that shows an opened notification beside the list.
pub(super) const SIDE_MIN_COLUMNS: u16 = 100;
/// The list's width beside an opened notification.
const SIDE_LIST_COLUMNS: u16 = 44;
/// Under this width a list row drops its label column.
const LABEL_MIN_COLUMNS: u16 = 50;
const LABEL_COLUMNS: usize = 16;
/// The selection mark, the needs-you mark and a blank before the glyph.
const MARKS_COLUMNS: u16 = 3;
/// How far the box of an opened notification sits inside the list on a
/// narrow frame, so the list's edges stay in view around it.
const INSET_ROWS_TOP: u16 = 2;
const INSET_ROWS_BOTTOM: u16 = 1;
const INSET_COLUMNS: u16 = 5;
/// The smallest list that still fits the box inside it; a smaller one is
/// covered whole.
const INSET_MIN_WIDTH: u16 = 30;
const INSET_MIN_HEIGHT: u16 = 8;

const LIST_HINTS: &[&str] = &[
    "j/k move  Enter open  d dismiss  D dismiss all  q/Esc close",
    "j/k move  Enter open  d/D dismiss  Esc close",
    "j/k  Enter open  d/D  Esc close",
    "j/k  Enter  d/D  Esc",
];
const LIST_UNDER_HINTS: &[&str] = &["j/k move  Enter open  Esc close", "j/k  Enter  Esc"];
/// Only closing does anything in an empty list.
const EMPTY_HINTS: &[&str] = &["q/Esc close", "Esc close"];
/// Esc closes the opened notification from either side, so it goes back.
/// `c` acts from the list too but is left out, so the hint fits the list.
const LIST_FOCUSED_HINTS: &[&str] = &[
    "j/k move  Enter open  d/D  Esc back",
    "j/k  Enter  d/D  Esc back",
    "Esc back",
];
const LIST_UNFOCUSED_HINTS: &[&str] = &["Tab/h focus list  Esc back", "Tab/h  Esc back"];
/// Beside the list the first of those with a command is left out, so the
/// panel's border stays short.
const NOTICE_COMMAND_HINTS: &[&str] = &[
    "j/k scroll  c command to composer  d dismiss  Esc back",
    "j/k scroll  c command  d dismiss  Esc back",
    "j/k  c  d  Esc back",
];
const NOTICE_HINTS: &[&str] = &["j/k scroll  d dismiss  Esc back", "j/k  d  Esc back"];
const NOTICE_UNFOCUSED_HINTS: &[&str] = &["Enter/l focus text  Esc back", "Enter/l  Esc back"];

/// Whether a frame `width` columns wide shows an opened notification
/// beside the list rather than over it.
pub(super) fn side_by_side(width: u16) -> bool {
    width >= SIDE_MIN_COLUMNS
}

/// The list's area in `upper`, the screen above the status line, and the
/// opened notification's when one is open.
fn areas(upper: Rect, notice_open: bool) -> (Rect, Option<Rect>) {
    if notice_open {
        let (list, notice) = open_areas(upper);
        (list, Some(notice))
    } else {
        (upper.inner(MARGIN), None)
    }
}

/// The list's area in `upper` and the opened notification's.
fn open_areas(upper: Rect) -> (Rect, Rect) {
    let list = upper.inner(MARGIN);
    if side_by_side(upper.width) {
        let width = SIDE_LIST_COLUMNS.min(list.width);
        let beside = Rect {
            x: list.x + width,
            width: list.width - width,
            ..list
        };
        return (Rect { width, ..list }, beside);
    }
    if list.width < INSET_MIN_WIDTH || list.height < INSET_MIN_HEIGHT {
        return (list, list);
    }
    let inset = Rect {
        x: list.x + INSET_COLUMNS,
        y: list.y + INSET_ROWS_TOP,
        width: list.width - 2 * INSET_COLUMNS,
        height: list.height - INSET_ROWS_TOP - INSET_ROWS_BOTTOM,
    };
    (list, inset)
}

/// Where an opened notification's text goes in its area: inside the
/// borders, a blank column at each side, under the header row and its
/// rule. None when the area is too small for any text.
fn body_area(area: Rect) -> Option<Rect> {
    let inner = area.inner(Margin::new(1, 1));
    (inner.height >= 3 && inner.width >= 3).then(|| Rect {
        x: inner.x + 1,
        y: inner.y + 2,
        width: inner.width - 2,
        height: inner.height - 2,
    })
}

/// The list's selection, kept by id so notices filed above it do not move
/// it to another one.
#[derive(Debug, Default)]
pub(super) struct NoticeList {
    selected: Option<String>,
    /// The selection's row, which the selection falls back to once its
    /// notice is gone.
    row: usize,
    /// Rows of the last frame drawn, what a page step moves by.
    page: usize,
    /// The notices unread when the list opened: opening it reads them, but
    /// they are still drawn as unread until it is opened again.
    fresh: HashSet<String>,
}

impl NoticeList {
    fn new(store: &NoticeStore) -> Self {
        Self {
            fresh: store
                .newest_first()
                .into_iter()
                .filter(|notice| !notice.read())
                .map(|notice| notice.id().to_string())
                .collect(),
            ..Self::default()
        }
    }

    fn index(&self, notices: &[&Notice]) -> Option<usize> {
        let last = notices.len().checked_sub(1)?;
        Some(
            self.selected
                .as_ref()
                .and_then(|id| notices.iter().position(|notice| notice.id() == id))
                .unwrap_or(self.row.min(last)),
        )
    }

    fn select(&mut self, index: usize, notices: &[&Notice]) {
        self.row = index;
        self.selected = notices.get(index).map(|notice| notice.id().to_string());
    }

    fn selected_id(&self, store: &NoticeStore) -> Option<String> {
        let notices = store.newest_first();
        self.index(&notices)
            .map(|index| notices[index].id().to_string())
    }

    pub(super) fn move_by(&mut self, delta: i32, store: &NoticeStore) {
        let notices = store.newest_first();
        if let Some(index) = self.index(&notices) {
            let moved = index
                .saturating_add_signed(isize::try_from(delta).unwrap_or(0))
                .min(notices.len() - 1);
            self.select(moved, &notices);
        }
    }

    pub(super) fn page(&mut self, direction: i32, store: &NoticeStore) {
        let rows = i32::try_from(self.page.saturating_sub(1).max(1)).unwrap_or(i32::MAX);
        self.move_by(direction.saturating_mul(rows), store);
    }

    fn shows_unread(&self, notice: &Notice) -> bool {
        !notice.read() || self.fresh.contains(notice.id())
    }
}

/// What the list is drawn beside, which decides its hints and its rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListMode {
    Alone,
    UnderNotice,
    BesideNotice(NoticeFocus),
}

struct NoticeListView<'a> {
    list: &'a mut NoticeList,
    store: &'a NoticeStore,
    mode: ListMode,
    /// Unix seconds now, for the ages.
    wall: i64,
    theme: &'a Theme,
}

impl Widget for NoticeListView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.is_empty() {
            return;
        }
        let theme = self.theme;
        let list = self.list;
        let notices = self.store.newest_first();
        let hints = match self.mode {
            _ if notices.is_empty() => EMPTY_HINTS,
            ListMode::Alone => LIST_HINTS,
            ListMode::UnderNotice => LIST_UNDER_HINTS,
            ListMode::BesideNotice(NoticeFocus::List) => LIST_FOCUSED_HINTS,
            ListMode::BesideNotice(NoticeFocus::Body) => LIST_UNFOCUSED_HINTS,
        };
        let mut block = Block::bordered()
            .title(Span::styled(TITLE, theme.heading))
            .title_bottom(Line::styled(fitting_hint(area.width, hints), DIM));
        let unread = notices
            .iter()
            .filter(|notice| list.shows_unread(notice))
            .count();
        let need_you = notices.iter().filter(|notice| notice.needs_you()).count();
        let room = usize::from(area.width.saturating_sub(2)).saturating_sub(TITLE.width() + 1);
        if !notices.is_empty()
            && let Some(counts) = counts_title(unread, need_you, room)
        {
            block = block.title(Line::styled(counts, DIM).right_aligned());
        }
        let inner = block.inner(area);
        Clear.render(area, buf);
        buf.set_style(area, theme.surface_raised);
        block.render(area, buf);
        if inner.is_empty() {
            return;
        }
        let rows = usize::from(inner.height);
        list.page = rows;
        let Some(selected) = list.index(&notices) else {
            buf.set_stringn(
                inner.x + 1,
                inner.y,
                EMPTY,
                usize::from(inner.width.saturating_sub(1)),
                DIM,
            );
            return;
        };
        list.select(selected, &notices);
        let top = window_start(selected, rows);
        let labels =
            !matches!(self.mode, ListMode::BesideNotice(_)) && area.width >= LABEL_MIN_COLUMNS;
        for (y, (index, notice)) in (inner.y..).zip(notices.iter().enumerate().skip(top).take(rows))
        {
            draw_row(
                buf,
                Rect {
                    y,
                    height: 1,
                    ..inner
                },
                &Row {
                    notice,
                    selected: index == selected,
                    unread: list.shows_unread(notice),
                    labels,
                    age: age(self.wall, notice.received()),
                },
                theme,
            );
        }
    }
}

/// ` N unread . M need you `, the need-you part only when some do, or
/// ` N unread ` alone when the whole does not fit in `room` columns.
fn counts_title(unread: usize, need_you: usize, room: usize) -> Option<String> {
    let short = format!(" {unread} unread ");
    let full = if need_you > 0 {
        format!(" {unread} unread . {need_you} need you ")
    } else {
        short.clone()
    };
    [full, short]
        .into_iter()
        .find(|title| title.width() <= room)
}

struct Row<'a> {
    notice: &'a Notice,
    selected: bool,
    unread: bool,
    labels: bool,
    age: String,
}

/// One notice on one row: the marks, the glyph, the label when there is
/// room for it, the summary led by the sender unless the label names it,
/// and the age at the right.
fn draw_row(buf: &mut Buffer, area: Rect, row: &Row, theme: &Theme) {
    let notice = row.notice;
    if row.selected {
        buf.set_style(area, theme.selection);
        buf.set_stringn(
            area.x,
            area.y,
            SELECTED_MARK,
            1,
            theme.notice_frame.add_modifier(Modifier::BOLD),
        );
    }
    if notice.needs_you() {
        buf.set_stringn(
            area.x + 1,
            area.y,
            NEEDS_YOU_MARK,
            1,
            theme.notice_needs_you,
        );
    }
    let right = area.right();
    let colour = source_style(notice.source(), theme);
    let (unread_style, text_style) = if row.unread {
        (
            colour.add_modifier(Modifier::BOLD),
            Style::new().add_modifier(Modifier::BOLD),
        )
    } else {
        (theme.faded, theme.faded)
    };
    let glyph_x = area.x + MARKS_COLUMNS;
    if glyph_x >= right {
        return;
    }
    let (after_glyph, _) = buf.set_stringn(
        glyph_x,
        area.y,
        notice.source().glyph(),
        usize::from(right - glyph_x),
        colour.add_modifier(Modifier::BOLD),
    );
    let mut x = after_glyph + 1;
    if row.labels {
        let label = cut(notice.source().label(), LABEL_COLUMNS);
        buf.set_stringn(x, area.y, label, LABEL_COLUMNS, unread_style);
        x += u16::try_from(LABEL_COLUMNS + 1).unwrap_or(0);
    }
    let age_width = u16::try_from(row.age.width()).unwrap_or(0);
    let age_x = right.saturating_sub(age_width + 1);
    if age_x > x {
        buf.set_stringn(age_x, area.y, &row.age, row.age.width(), theme.faded);
    }
    let room = usize::from(age_x.saturating_sub(x + 1));
    let text = if notice.who() == notice.source().label() {
        notice.summary().to_string()
    } else {
        format!("{}: {}", notice.who(), notice.summary())
    };
    buf.set_stringn(x, area.y, cut(&text, room), room, text_style);
}

/// An opened notification: its scroll and its text laid out per width
/// before the frame, which a widget cannot do without the renderer.
pub(super) struct NoticeDetail {
    id: String,
    focus: NoticeFocus,
    top: usize,
    /// Text rows of the last frame drawn, what a page step moves by.
    page: usize,
    /// The last frame's text length, so a scroll never runs past the end
    /// before the next frame clamps it.
    last_total: usize,
    text: LineCache,
}

impl NoticeDetail {
    fn new(id: String) -> Self {
        Self {
            id,
            focus: NoticeFocus::Body,
            top: 0,
            page: 0,
            last_total: 0,
            text: LineCache::default(),
        }
    }

    pub(super) fn id(&self) -> &str {
        &self.id
    }

    pub(super) fn set_focus(&mut self, focus: NoticeFocus) {
        self.focus = focus;
    }

    /// Shows the notice `id` from its top, keeping the focus.
    fn show(&mut self, id: String) {
        if id != self.id {
            *self = Self {
                focus: self.focus,
                ..Self::new(id)
            };
        }
    }

    pub(super) fn scroll(&mut self, delta: i32) {
        let top = self
            .top
            .saturating_add_signed(isize::try_from(delta).unwrap_or(0));
        self.top = top.min(self.bottom());
    }

    pub(super) fn page(&mut self, direction: i32) {
        let rows = i32::try_from(self.page.saturating_sub(1).max(1)).unwrap_or(i32::MAX);
        self.scroll(direction.saturating_mul(rows));
    }

    /// The highest `top` that still fills the last frame; before any
    /// frame there is no bound yet.
    fn bottom(&self) -> usize {
        if self.page == 0 {
            return usize::MAX;
        }
        self.last_total.saturating_sub(self.page)
    }

    /// Lays the notice's whole text out as Markdown at `width`, wrapped and
    /// never cut.
    fn lay_out(&mut self, notice: &Notice, width: u16, renderer: &mut Renderer) {
        self.text.get(width, || {
            render::hard_wrap(renderer.markdown_source(full_text(notice), width), width)
        });
    }
}

/// The summary stands in for a notice with no body.
fn full_text(notice: &Notice) -> &str {
    if notice.body().is_empty() {
        notice.summary()
    } else {
        notice.body()
    }
}

fn rule(width: u16) -> String {
    "─".repeat(usize::from(width))
}

/// What ends an opened notice's text, in the dot form: the command that
/// answers it, or failing that the one that lists it again. A kind no
/// command shows again has none.
fn command_line(notice: &Notice) -> Option<String> {
    if let Some(next_step) = notice.next_step() {
        return Some(format!("answer with {next_step}"));
    }
    let listing = match notice.source() {
        NoticeSource::Escalation => ".mesh envoy questions",
        NoticeSource::Message | NoticeSource::Reply | NoticeSource::Work => ".mesh messaging inbox",
        NoticeSource::Knock => ".mesh access requests",
        NoticeSource::Access => ".mesh files requests",
        NoticeSource::Propagation
        | NoticeSource::Relay
        | NoticeSource::Mesh
        | NoticeSource::Job
        | NoticeSource::JobFailed
        | NoticeSource::Run
        | NoticeSource::RunFailed
        | NoticeSource::Unknown => return None,
    };
    Some(format!("also viewable with {listing}"))
}

/// A rule and the command line under the text, spelled in `prefix`; kept
/// apart from the cached text, which is laid out before the prefix is known.
fn command_footer(
    notice: &Notice,
    width: u16,
    prefix: CommandPrefix,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let Some(command) = command_line(notice) else {
        return Vec::new();
    };
    let mut footer = vec![Line::styled(rule(width), theme.faded)];
    footer.extend(render::plain_lines(
        &prefix.render_hints(&command),
        width,
        Style::new(),
    ));
    footer
}

struct NoticeDetailView<'a> {
    detail: &'a mut NoticeDetail,
    notice: &'a Notice,
    side: bool,
    /// False while the list beside it has the keys.
    focused: bool,
    prefix: CommandPrefix,
    /// Unix seconds now, for the age.
    wall: i64,
    theme: &'a Theme,
}

impl Widget for NoticeDetailView<'_> {
    /// Under the header row, the sender and the age, a rule sets the text
    /// apart. A text taller than its rows shows which of them are in view.
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        if area.is_empty() {
            return;
        }
        let theme = self.theme;
        let notice = self.notice;
        let detail = self.detail;
        let hints = match (self.focused, notice.next_step().is_some(), self.side) {
            (false, _, _) => NOTICE_UNFOCUSED_HINTS,
            (true, true, true) => &NOTICE_COMMAND_HINTS[1..],
            (true, true, false) => NOTICE_COMMAND_HINTS,
            (true, false, _) => NOTICE_HINTS,
        };
        let label = notice.source().label();
        let mut block = Block::bordered()
            .border_style(theme.notice_frame)
            .title(Span::styled(label, theme.heading))
            .title_bottom(Line::styled(fitting_hint(area.width, hints), DIM));
        let inner = block.inner(area);
        Clear.render(area, buf);
        buf.set_style(area, theme.surface_base);
        let Some(body) = body_area(area) else {
            block.render(area, buf);
            return;
        };
        let mut text = match detail.text.peek(body.width) {
            Some(lines) => lines.to_vec(),
            None => render::plain_lines(full_text(notice), body.width, Style::new()),
        };
        text.extend(command_footer(notice, body.width, self.prefix, theme));
        let total = text.len();
        let rows = usize::from(body.height);
        detail.page = rows.max(1);
        detail.last_total = total;
        detail.top = detail.top.min(detail.bottom());
        let start = detail.top;
        let end = (start + rows).min(total);
        let range = format!(" {}-{end}/{total} ", start + 1);
        let room = usize::from(area.width.saturating_sub(2)).saturating_sub(label.width() + 1);
        if total > rows && range.width() <= room {
            block = block.title(Line::styled(range, DIM).right_aligned());
        }
        block.render(area, buf);

        let age = match age(self.wall, notice.received()).as_str() {
            "now" => "now".to_string(),
            ago => format!("{ago} ago"),
        };
        let age_width = u16::try_from(age.width()).unwrap_or(0);
        let age_x = inner.right().saturating_sub(age_width + 1);
        let header_room = usize::from(age_x.saturating_sub(body.x + 1));
        let header = format!("{} {}", notice.source().glyph(), notice.who());
        buf.set_stringn(
            body.x,
            inner.y,
            cut(&header, header_room),
            header_room,
            source_style(notice.source(), theme).add_modifier(Modifier::BOLD),
        );
        if age_x > body.x {
            buf.set_stringn(age_x, inner.y, &age, age.width(), theme.faded);
        }
        buf.set_stringn(
            inner.x,
            inner.y + 1,
            rule(inner.width),
            usize::from(inner.width),
            theme.faded,
        );
        let visible: Vec<Line<'static>> = text.into_iter().skip(start).take(rows).collect();
        Paragraph::new(visible).render(body, buf);
    }
}

/// The notifications list and the notification opened from it, which
/// closes before the list does.
pub(super) struct NoticeCenter {
    list: NoticeList,
    opened: Option<NoticeDetail>,
}

impl NoticeCenter {
    pub(super) fn new(store: &NoticeStore) -> Self {
        Self {
            list: NoticeList::new(store),
            opened: None,
        }
    }

    pub(super) fn kind(&self) -> OverlayKind {
        match &self.opened {
            Some(detail) => OverlayKind::Notice(detail.focus),
            None => OverlayKind::Notices,
        }
    }

    pub(super) fn opened(&self) -> Option<&NoticeDetail> {
        self.opened.as_ref()
    }

    pub(super) fn opened_mut(&mut self) -> Option<&mut NoticeDetail> {
        self.opened.as_mut()
    }

    /// Opens the list's selection unless a notification is open already;
    /// the id of the one opened.
    pub(super) fn open_selected(&mut self, store: &NoticeStore) -> Option<String> {
        if self.opened.is_some() {
            return None;
        }
        let id = self.list.selected_id(store)?;
        self.opened = Some(NoticeDetail::new(id.clone()));
        Some(id)
    }

    /// Moves the list's selection with `step`. An opened notification
    /// then shows the new selection, whose id is given back.
    pub(super) fn move_selection(
        &mut self,
        store: &NoticeStore,
        step: impl FnOnce(&mut NoticeList, &NoticeStore),
    ) -> Option<String> {
        step(&mut self.list, store);
        let detail = self.opened.as_mut()?;
        let id = self.list.selected_id(store)?;
        detail.show(id.clone());
        Some(id)
    }

    /// A wheel notch: the opened notification scrolls, or the list's
    /// selection steps one row.
    pub(super) fn scroll(&mut self, delta: i32, store: &NoticeStore) {
        match &mut self.opened {
            Some(detail) => detail.scroll(delta),
            None => self.list.move_by(delta.signum(), store),
        }
    }

    /// The notice `d` dismisses: the opened one, or the list's selection
    /// while the list has the keys.
    pub(super) fn dismiss_target(&self, store: &NoticeStore) -> Option<String> {
        match &self.opened {
            Some(detail) if detail.focus == NoticeFocus::Body => Some(detail.id.clone()),
            _ => self.list.selected_id(store),
        }
    }

    pub(super) fn close_opened(&mut self) {
        self.opened = None;
    }

    /// Closes the opened notification, or with none open returns true:
    /// the whole center closes.
    pub(super) fn close_one_layer(&mut self) -> bool {
        self.opened.take().is_none()
    }

    /// Lays the opened notification's text out at this frame's width in
    /// `upper`, and gives the focus back to it once the list is no longer
    /// beside it. A notification the store no longer holds is closed.
    pub(super) fn lay_out(&mut self, upper: Rect, store: &NoticeStore, renderer: &mut Renderer) {
        let Some(detail) = self.opened.as_mut() else {
            return;
        };
        let Some(notice) = store.get(detail.id()) else {
            self.opened = None;
            return;
        };
        let (_, area) = open_areas(upper);
        if !side_by_side(upper.width) {
            detail.set_focus(NoticeFocus::Body);
        }
        if let Some(body) = body_area(area) {
            detail.lay_out(notice, body.width, renderer);
        }
    }
}

/// The list, and the opened notification over it or beside it.
pub(super) struct NoticeCenterView<'a> {
    pub(super) center: &'a mut NoticeCenter,
    pub(super) store: &'a NoticeStore,
    /// What the command line under an opened notice is spelled in.
    pub(super) prefix: CommandPrefix,
    /// Unix seconds now, for the ages.
    pub(super) wall: i64,
    pub(super) theme: &'a Theme,
}

impl Widget for NoticeCenterView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let center = self.center;
        let side = side_by_side(area.width);
        let (list_area, notice_area) = areas(area, center.opened.is_some());
        let mode = match (&center.opened, side) {
            (None, _) => ListMode::Alone,
            (Some(detail), true) => ListMode::BesideNotice(detail.focus),
            (Some(_), false) => ListMode::UnderNotice,
        };
        NoticeListView {
            list: &mut center.list,
            store: self.store,
            mode,
            wall: self.wall,
            theme: self.theme,
        }
        .render(list_area, buf);
        if let (Some(detail), Some(area)) = (center.opened.as_mut(), notice_area)
            && let Some(notice) = self.store.get(detail.id())
        {
            let focused = detail.focus == NoticeFocus::Body;
            NoticeDetailView {
                detail,
                notice,
                side,
                focused,
                prefix: self.prefix,
                wall: self.wall,
                theme: self.theme,
            }
            .render(area, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counts_drop_the_need_you_part_before_they_drop_out() {
        assert_eq!(
            counts_title(4, 2, 40).as_deref(),
            Some(" 4 unread . 2 need you ")
        );
        assert_eq!(counts_title(4, 0, 40).as_deref(), Some(" 4 unread "));
        assert_eq!(counts_title(4, 2, 12).as_deref(), Some(" 4 unread "));
        assert_eq!(counts_title(4, 2, 5), None);
    }

    #[test]
    fn every_hint_list_runs_longest_first() {
        for hints in [
            LIST_HINTS,
            LIST_UNDER_HINTS,
            EMPTY_HINTS,
            LIST_FOCUSED_HINTS,
            LIST_UNFOCUSED_HINTS,
            NOTICE_COMMAND_HINTS,
            NOTICE_HINTS,
            NOTICE_UNFOCUSED_HINTS,
        ] {
            assert!(
                hints
                    .windows(2)
                    .all(|pair| pair[0].width() > pair[1].width()),
                "{hints:?}"
            );
        }
    }

    #[test]
    fn an_opened_notice_sits_inside_the_list_or_beside_it_by_the_width() {
        let narrow = Rect::new(0, 0, 80, 18);
        let (list, notice) = areas(narrow, true);
        assert_eq!(list, Rect::new(1, 1, 78, 16));
        assert_eq!(notice, Some(Rect::new(6, 3, 68, 13)));

        let wide = Rect::new(0, 0, SIDE_MIN_COLUMNS + 10, 18);
        let (list, notice) = areas(wide, true);
        assert_eq!(list, Rect::new(1, 1, SIDE_LIST_COLUMNS, 16));
        assert_eq!(
            notice,
            Some(Rect::new(
                1 + SIDE_LIST_COLUMNS,
                1,
                108 - SIDE_LIST_COLUMNS,
                16
            ))
        );

        assert_eq!(areas(wide, false), (Rect::new(1, 1, 108, 16), None));
        let tiny = Rect::new(0, 0, 30, 6);
        let (list, notice) = areas(tiny, true);
        assert_eq!(notice, Some(list));
    }

    #[test]
    fn a_notice_ends_with_its_answer_or_the_command_that_lists_it_again() {
        let notice = |source| Notice::new(source, "Sam", "hi", "", 1);
        assert_eq!(
            command_line(
                &notice(NoticeSource::Escalation)
                    .with_next_step(Some(".mesh envoy answer q-1 \"\"".to_string()))
            )
            .as_deref(),
            Some("answer with .mesh envoy answer q-1 \"\"")
        );
        for (source, listing) in [
            (NoticeSource::Escalation, ".mesh envoy questions"),
            (NoticeSource::Message, ".mesh messaging inbox"),
            (NoticeSource::Reply, ".mesh messaging inbox"),
            (NoticeSource::Work, ".mesh messaging inbox"),
            (NoticeSource::Knock, ".mesh access requests"),
            (NoticeSource::Access, ".mesh files requests"),
        ] {
            assert_eq!(
                command_line(&notice(source)),
                Some(format!("also viewable with {listing}")),
                "{source:?}"
            );
        }
        for source in [
            NoticeSource::Propagation,
            NoticeSource::Relay,
            NoticeSource::Mesh,
            NoticeSource::Job,
            NoticeSource::JobFailed,
            NoticeSource::Unknown,
        ] {
            assert_eq!(command_line(&notice(source)), None, "{source:?}");
        }
    }

    #[test]
    fn a_notice_with_no_command_has_no_footer() {
        let theme = Theme::fallback(true);
        for source in [
            NoticeSource::Job,
            NoticeSource::JobFailed,
            NoticeSource::Relay,
            NoticeSource::Mesh,
            NoticeSource::Propagation,
            NoticeSource::Unknown,
        ] {
            let notice = Notice::new(source, "Sam", "hi", "", 1);
            assert!(
                command_footer(&notice, 40, CommandPrefix::Dot, &theme).is_empty(),
                "{source:?}"
            );
        }
        let knock = Notice::new(NoticeSource::Knock, "Jo", "hi", "", 1);
        assert_eq!(
            command_footer(&knock, 80, CommandPrefix::Dot, &theme).len(),
            2
        );
    }
}
