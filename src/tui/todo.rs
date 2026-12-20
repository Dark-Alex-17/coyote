//! The todo panel: the turn's goal and checklist, shown beside the
//! transcript on Ctrl+X. The list is read from the context between turns and
//! from `TodoUpdated` events while one runs. A list longer than the panel
//! scrolls, by Alt+PgUp / Alt+PgDn and by the wheel over it, and its
//! borders count the lines out of view above and below.
//! Alt+X, or a click on the panel's title, opens the whole list in a
//! pop-up laid out like the key help, every item wrapped rather than cut.
//! Sub-todos sit indented under their parent in both; the pop-up's
//! highlight folds them away, and Enter on a removed item says why.

use super::bottom_pane::step_highlight;
use super::cells::{COLLAPSED_ARROW, EXPANDED_ARROW};
use super::fold::{self, FoldTree};
use super::help::{MARGIN, fitting_hint};
use super::render;
use super::theme::{DIM, Theme};
use crate::config::todo::{TodoItem, TodoList, TodoRow, TodoStatus, drop_descendants, tree_order};
use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Clear, Paragraph, Widget};
use std::collections::HashSet;
use std::ops::Range;

/// Narrowest frame that keeps a transcript beside the panel; under it
/// the panel takes the whole transcript area.
const SPLIT_MIN_WIDTH: u16 = 60;
const PANEL_MIN_WIDTH: u16 = 20;
const PANEL_MAX_WIDTH: u16 = 40;
/// Columns of an item's `[ ] ` marker, which its wrapped lines are
/// indented by.
const MARKER_WIDTH: usize = 4;
/// Columns of the fold arrow in front of a tree's rows.
const ARROW_WIDTH: usize = 2;
/// Widest the removal-reason box grows inside the pop-up.
const REASON_MAX_WIDTH: u16 = 50;

const REVERSED: Style = Style::new().add_modifier(Modifier::REVERSED);

#[derive(Default)]
pub(super) struct TodoPanel {
    visible: bool,
    goal: String,
    items: Vec<TodoItem>,
    /// Ids of folded todos, shared by the panel and the pop-up.
    folds: HashSet<usize>,
    /// The first line shown, counted in the wrapped list.
    top: usize,
    /// Lines the last frame had room for, what a page moves by.
    page: usize,
    /// Wrapped lines of the last frame, which the scroll is clamped to.
    last_total: usize,
    /// Where the last frame drew the panel, for the wheel to find it.
    last_area: Rect,
}

impl TodoPanel {
    pub(super) fn toggle(&mut self) {
        self.visible = !self.visible;
        if !self.visible {
            self.last_area = Rect::ZERO;
        }
    }

    pub(super) fn visible(&self) -> bool {
        self.visible
    }

    /// A new goal is a new list, read from its top with no folds;
    /// otherwise folds on ids that no longer exist are dropped (an empty
    /// list drops them all, since ids restart after init or clear).
    pub(super) fn set(&mut self, list: TodoList) {
        if list.goal != self.goal {
            self.top = 0;
            self.folds.clear();
        } else {
            self.folds
                .retain(|id| list.todos.iter().any(|todo| todo.id == *id));
        }
        self.goal = list.goal;
        self.items = list.todos;
    }

    /// The rows both views draw: tree order with folded rows' descendants
    /// dropped. The pop-up's highlight moves over the same rows.
    fn visible_rows(&self) -> Vec<TodoRow<'_>> {
        drop_descendants(tree_order(&self.items), |item| {
            self.folds.contains(&item.id)
        })
    }

    /// Moves the list by `delta` lines, down when positive, within what
    /// the last frame showed.
    pub(super) fn scroll(&mut self, delta: i32) {
        let top = self
            .top
            .saturating_add_signed(isize::try_from(delta).unwrap_or(0));
        self.top = top.min(self.bottom());
    }

    /// Moves the list by a panel's height, down when `direction` is
    /// positive.
    pub(super) fn page(&mut self, direction: i32) {
        let page = i32::try_from(self.page.max(1)).unwrap_or(i32::MAX);
        self.scroll(direction.saturating_mul(page));
    }

    /// Whether the last frame drew the panel over this cell.
    pub(super) fn contains(&self, column: u16, row: u16) -> bool {
        self.visible && self.last_area.contains(Position::new(column, row))
    }

    /// Whether the last frame drew the panel's top border, its title,
    /// over this cell.
    pub(super) fn title_contains(&self, column: u16, row: u16) -> bool {
        let title = Rect {
            height: self.last_area.height.min(1),
            ..self.last_area
        };
        self.visible && title.contains(Position::new(column, row))
    }

    /// The furthest the top can go: the last page starts there.
    fn bottom(&self) -> usize {
        self.last_total.saturating_sub(self.page)
    }

    /// Columns the panel takes beside a transcript in a frame `width`
    /// wide, or None when the frame is too narrow to share and the panel
    /// takes the whole area.
    pub(super) fn width_beside(width: u16) -> Option<u16> {
        (width >= SPLIT_MIN_WIDTH).then(|| (width / 3).clamp(PANEL_MIN_WIDTH, PANEL_MAX_WIDTH))
    }

    pub(super) fn view<'a>(&'a mut self, theme: &'a Theme) -> TodoView<'a> {
        TodoView { panel: self, theme }
    }
}

/// The goal and every row laid out at `width`, nothing cut: a sub-todo
/// sits `indent_step` columns further in than its parent, and an item's
/// text wraps under itself, clear of its marker. Also returns the lines
/// each row took, in row order.
fn item_lines(
    goal: &str,
    rows: &[TodoRow<'_>],
    folds: &HashSet<usize>,
    width: u16,
    indent_step: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, Vec<Range<usize>>) {
    let mut lines = Vec::new();
    if !goal.is_empty() {
        lines.extend(render::plain_lines(goal, width, theme.heading));
    }
    if rows.is_empty() {
        lines.extend(render::plain_lines("(no todos)", width, DIM));
    }
    // A flat list draws no arrow column, so it reads as it did before
    // sub-todos existed.
    let tree = rows.iter().any(|row| row.depth > 0 || row.descendants > 0);
    let mut ranges = Vec::with_capacity(rows.len());
    for row in rows {
        let item = row.item;
        let (mark, style) = match item.status() {
            TodoStatus::Removed => ("[-] ", theme.todo_removed),
            TodoStatus::Done => ("[x] ", theme.todo_done),
            TodoStatus::Pending => ("[ ] ", theme.todo_open),
        };
        let folded = row.descendants > 0 && folds.contains(&item.id);
        let gutter = if tree {
            let arrow = match (row.descendants > 0, folded) {
                (false, _) => "  ",
                (true, true) => COLLAPSED_ARROW,
                (true, false) => EXPANDED_ARROW,
            };
            format!("{}{arrow}", " ".repeat(row.depth * indent_step))
        } else {
            String::new()
        };
        let lead = if tree {
            row.depth * indent_step + ARROW_WIDTH + MARKER_WIDTH
        } else {
            MARKER_WIDTH
        };
        let desc = if folded {
            format!("{} (+{})", item.desc, row.descendants)
        } else {
            item.desc.clone()
        };
        let text_width = u16::try_from(usize::from(width).saturating_sub(lead)).unwrap_or(0);
        let start = lines.len();
        for (i, line) in render::plain_lines(&desc, text_width, style)
            .into_iter()
            .enumerate()
        {
            let mut spans = Vec::new();
            if i > 0 {
                spans.push(Span::raw(" ".repeat(lead)));
            } else {
                if !gutter.is_empty() {
                    spans.push(Span::raw(gutter.clone()));
                }
                spans.push(Span::styled(mark, style));
            }
            spans.extend(line.spans);
            lines.push(Line::from(spans));
        }
        ranges.push(start..lines.len());
    }
    (lines, ranges)
}

/// The full tree, rows addressed by index: the full rows rather than the
/// visible ones, so unfolding a folded row finds its first child.
struct TodoNav<'a>(Vec<TodoRow<'a>>);

impl TodoNav<'_> {
    fn position(&self, id: usize) -> Option<usize> {
        self.0.iter().position(|row| row.item.id == id)
    }
}

impl FoldTree for TodoNav<'_> {
    type At = usize;
    type Key = usize;

    fn fold_key(&self, at: usize) -> usize {
        self.0[at].item.id
    }

    /// The nearest earlier row with a smaller depth.
    fn parent(&self, at: usize) -> Option<usize> {
        let depth = self.0[at].depth;
        (0..at).rev().find(|&i| self.0[i].depth < depth)
    }

    fn first_child(&self, at: usize) -> Option<usize> {
        (self.0[at].descendants > 0).then_some(at + 1)
    }
}

/// The hint for a pop-up `width` columns wide; Enter only does something
/// on a removed row, so only then is it offered.
fn popup_hint(width: u16, on_removed: bool) -> &'static str {
    if on_removed {
        fitting_hint(
            width,
            &[
                "j/k move  h/l fold  Enter why removed  q/Esc close",
                "Enter why removed  q/Esc close",
                "Enter why removed",
            ],
        )
    } else {
        fitting_hint(
            width,
            &[
                "j/k move  h/l fold  Space toggle  PgUp/Dn page  q/Esc close",
                "j/k move  h/l fold  q/Esc close",
                "q/Esc close",
            ],
        )
    }
}

/// Where the todo pop-up is scrolled to and which item it highlights.
/// The list itself is read from the panel at each frame, so an update
/// shows while the pop-up is open; the highlight is reconciled with it
/// lazily, at the next frame or key.
#[derive(Debug, Default)]
pub(super) struct TodoPopup {
    top: usize,
    /// Text rows of the last frame drawn, what a page step moves by.
    page: usize,
    /// The last frame's text length, which the scroll is clamped to.
    last_total: usize,
    /// Highlighted todo id; None before the first resolve or for an
    /// empty list.
    selected: Option<usize>,
    /// Visible-row index of the highlight, used when its id disappears.
    selected_row: usize,
    /// Set by highlight moves; the next frame scrolls just enough to
    /// show the highlight.
    pin: bool,
    /// The removal-reason box is open over the highlighted row. Read for
    /// key routing, so between an update and the next frame it can still
    /// be true for a row that is gone; keys then follow the box on screen.
    pub(super) reason_open: bool,
}

impl TodoPopup {
    /// Re-resolves the highlight against the panel's current rows and
    /// returns them: a still-visible id is kept; otherwise the row at
    /// `selected_row` is taken, clamped to the last row (the first row
    /// when nothing was selected yet). Closes the reason box when the
    /// highlighted row is gone or no longer removed.
    fn resolve<'p>(&mut self, panel: &'p TodoPanel) -> Vec<TodoRow<'p>> {
        let rows = panel.visible_rows();
        let at = self
            .selected
            .and_then(|id| rows.iter().position(|row| row.item.id == id))
            .or_else(|| {
                rows.len()
                    .checked_sub(1)
                    .map(|last| self.selected_row.min(last))
            });
        self.selected_row = at.unwrap_or(0);
        self.selected = at.map(|at| rows[at].item.id);
        if !at.is_some_and(|at| rows[at].item.is_removed()) {
            self.reason_open = false;
        }
        rows
    }

    pub(super) fn move_highlight(&mut self, delta: i32, panel: &TodoPanel) {
        let rows = self.resolve(panel);
        if rows.is_empty() {
            return;
        }
        let at = step_highlight(self.selected_row, delta, rows.len());
        self.selected_row = at;
        self.selected = Some(rows[at].item.id);
        self.pin = true;
    }

    /// Folds the highlighted todo; one folded already, or with no
    /// sub-todos, hands the highlight to its parent.
    pub(super) fn fold_selected(&mut self, panel: &mut TodoPanel) {
        self.resolve(panel);
        let Some(id) = self.selected else {
            return;
        };
        let nav = TodoNav(tree_order(&panel.items));
        if let Some(at) = nav.position(id)
            && let Some(parent) = fold::fold(&nav, &mut panel.folds, at)
        {
            self.selected = Some(nav.fold_key(parent));
        }
        self.pin = true;
    }

    /// Unfolds the highlighted todo; one already open hands the highlight
    /// to its first sub-todo.
    pub(super) fn unfold_selected(&mut self, panel: &mut TodoPanel) {
        self.resolve(panel);
        let Some(id) = self.selected else {
            return;
        };
        let nav = TodoNav(tree_order(&panel.items));
        if let Some(at) = nav.position(id)
            && let Some(child) = fold::unfold(&nav, &mut panel.folds, at)
        {
            self.selected = Some(nav.fold_key(child));
        }
        self.pin = true;
    }

    pub(super) fn toggle_selected_fold(&mut self, panel: &mut TodoPanel) {
        self.resolve(panel);
        let Some(id) = self.selected else {
            return;
        };
        let nav = TodoNav(tree_order(&panel.items));
        if let Some(at) = nav.position(id) {
            fold::toggle(&nav, &mut panel.folds, at);
        }
        self.pin = true;
    }

    /// Opens the reason box when the highlighted todo is removed.
    pub(super) fn show_reason(&mut self, panel: &TodoPanel) {
        let rows = self.resolve(panel);
        self.reason_open = self
            .selected
            .is_some_and(|_| rows[self.selected_row].item.is_removed());
    }

    pub(super) fn close_reason(&mut self) {
        self.reason_open = false;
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

    pub(super) fn half_page(&mut self, direction: i32) {
        let rows = i32::try_from((self.page / 2).max(1)).unwrap_or(i32::MAX);
        self.scroll(direction.saturating_mul(rows));
    }

    pub(super) fn jump_to_top(&mut self) {
        self.top = 0;
    }

    pub(super) fn jump_to_bottom(&mut self) {
        self.top = self.bottom();
    }

    /// The highest `top` that still fills the last frame; before any
    /// frame there is no bound yet.
    fn bottom(&self) -> usize {
        if self.page == 0 {
            return usize::MAX;
        }
        self.last_total.saturating_sub(self.page)
    }

    pub(super) fn view<'a>(
        &'a mut self,
        panel: &'a TodoPanel,
        theme: &'a Theme,
    ) -> TodoPopupView<'a> {
        TodoPopupView {
            popup: self,
            panel,
            theme,
        }
    }
}

pub(super) struct TodoPopupView<'a> {
    popup: &'a mut TodoPopup,
    panel: &'a TodoPanel,
    theme: &'a Theme,
}

impl Widget for TodoPopupView<'_> {
    /// `area` is the screen above the status line, as for the key help.
    /// With no row left for the list only the frame is drawn, so no
    /// position names lines that cannot be seen.
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area()).inner(MARGIN);
        if area.is_empty() {
            return;
        }
        let popup = self.popup;
        let rows = popup.resolve(self.panel);
        let highlighted = popup.selected.map(|_| rows[popup.selected_row].item);
        let on_removed = highlighted.is_some_and(TodoItem::is_removed);
        let block = Block::bordered()
            .title(Span::styled("Todo", self.theme.heading))
            .title_bottom(Line::styled(popup_hint(area.width, on_removed), DIM));
        let inner = block.inner(area);
        let (text, ranges) = item_lines(
            &self.panel.goal,
            &rows,
            &self.panel.folds,
            inner.width,
            2,
            self.theme,
        );
        let total = text.len();
        let height = usize::from(inner.height);
        let lit = popup.selected.map(|_| ranges[popup.selected_row].clone());
        popup.page = height.max(1);
        popup.last_total = total;
        if std::mem::take(&mut popup.pin)
            && let Some(lit) = &lit
        {
            if lit.end > popup.top + height {
                popup.top = lit.end - height;
            }
            popup.top = popup.top.min(lit.start);
        }
        popup.top = popup.top.min(popup.bottom());
        Clear.render(area, buf);
        buf.set_style(area, self.theme.surface_raised);
        if inner.is_empty() {
            block.render(area, buf);
            return;
        }
        let start = popup.top;
        let end = (start + height).min(total);
        let position = format!("{}-{end}/{total}", (start + 1).min(end));
        block
            .title(Line::styled(position, DIM).right_aligned())
            .render(area, buf);
        let visible: Vec<Line<'static>> = text.into_iter().skip(start).take(height).collect();
        Paragraph::new(visible).render(inner, buf);
        if let Some(lit) = lit {
            for line in lit.start.max(start)..lit.end.min(end) {
                let y = inner.y + u16::try_from(line - start).unwrap_or(u16::MAX);
                buf.set_style(
                    Rect {
                        y,
                        height: 1,
                        ..inner
                    },
                    REVERSED,
                );
            }
        }
        if popup.reason_open
            && let Some(removal) = highlighted.and_then(|item| item.removed.as_ref())
        {
            let title = match removal.removed_with {
                Some(ancestor) => format!("Removed with todo {ancestor}"),
                None => "Removed".to_string(),
            };
            ReasonBox {
                title,
                reason: &removal.reason,
                theme: self.theme,
            }
            .render(inner, buf);
        }
    }
}

/// Why a todo was removed, in a small box centred over the list.
struct ReasonBox<'a> {
    title: String,
    reason: &'a str,
    theme: &'a Theme,
}

impl Widget for ReasonBox<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let width = area.width.saturating_sub(4).min(REASON_MAX_WIDTH);
        if width < 3 {
            return;
        }
        let body = render::plain_lines(self.reason, width - 2, self.theme.todo_open);
        let height = u16::try_from(body.len() + 2)
            .unwrap_or(u16::MAX)
            .min(area.height);
        let boxed = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        Clear.render(boxed, buf);
        buf.set_style(boxed, self.theme.surface_raised);
        let block = Block::bordered().title(Span::styled(self.title, self.theme.heading));
        let inner = block.inner(boxed);
        block.render(boxed, buf);
        Paragraph::new(body).render(inner, buf);
    }
}

pub(super) struct TodoView<'a> {
    panel: &'a mut TodoPanel,
    theme: &'a Theme,
}

impl Widget for TodoView<'_> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let area = area.intersection(*buf.area());
        let panel = self.panel;
        panel.last_area = area;
        if area.is_empty() {
            return;
        }
        let mut block = Block::bordered().title("Todo");
        let inner = block.inner(area);
        if inner.is_empty() {
            block.render(area, buf);
            return;
        }
        let (lines, _) = item_lines(
            &panel.goal,
            &panel.visible_rows(),
            &panel.folds,
            inner.width,
            1,
            self.theme,
        );
        let rows = usize::from(inner.height);
        panel.page = rows;
        panel.last_total = lines.len();
        panel.top = panel.top.min(panel.bottom());
        let above = panel.top;
        let below = lines.len().saturating_sub(panel.top + rows);
        if above > 0 {
            block = block.title(Line::styled(format!("(+{above} above)"), DIM).right_aligned());
        }
        if below > 0 {
            block =
                block.title_bottom(Line::styled(format!("(+{below} below)"), DIM).right_aligned());
        }
        block.render(area, buf);
        let visible: Vec<Line<'static>> = lines.into_iter().skip(above).take(rows).collect();
        Paragraph::new(visible).render(inner, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::todo::Removal;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    #[test]
    fn the_panel_shares_wide_frames_and_takes_narrow_ones() {
        assert_eq!(TodoPanel::width_beside(59), None);
        assert_eq!(TodoPanel::width_beside(60), Some(20));
        assert_eq!(TodoPanel::width_beside(90), Some(30));
        assert_eq!(TodoPanel::width_beside(200), Some(40));
    }

    #[test]
    fn an_update_with_the_same_goal_replaces_the_items() {
        let mut panel = TodoPanel::default();
        panel.set(list(
            "ship it",
            vec![TodoItem {
                id: 1,
                desc: "write".to_string(),
                ..Default::default()
            }],
        ));
        panel.set(list(
            "ship it",
            vec![TodoItem {
                id: 1,
                desc: "write".to_string(),
                done: true,
                ..Default::default()
            }],
        ));
        assert_eq!(panel.goal, "ship it");
        assert!(panel.items[0].done);
        assert!(!panel.visible());
        panel.toggle();
        assert!(panel.visible());
    }

    fn list(goal: &str, todos: Vec<TodoItem>) -> TodoList {
        TodoList {
            goal: goal.to_string(),
            todos,
        }
    }

    fn items(count: usize) -> Vec<TodoItem> {
        (1..=count)
            .map(|id| TodoItem {
                id,
                desc: format!("step {id}"),
                ..Default::default()
            })
            .collect()
    }

    fn child(id: usize, parent: Option<usize>) -> TodoItem {
        TodoItem {
            id,
            desc: format!("step {id}"),
            parent,
            ..Default::default()
        }
    }

    /// 1 holds 2, 2 holds 3; 4 stands alone, removed.
    fn nested() -> Vec<TodoItem> {
        vec![
            child(1, None),
            child(2, Some(1)),
            child(3, Some(2)),
            TodoItem {
                done: true,
                removed: Some(Removal {
                    reason: "not needed".to_string(),
                    removed_with: None,
                }),
                ..child(4, None)
            },
        ]
    }

    /// The panel drawn into a 24x7 frame: five rows inside the border.
    fn draw(panel: &mut TodoPanel) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(24, 7)).unwrap();
        let theme = Theme::fallback(false);
        terminal
            .draw(|frame| frame.render_widget(panel.view(&theme), frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// A list longer than the panel shows its first page with the lines
    /// below counted on the bottom border; scrolling and paging move it,
    /// count the lines above on the top border, and stop at either end.
    #[test]
    fn a_long_list_scrolls_and_counts_what_is_out_of_view() {
        let mut panel = TodoPanel::default();
        panel.toggle();
        panel.set(list("", items(12)));
        let rows = draw(&mut panel);
        assert!(rows[1].contains("[ ] step 1"), "{rows:#?}");
        assert!(rows[5].contains("[ ] step 5"), "{rows:#?}");
        assert!(rows[6].contains("(+7 below)"), "{rows:#?}");
        assert!(!rows[0].contains("above"), "{rows:#?}");

        panel.scroll(1);
        let rows = draw(&mut panel);
        assert!(rows[1].contains("step 2"), "{rows:#?}");
        assert!(rows[0].contains("(+1 above)"), "{rows:#?}");
        assert!(rows[6].contains("(+6 below)"), "{rows:#?}");

        panel.page(1);
        panel.page(1);
        let rows = draw(&mut panel);
        assert!(rows[5].contains("step 12"), "{rows:#?}");
        assert!(rows[0].contains("(+7 above)"), "{rows:#?}");
        assert!(!rows[6].contains("below"), "{rows:#?}");

        panel.page(-1);
        let rows = draw(&mut panel);
        assert!(rows[1].contains("step 3"), "{rows:#?}");
        panel.scroll(-100);
        let rows = draw(&mut panel);
        assert!(rows[1].contains("step 1"), "{rows:#?}");
        assert!(!rows[0].contains("above"), "{rows:#?}");

        panel.page(1);
        panel.set(list("", items(12)));
        assert!(
            draw(&mut panel)[0].contains("above"),
            "an update moved a scrolled list"
        );
        panel.set(list("a new goal", items(12)));
        let rows = draw(&mut panel);
        assert!(
            rows[1].contains("a new goal"),
            "a new list did not open at its top: {rows:#?}"
        );
    }

    /// A list that fits shows whole with no counts and does not move.
    #[test]
    fn a_list_that_fits_does_not_scroll() {
        let mut panel = TodoPanel::default();
        panel.toggle();
        panel.set(list("goal", items(3)));
        draw(&mut panel);
        panel.page(1);
        let rows = draw(&mut panel);
        assert!(rows[1].contains("goal"), "{rows:#?}");
        assert!(rows[4].contains("step 3"), "{rows:#?}");
        assert!(
            !rows
                .iter()
                .any(|row| row.contains("above") || row.contains("below"))
        );
        assert!(panel.contains(3, 3));
        assert!(panel.title_contains(3, 0));
        assert!(!panel.title_contains(3, 1), "a row under the title");
        panel.toggle();
        assert!(!panel.contains(3, 3), "a hidden panel takes no wheel");
        assert!(!panel.title_contains(3, 0), "a hidden panel has no title");
    }

    /// Five levels in the narrowest side panel still leave the deepest
    /// item a column of text.
    #[test]
    fn five_levels_fit_a_twenty_column_panel() {
        let mut panel = TodoPanel::default();
        panel.toggle();
        panel.set(list(
            "",
            (1..=5)
                .map(|id| child(id, id.checked_sub(1).filter(|&parent| parent > 0)))
                .collect(),
        ));
        let mut terminal = Terminal::new(TestBackend::new(20, 12)).unwrap();
        let theme = Theme::fallback(false);
        terminal
            .draw(|frame| frame.render_widget(panel.view(&theme), frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let row = |y: u16| -> String { (0..20).map(|x| buffer[(x, y)].symbol()).collect() };
        assert!(row(5).contains("[ ] step 5"), "{buffer:?}");
    }

    #[test]
    fn folds_survive_an_update_with_the_same_goal_and_ids() {
        let mut panel = TodoPanel::default();
        panel.set(list("goal", nested()));
        panel.folds.insert(1);
        panel.set(list("goal", nested()));
        assert_eq!(panel.folds, HashSet::from([1]));
        assert_eq!(panel.visible_rows().len(), 2);
    }

    #[test]
    fn an_empty_list_clears_the_folds() {
        let mut panel = TodoPanel::default();
        panel.set(list("goal", nested()));
        panel.folds.insert(1);
        panel.set(list("goal", Vec::new()));
        assert!(panel.folds.is_empty());
    }

    #[test]
    fn a_new_goal_clears_the_folds() {
        let mut panel = TodoPanel::default();
        panel.set(list("goal", nested()));
        panel.folds.insert(1);
        panel.set(list("another goal", nested()));
        assert!(panel.folds.is_empty());
    }

    fn texts(lines: &[Line<'_>]) -> Vec<String> {
        lines.iter().map(Line::to_string).collect()
    }

    /// The pop-up's list keeps every word of an item, wrapped under its
    /// text and clear of the marker, with the goal first.
    #[test]
    fn the_row_builder_wraps_items_under_their_text() {
        let theme = Theme::fallback(false);
        let items = vec![
            TodoItem {
                id: 1,
                desc: "write the parser".to_string(),
                done: true,
                ..Default::default()
            },
            TodoItem {
                id: 2,
                desc: "wire it into the loop and test it".to_string(),
                ..Default::default()
            },
        ];
        let folds = HashSet::new();
        let (lines, _) = item_lines("ship it", &tree_order(&items), &folds, 16, 2, &theme);
        assert_eq!(
            texts(&lines),
            [
                "ship it",
                "[x] write the",
                "    parser",
                "[ ] wire it into",
                "    the loop and",
                "    test it",
            ]
        );
        assert_eq!(lines[0].spans[0].style, theme.heading);
        assert_eq!(lines[1].spans[0].style, theme.todo_done);
        assert_eq!(lines[3].spans[0].style, theme.todo_open);
        let (lines, _) = item_lines("", &[], &folds, 16, 2, &theme);
        assert_eq!(texts(&lines), ["(no todos)"]);
    }

    /// A tree indents each level, draws a fold arrow on a parent and
    /// counts what a folded one hides, and marks a removed item.
    #[test]
    fn the_row_builder_indents_a_tree_and_counts_what_a_fold_hides() {
        let theme = Theme::fallback(false);
        let items = nested();
        let rows = tree_order(&items);
        let (lines, ranges) = item_lines("", &rows, &HashSet::new(), 40, 2, &theme);
        assert_eq!(
            texts(&lines),
            [
                format!("{EXPANDED_ARROW}[ ] step 1"),
                format!("  {EXPANDED_ARROW}[ ] step 2"),
                "      [ ] step 3".to_string(),
                "  [-] step 4".to_string(),
            ]
        );
        assert_eq!(ranges, [0..1, 1..2, 2..3, 3..4]);
        assert_eq!(lines[3].spans[1].style, theme.todo_removed);
        let folds = HashSet::from([1]);
        let panel = TodoPanel {
            items,
            folds,
            ..TodoPanel::default()
        };
        let (lines, _) = item_lines("", &panel.visible_rows(), &panel.folds, 40, 2, &theme);
        assert_eq!(
            texts(&lines),
            [
                format!("{COLLAPSED_ARROW}[ ] step 1 (+2)"),
                "  [-] step 4".to_string(),
            ]
        );
    }

    /// The pop-up drawn into a 30x8 frame: a margin and a border leave
    /// four rows for the list.
    fn draw_popup(popup: &mut TodoPopup, panel: &TodoPanel) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(30, 8)).unwrap();
        let theme = Theme::fallback(false);
        terminal
            .draw(|frame| frame.render_widget(popup.view(panel, &theme), frame.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    /// The pop-up scrolls within its list and says where it is; the top
    /// and bottom jumps land on either end, and it reads a hidden panel.
    #[test]
    fn the_popup_scrolls_within_the_list() {
        let mut panel = TodoPanel::default();
        panel.set(list("goal", items(9)));
        let mut popup = TodoPopup::default();
        let rows = draw_popup(&mut popup, &panel);
        assert!(
            rows[1].contains("Todo") && rows[1].contains("1-4/10"),
            "{rows:#?}"
        );
        assert!(rows[2].contains("goal"), "{rows:#?}");
        popup.scroll(1);
        let rows = draw_popup(&mut popup, &panel);
        assert!(rows[2].contains("[ ] step 1"), "{rows:#?}");
        popup.page(1);
        assert!(draw_popup(&mut popup, &panel)[1].contains("5-8/10"));
        popup.jump_to_bottom();
        let rows = draw_popup(&mut popup, &panel);
        assert!(rows[1].contains("7-10/10"), "{rows:#?}");
        assert!(rows[5].contains("step 9"), "{rows:#?}");
        popup.scroll(5);
        assert_eq!(popup.top, 6);
        popup.jump_to_top();
        assert!(draw_popup(&mut popup, &panel)[2].contains("goal"));
        assert!(!panel.visible());
    }

    /// Ctrl+D moves the list half the rows the pop-up last showed, and
    /// Ctrl+U brings it back.
    #[test]
    fn a_half_page_scrolls_half_the_rows_shown_and_back() {
        let mut panel = TodoPanel::default();
        panel.set(list("goal", items(9)));
        let mut popup = TodoPopup::default();
        draw_popup(&mut popup, &panel);
        assert_eq!(popup.page, 4);
        popup.half_page(1);
        assert_eq!(popup.top, 2);
        assert!(draw_popup(&mut popup, &panel)[1].contains("3-6/10"));
        popup.half_page(-1);
        assert_eq!(popup.top, 0);
    }

    /// The pop-up over `items` with its first frame drawn.
    fn opened(items: Vec<TodoItem>) -> (TodoPanel, TodoPopup) {
        let mut panel = TodoPanel::default();
        panel.set(list("goal", items));
        let mut popup = TodoPopup::default();
        draw_popup(&mut popup, &panel);
        (panel, popup)
    }

    #[test]
    fn the_highlight_starts_on_the_first_row() {
        let (_, popup) = opened(nested());
        assert_eq!(popup.selected, Some(1));
        assert_eq!(popup.selected_row, 0);
    }

    /// h on an open parent folds it, and again climbs to its parent.
    #[test]
    fn h_folds_an_open_parent_then_moves_to_its_parent() {
        let (mut panel, mut popup) = opened(nested());
        popup.move_highlight(1, &panel);
        popup.fold_selected(&mut panel);
        assert_eq!(popup.selected, Some(2));
        assert_eq!(panel.folds, HashSet::from([2]));
        let shown: Vec<usize> = panel.visible_rows().iter().map(|r| r.item.id).collect();
        assert_eq!(shown, [1, 2, 4]);
        popup.fold_selected(&mut panel);
        assert_eq!(popup.selected, Some(1));
        assert_eq!(panel.folds, HashSet::from([2]));
    }

    /// l on a folded parent unfolds it, and again moves to its first child.
    #[test]
    fn l_unfolds_a_folded_parent_then_moves_to_its_first_child() {
        let (mut panel, mut popup) = opened(nested());
        panel.folds.insert(1);
        popup.unfold_selected(&mut panel);
        assert!(panel.folds.is_empty());
        assert_eq!(popup.selected, Some(1));
        popup.unfold_selected(&mut panel);
        assert_eq!(popup.selected, Some(2));
    }

    #[test]
    fn space_toggles_the_highlighted_fold() {
        let (mut panel, mut popup) = opened(nested());
        popup.toggle_selected_fold(&mut panel);
        assert_eq!(panel.folds, HashSet::from([1]));
        popup.toggle_selected_fold(&mut panel);
        assert!(panel.folds.is_empty());
        assert_eq!(popup.selected, Some(1));
    }

    /// Moving past the last row on screen scrolls just enough to show
    /// the highlight.
    #[test]
    fn the_highlight_stays_in_view() {
        let (panel, mut popup) = opened(items(9));
        for _ in 0..5 {
            popup.move_highlight(1, &panel);
        }
        let rows = draw_popup(&mut popup, &panel);
        assert_eq!(popup.selected, Some(6));
        assert!(rows[5].contains("step 6"), "{rows:#?}");
        assert!(rows[1].contains("4-7/10"), "{rows:#?}");
    }

    /// When the highlighted item goes, the highlight takes the row now
    /// at its place, or the last row when the list got shorter.
    #[test]
    fn a_vanished_highlight_moves_to_the_row_at_its_place() {
        let (mut panel, mut popup) = opened(items(5));
        popup.move_highlight(2, &panel);
        let mut fewer = items(5);
        fewer.remove(2);
        panel.set(list("goal", fewer));
        draw_popup(&mut popup, &panel);
        assert_eq!(popup.selected, Some(4));
        panel.set(list("goal", items(2)));
        draw_popup(&mut popup, &panel);
        assert_eq!(popup.selected, Some(2));
    }

    /// Paging and the wheel move the list, never the highlight.
    #[test]
    fn scrolling_leaves_the_highlight_where_it_was() {
        let (panel, mut popup) = opened(items(9));
        popup.page(1);
        popup.scroll(1);
        draw_popup(&mut popup, &panel);
        assert!(popup.top > 0);
        assert_eq!(popup.selected, Some(1));
    }

    /// Enter opens the reason only on a removed item; any other row
    /// leaves the box shut.
    #[test]
    fn the_reason_box_opens_only_on_a_removed_row() {
        let (panel, mut popup) = opened(nested());
        popup.show_reason(&panel);
        assert!(!popup.reason_open);
        popup.move_highlight(3, &panel);
        popup.show_reason(&panel);
        assert!(popup.reason_open);
        let rows = draw_popup(&mut popup, &panel);
        assert!(rows.iter().any(|row| row.contains("Removed")), "{rows:#?}");
        assert!(
            rows.iter().any(|row| row.contains("not needed")),
            "{rows:#?}"
        );
        popup.close_reason();
        assert!(!popup.reason_open);
    }

    /// The hint offers Enter only while a removed row is highlighted.
    #[test]
    fn the_hint_offers_enter_only_on_a_removed_row() {
        let mut terminal = Terminal::new(TestBackend::new(60, 10)).unwrap();
        let theme = Theme::fallback(false);
        let (panel, mut popup) = opened(nested());
        let mut hint_row = |popup: &mut TodoPopup| -> String {
            terminal
                .draw(|frame| frame.render_widget(popup.view(&panel, &theme), frame.area()))
                .unwrap();
            let buffer = terminal.backend().buffer();
            (0..60).map(|x| buffer[(x, 8)].symbol()).collect()
        };
        assert!(!hint_row(&mut popup).contains("Enter"));
        popup.move_highlight(3, &panel);
        let hint = hint_row(&mut popup);
        assert!(hint.contains("Enter why removed"), "{hint}");
    }

    /// Every hint fits whole on the pop-up at 80 and 40 columns.
    #[test]
    fn every_popup_hint_fits_at_both_snapshot_widths() {
        assert!(popup_hint(78, false).starts_with("j/k move  h/l fold  Space"));
        assert_eq!(popup_hint(38, false), "j/k move  h/l fold  q/Esc close");
        assert!(popup_hint(78, true).starts_with("j/k move  h/l fold  Enter"));
        assert_eq!(popup_hint(38, true), "Enter why removed  q/Esc close");
    }
}
