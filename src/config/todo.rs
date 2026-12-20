use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt;

/// Top level is level 1.
pub const MAX_TODO_DEPTH: usize = 5;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TodoStatus {
    Pending,
    Done,
    Removed,
}

impl TodoStatus {
    fn icon(&self) -> &'static str {
        match self {
            TodoStatus::Pending => "○",
            TodoStatus::Done => "✓",
            TodoStatus::Removed => "-",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub id: usize,
    #[serde(alias = "description")]
    pub desc: String,
    pub done: bool,
    /// The parent's id (never a Vec position). None: top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed: Option<Removal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Removal {
    /// The reason the model gave when it removed the item.
    pub reason: String,
    /// On a descendant: the id of the ancestor whose removal took this item
    /// with it. None on the item the model named. A serialized session key,
    /// so renaming it later needs a serde alias.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub removed_with: Option<usize>,
}

impl Removal {
    fn note(&self) -> String {
        match self.removed_with {
            Some(ancestor) => format!("removed with todo {ancestor}"),
            None => format!("removed: {}", self.reason),
        }
    }
}

impl TodoItem {
    /// Removed wins over done: removal also sets `done = true`, so an older
    /// build that ignores `removed` shows the item as done, not as open work.
    pub fn status(&self) -> TodoStatus {
        if self.removed.is_some() {
            TodoStatus::Removed
        } else if self.done {
            TodoStatus::Done
        } else {
            TodoStatus::Pending
        }
    }

    pub fn is_removed(&self) -> bool {
        self.status() == TodoStatus::Removed
    }

    pub fn is_open(&self) -> bool {
        self.status() == TodoStatus::Pending
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TodoError {
    NotFound(usize),
    ParentNotFound(usize),
    ParentDone(usize),
    ParentRemoved(usize),
    TooDeep {
        parent: usize,
    },
    /// Open, non-removed descendants, in tree order.
    OpenSubTodos {
        id: usize,
        open: Vec<usize>,
    },
    /// remove on a done item.
    Done(usize),
    /// done or remove on a removed item.
    Removed(usize),
}

impl fmt::Display for TodoError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound(id) => write!(f, "Todo {id} not found"),
            Self::ParentNotFound(parent) => write!(f, "Parent todo {parent} not found"),
            Self::ParentDone(parent) => write!(
                f,
                "Todo {parent} is done; add sub-todos only under an open todo"
            ),
            Self::ParentRemoved(parent) => write!(
                f,
                "Todo {parent} was removed; add sub-todos only under an open todo"
            ),
            Self::TooDeep { parent } => write!(
                f,
                "Todo {parent} is at the deepest level; todos nest at most {MAX_TODO_DEPTH} levels"
            ),
            Self::OpenSubTodos { id, open } => {
                let open: Vec<String> = open.iter().map(usize::to_string).collect();
                write!(
                    f,
                    "Todo {id} has open sub-todos: {}. Finish them with todo__done or remove \
                     them with todo__remove first.",
                    open.join(", ")
                )
            }
            Self::Done(id) => write!(f, "Todo {id} is done and cannot be removed"),
            Self::Removed(id) => write!(f, "Todo {id} was removed"),
        }
    }
}

impl Error for TodoError {}

/// One row of the tree in display order.
pub struct TodoRow<'a> {
    pub item: &'a TodoItem,
    /// 0 = top level.
    pub depth: usize,
    /// Rows under this one in the tree_order output that produced it,
    /// removed ones included. They are the next `descendants` rows.
    pub descendants: usize,
}

/// Every item in display order (depth-first, siblings in Vec order), removed
/// ones included. A parent that is missing, or sits at or after the child in
/// the Vec, makes the child top-level, so hand-edited input never loops.
pub fn tree_order(items: &[TodoItem]) -> Vec<TodoRow<'_>> {
    let mut position = HashMap::new();
    for (pos, item) in items.iter().enumerate() {
        position.entry(item.id).or_insert(pos);
    }
    let mut children = vec![Vec::new(); items.len()];
    let mut top = Vec::new();
    for (pos, item) in items.iter().enumerate() {
        match item.parent.and_then(|parent| position.get(&parent)) {
            Some(&parent_pos) if parent_pos < pos => children[parent_pos].push(pos),
            _ => top.push(pos),
        }
    }

    let mut rows = Vec::with_capacity(items.len());
    let mut stack: Vec<(usize, usize)> = top.iter().rev().map(|&pos| (pos, 0)).collect();
    while let Some((pos, depth)) = stack.pop() {
        rows.push(TodoRow {
            item: &items[pos],
            depth,
            descendants: 0,
        });
        stack.extend(children[pos].iter().rev().map(|&child| (child, depth + 1)));
    }

    let mut open: Vec<usize> = Vec::new();
    for next in 0..=rows.len() {
        let next_depth = rows.get(next).map(|row| row.depth);
        while let Some(&j) = open.last() {
            if next_depth.is_some_and(|depth| depth > rows[j].depth) {
                break;
            }
            open.pop();
            rows[j].descendants = next - j - 1;
        }
        if next < rows.len() {
            open.push(next);
        }
    }
    rows
}

/// Keeps every row matching `matches` but drops the rows under it, in one
/// pass over a tree_order result. `descendants` counts stay those of the
/// full tree (a folded row still reports what it hides).
pub fn drop_descendants<'a>(
    rows: Vec<TodoRow<'a>>,
    matches: impl Fn(&TodoItem) -> bool,
) -> Vec<TodoRow<'a>> {
    let mut skip_below: Option<usize> = None;
    rows.into_iter()
        .filter(|row| {
            if skip_below.is_some_and(|depth| row.depth > depth) {
                return false;
            }
            skip_below = matches(row.item).then_some(row.depth);
            true
        })
        .collect()
}

/// The rows under row `i` of a tree_order result.
fn subtree<'r, 'a>(rows: &'r [TodoRow<'a>], i: usize) -> &'r [TodoRow<'a>] {
    &rows[i + 1..=i + rows[i].descendants]
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoList {
    #[serde(default)]
    pub goal: String,
    #[serde(default)]
    pub todos: Vec<TodoItem>,
}

impl TodoList {
    pub fn new(goal: &str) -> Self {
        Self {
            goal: goal.to_string(),
            todos: Vec::new(),
        }
    }

    pub fn add(&mut self, task: &str, parent: Option<usize>) -> Result<usize, TodoError> {
        if let Some(parent) = parent {
            let rows = tree_order(&self.todos);
            let row = rows
                .iter()
                .find(|row| row.item.id == parent)
                .ok_or(TodoError::ParentNotFound(parent))?;
            match row.item.status() {
                TodoStatus::Removed => return Err(TodoError::ParentRemoved(parent)),
                TodoStatus::Done => return Err(TodoError::ParentDone(parent)),
                TodoStatus::Pending => {}
            }
            if row.depth + 1 >= MAX_TODO_DEPTH {
                return Err(TodoError::TooDeep { parent });
            }
        }
        let id = self.todos.iter().map(|t| t.id).max().unwrap_or(0) + 1;
        self.todos.push(TodoItem {
            id,
            desc: task.to_string(),
            parent,
            ..TodoItem::default()
        });
        Ok(id)
    }

    /// Ok on an already-done item.
    pub fn mark_done(&mut self, id: usize) -> Result<(), TodoError> {
        let rows = tree_order(&self.todos);
        let i = rows
            .iter()
            .position(|row| row.item.id == id)
            .ok_or(TodoError::NotFound(id))?;
        if rows[i].item.is_removed() {
            return Err(TodoError::Removed(id));
        }
        let open: Vec<usize> = subtree(&rows, i)
            .iter()
            .filter(|row| row.item.is_open())
            .map(|row| row.item.id)
            .collect();
        if !open.is_empty() {
            return Err(TodoError::OpenSubTodos { id, open });
        }
        if let Some(item) = self.todos.iter_mut().find(|t| t.id == id) {
            item.done = true;
        }
        Ok(())
    }

    /// Marks `id` and every not-yet-removed descendant removed (and done).
    /// Returns the ids it marked, `id` first, then in tree order.
    pub fn remove(&mut self, id: usize, reason: &str) -> Result<Vec<usize>, TodoError> {
        let rows = tree_order(&self.todos);
        let i = rows
            .iter()
            .position(|row| row.item.id == id)
            .ok_or(TodoError::NotFound(id))?;
        match rows[i].item.status() {
            TodoStatus::Removed => return Err(TodoError::Removed(id)),
            TodoStatus::Done => return Err(TodoError::Done(id)),
            TodoStatus::Pending => {}
        }
        let mut marked = vec![id];
        marked.extend(
            subtree(&rows, i)
                .iter()
                .filter(|row| !row.item.is_removed())
                .map(|row| row.item.id),
        );
        let descendants: HashSet<usize> = marked[1..].iter().copied().collect();
        for item in &mut self.todos {
            let removed_with = if item.id == id {
                None
            } else if descendants.contains(&item.id) {
                Some(id)
            } else {
                continue;
            };
            item.done = true;
            item.removed = Some(Removal {
                reason: reason.to_string(),
                removed_with,
            });
        }
        Ok(marked)
    }

    /// True when any row in the model view is still open.
    pub fn has_incomplete(&self) -> bool {
        self.model_rows().iter().any(|row| row.item.is_open())
    }

    /// Every item, removed ones included. The model view can be empty while
    /// this is false; see `model_view_is_empty`.
    pub fn is_empty(&self) -> bool {
        self.todos.is_empty()
    }

    /// True when the model view has no rows (every item removed, or none).
    pub fn model_view_is_empty(&self) -> bool {
        self.model_rows().is_empty()
    }

    /// Serde skip predicate for session persistence. Unlike `is_empty` (items
    /// only), the goal counts: a goal-only list right after `todo__init` must
    /// still serialize.
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    pub fn clear(&mut self) {
        self.goal.clear();
        self.todos.clear();
    }

    /// The model view: tree order without removed rows or anything under them.
    pub(crate) fn model_rows(&self) -> Vec<TodoRow<'_>> {
        let mut rows = drop_descendants(tree_order(&self.todos), TodoItem::is_removed);
        rows.retain(|row| !row.item.is_removed());
        rows
    }

    fn progress_line(&self) -> String {
        format!(
            "Progress: {}/{} completed",
            self.completed_count(),
            self.total_count()
        )
    }

    pub fn render_for_model(&self) -> String {
        let mut lines = Vec::new();
        if !self.goal.is_empty() {
            lines.push(format!("Goal: {}", self.goal));
        }
        lines.push(self.progress_line());
        for row in self.model_rows() {
            lines.push(format!(
                "  {}{} {}. {}",
                "  ".repeat(row.depth),
                row.item.status().icon(),
                row.item.id,
                row.item.desc
            ));
        }
        lines.join("\n")
    }

    /// The user's view: every item, removed ones struck through with their
    /// reason, under the model's progress numbers. No trailing newline.
    #[allow(dead_code)] // TASK-1185 adds the .list todo caller
    pub fn render_markdown(&self) -> String {
        let mut lines = Vec::new();
        if !self.goal.is_empty() {
            lines.push(format!("**Goal:** {}", self.goal));
            lines.push(String::new());
        }
        lines.push(self.progress_line());
        lines.push(String::new());
        for row in tree_order(&self.todos) {
            let indent = "  ".repeat(row.depth);
            let TodoItem { id, desc, .. } = row.item;
            lines.push(match row.item.status() {
                TodoStatus::Pending => format!("{indent}- [ ] {id}. {desc}"),
                TodoStatus::Done => format!("{indent}- [x] {id}. {desc}"),
                TodoStatus::Removed => {
                    let note = row
                        .item
                        .removed
                        .as_ref()
                        .map_or_else(String::new, Removal::note);
                    format!("{indent}- ~~{id}. {desc}~~ ({note})")
                }
            });
        }
        lines.join("\n")
    }

    /// Rows in the model view (the progress total).
    pub fn total_count(&self) -> usize {
        self.model_rows().len()
    }

    pub fn incomplete_count(&self) -> usize {
        self.model_rows()
            .iter()
            .filter(|row| row.item.is_open())
            .count()
    }

    pub fn completed_count(&self) -> usize {
        self.model_rows()
            .iter()
            .filter(|row| row.item.status() == TodoStatus::Done)
            .count()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: usize, parent: Option<usize>) -> TodoItem {
        TodoItem {
            id,
            desc: format!("item {id}"),
            parent,
            ..TodoItem::default()
        }
    }

    fn shape(rows: &[TodoRow<'_>]) -> Vec<(usize, usize, usize)> {
        rows.iter()
            .map(|row| (row.item.id, row.depth, row.descendants))
            .collect()
    }

    /// 1, 2 { 3, 4 { 5 } }, 6
    fn nested() -> TodoList {
        let mut list = TodoList::new("Nested");
        list.add("one", None).unwrap();
        list.add("two", None).unwrap();
        list.add("three", Some(2)).unwrap();
        list.add("four", Some(2)).unwrap();
        list.add("five", Some(4)).unwrap();
        list.add("six", None).unwrap();
        list
    }

    /// Ids 1..=depth, each under the one before.
    fn chain(depth: usize) -> TodoList {
        let mut list = TodoList::new("Deep");
        let mut parent = None;
        for level in 0..depth {
            parent = Some(list.add(&format!("level {}", level + 1), parent).unwrap());
        }
        list
    }

    fn shipping_list() -> TodoList {
        let mut list = TodoList::new("Ship X");
        list.add("Design", None).unwrap();
        list.add("Implement", None).unwrap();
        list.add("Parser", Some(2)).unwrap();
        list.add("Wire into loop", Some(2)).unwrap();
        list.add("Release", None).unwrap();
        list.add("Old approach", None).unwrap();
        list.add("Prototype", Some(6)).unwrap();
        list.mark_done(1).unwrap();
        list.mark_done(3).unwrap();
        list.remove(6, "switched to the event bus").unwrap();
        list
    }

    #[test]
    fn test_new_and_add() {
        let mut list = TodoList::new("Map Labs");
        assert_eq!(list.add("Discover", None), Ok(1));
        assert_eq!(list.add("Map columns", None), Ok(2));
        assert_eq!(list.todos.len(), 2);
        assert!(list.has_incomplete());
    }

    #[test]
    fn test_mark_done() {
        let mut list = TodoList::new("Test");
        list.add("Task 1", None).unwrap();
        list.add("Task 2", None).unwrap();
        assert_eq!(list.mark_done(1), Ok(()));
        assert_eq!(list.mark_done(99), Err(TodoError::NotFound(99)));
        assert_eq!(list.completed_count(), 1);
        assert_eq!(list.incomplete_count(), 1);
    }

    #[test]
    fn test_empty_list() {
        let list = TodoList::default();
        assert!(!list.has_incomplete());
        assert!(list.is_empty());
    }

    #[test]
    fn test_all_done() {
        let mut list = TodoList::new("Test");
        list.add("Done task", None).unwrap();
        list.mark_done(1).unwrap();
        assert!(!list.has_incomplete());
    }

    #[test]
    fn test_render_for_model() {
        let mut list = TodoList::new("Map Labs");
        list.add("Discover", None).unwrap();
        list.add("Map", None).unwrap();
        list.mark_done(1).unwrap();
        let rendered = list.render_for_model();
        assert!(rendered.contains("Goal: Map Labs"));
        assert!(rendered.contains("Progress: 1/2 completed"));
        assert!(rendered.contains("✓ 1. Discover"));
        assert!(rendered.contains("○ 2. Map"));
    }

    #[test]
    fn render_for_model_of_a_flat_list_is_pinned() {
        let mut list = TodoList::new("Map Labs");
        list.add("Discover", None).unwrap();
        list.add("Map", None).unwrap();
        list.mark_done(1).unwrap();
        assert_eq!(
            list.render_for_model(),
            "Goal: Map Labs\nProgress: 1/2 completed\n  ✓ 1. Discover\n  ○ 2. Map"
        );
    }

    #[test]
    fn test_clear() {
        let mut list = TodoList::new("Some goal");
        list.add("Task 1", None).unwrap();
        list.add("Task 2", None).unwrap();
        list.mark_done(1).unwrap();
        assert!(!list.is_empty());

        list.clear();
        assert!(list.is_empty());
        assert!(list.goal.is_empty());
        assert_eq!(list.todos.len(), 0);
        assert!(!list.has_incomplete());
    }

    #[test]
    fn test_serialization_roundtrip() {
        let mut list = TodoList::new("Roundtrip");
        list.add("Step 1", None).unwrap();
        list.add("Step 2", None).unwrap();
        list.mark_done(1).unwrap();
        let json = serde_json::to_string(&list).unwrap();
        let deserialized: TodoList = serde_json::from_str(&json).unwrap();
        assert_eq!(deserialized.goal, "Roundtrip");
        assert_eq!(deserialized.todos.len(), 2);
        assert!(deserialized.todos[0].done);
        assert!(!deserialized.todos[1].done);
    }

    #[test]
    fn an_item_saved_before_sub_todos_loads_as_a_pending_root() {
        let item: TodoItem =
            serde_json::from_str(r#"{"id":1,"description":"x","done":false}"#).unwrap();

        assert_eq!(item.parent, None);
        assert_eq!(item.removed, None);
        assert_eq!(item.status(), TodoStatus::Pending);
    }

    #[test]
    fn add_puts_a_child_under_its_parent_with_increasing_ids() {
        let mut list = TodoList::new("Goal");
        assert_eq!(list.add("parent", None), Ok(1));
        assert_eq!(list.add("child", Some(1)), Ok(2));
        assert_eq!(list.add("sibling", None), Ok(3));

        assert_eq!(list.todos[1].parent, Some(1));
        assert_eq!(list.todos[2].parent, None);
    }

    #[test]
    fn add_rejects_a_missing_done_or_removed_parent() {
        let mut list = TodoList::new("Goal");
        list.add("done", None).unwrap();
        list.add("removed", None).unwrap();
        list.mark_done(1).unwrap();
        list.remove(2, "not needed").unwrap();
        let before = list.clone();

        assert_eq!(
            list.add("child", Some(9)),
            Err(TodoError::ParentNotFound(9))
        );
        assert_eq!(list.add("child", Some(1)), Err(TodoError::ParentDone(1)));
        assert_eq!(list.add("child", Some(2)), Err(TodoError::ParentRemoved(2)));
        assert_eq!(list, before);
    }

    #[test]
    fn add_allows_five_levels_and_rejects_a_sixth() {
        let mut list = chain(MAX_TODO_DEPTH - 1);

        assert_eq!(list.add("level 5", Some(4)), Ok(5));
        assert_eq!(
            list.add("level 6", Some(5)),
            Err(TodoError::TooDeep { parent: 5 })
        );
        assert_eq!(list.todos.len(), MAX_TODO_DEPTH);
    }

    #[test]
    fn mark_done_waits_for_every_open_descendant() {
        let mut list = nested();
        list.add("seven", Some(3)).unwrap();

        assert_eq!(
            list.mark_done(2),
            Err(TodoError::OpenSubTodos {
                id: 2,
                open: vec![3, 7, 4, 5]
            })
        );
        assert!(!list.todos[1].done);

        list.mark_done(7).unwrap();
        list.mark_done(3).unwrap();
        list.remove(4, "dropped").unwrap();
        assert_eq!(list.mark_done(2), Ok(()));
        assert!(list.todos[1].done);
    }

    #[test]
    fn mark_done_is_ok_on_a_done_item_and_rejects_a_removed_one() {
        let mut list = TodoList::new("Goal");
        list.add("done", None).unwrap();
        list.add("removed", None).unwrap();
        list.mark_done(1).unwrap();
        list.remove(2, "not needed").unwrap();

        assert_eq!(list.mark_done(1), Ok(()));
        assert_eq!(list.mark_done(2), Err(TodoError::Removed(2)));
    }

    #[test]
    fn remove_marks_the_subtree_target_first() {
        let mut list = nested();
        list.mark_done(5).unwrap();

        assert_eq!(list.remove(2, "wrong plan"), Ok(vec![2, 3, 4, 5]));

        let removal = |id: usize| list.todos[id - 1].removed.clone();
        assert_eq!(
            removal(2),
            Some(Removal {
                reason: "wrong plan".into(),
                removed_with: None
            })
        );
        for id in [3, 4, 5] {
            assert_eq!(
                removal(id),
                Some(Removal {
                    reason: "wrong plan".into(),
                    removed_with: Some(2)
                }),
                "{id}"
            );
        }
        for id in [2, 3, 4, 5] {
            assert!(list.todos[id - 1].done, "{id}");
        }
        assert_eq!(removal(1), None);
        assert_eq!(removal(6), None);
    }

    #[test]
    fn remove_keeps_an_earlier_descendant_removal() {
        let mut list = nested();
        list.remove(4, "first reason").unwrap();

        assert_eq!(list.remove(2, "second reason"), Ok(vec![2, 3]));

        let earlier = list.todos[3].removed.as_ref().unwrap();
        assert_eq!(earlier.reason, "first reason");
        assert_eq!(earlier.removed_with, None);
        let swept = list.todos[4].removed.as_ref().unwrap();
        assert_eq!(swept.reason, "first reason");
        assert_eq!(swept.removed_with, Some(4));
    }

    #[test]
    fn remove_rejects_a_done_or_removed_item() {
        let mut list = TodoList::new("Goal");
        list.add("done", None).unwrap();
        list.add("removed", None).unwrap();
        list.mark_done(1).unwrap();
        list.remove(2, "not needed").unwrap();
        let before = list.clone();

        assert_eq!(list.remove(1, "why"), Err(TodoError::Done(1)));
        assert_eq!(list.remove(2, "why"), Err(TodoError::Removed(2)));
        assert_eq!(list.remove(9, "why"), Err(TodoError::NotFound(9)));
        assert_eq!(list, before);
    }

    #[test]
    fn ids_keep_increasing_after_a_removal_and_restart_after_clear() {
        let mut list = TodoList::new("Goal");
        list.add("one", None).unwrap();
        list.add("two", None).unwrap();
        list.remove(2, "gone").unwrap();

        assert_eq!(list.add("three", None), Ok(3));

        list.clear();
        assert_eq!(list.add("again", None), Ok(1));
    }

    #[test]
    fn removed_items_leave_every_count() {
        let mut list = TodoList::new("Goal");
        list.add("done", None).unwrap();
        list.add("open", None).unwrap();
        list.add("done then swept", None).unwrap();
        list.add("child", Some(3)).unwrap();
        list.mark_done(1).unwrap();
        list.mark_done(4).unwrap();
        list.mark_done(3).unwrap();
        list.add("open child", Some(2)).unwrap();
        list.remove(5, "not needed").unwrap();

        assert_eq!(list.completed_count(), 3);
        assert_eq!(list.total_count(), 4);
        assert_eq!(list.incomplete_count(), 1);
        assert!(list.has_incomplete());

        list.remove(2, "last open item").unwrap();
        assert_eq!(list.completed_count(), 3);
        assert_eq!(list.total_count(), 3);
        assert!(!list.has_incomplete());
    }

    #[test]
    fn status_puts_removed_before_done() {
        let pending = item(1, None);
        let done = TodoItem {
            done: true,
            ..item(2, None)
        };
        let removed = TodoItem {
            done: true,
            removed: Some(Removal {
                reason: "why".into(),
                removed_with: None,
            }),
            ..item(3, None)
        };

        assert_eq!(pending.status(), TodoStatus::Pending);
        assert_eq!(done.status(), TodoStatus::Done);
        assert_eq!(removed.status(), TodoStatus::Removed);
    }

    #[test]
    fn model_view_is_empty_when_every_item_is_removed() {
        let mut list = TodoList::new("Goal");
        list.add("one", None).unwrap();
        list.remove(1, "gone").unwrap();

        assert!(list.model_view_is_empty());
        assert!(!list.is_empty());
    }

    #[test]
    fn tree_order_walks_depth_first_with_spans() {
        let mut list = nested();
        list.remove(6, "gone").unwrap();

        assert_eq!(
            shape(&tree_order(&list.todos)),
            vec![
                (1, 0, 0),
                (2, 0, 3),
                (3, 1, 0),
                (4, 1, 1),
                (5, 2, 0),
                (6, 0, 0)
            ]
        );
    }

    #[test]
    fn tree_order_keeps_siblings_in_insertion_order() {
        let items = vec![
            item(1, None),
            item(2, Some(1)),
            item(3, None),
            item(4, Some(1)),
        ];

        assert_eq!(
            shape(&tree_order(&items)),
            vec![(1, 0, 2), (2, 1, 0), (4, 1, 0), (3, 0, 0)]
        );
    }

    #[test]
    fn tree_order_puts_a_missing_or_later_parent_at_the_top() {
        let items = vec![item(1, Some(9)), item(2, Some(3)), item(3, None)];

        assert_eq!(
            shape(&tree_order(&items)),
            vec![(1, 0, 0), (2, 0, 0), (3, 0, 0)]
        );
    }

    #[test]
    fn tree_order_terminates_on_a_parent_cycle() {
        let items = vec![item(1, Some(2)), item(2, Some(1)), item(3, Some(3))];

        assert_eq!(
            shape(&tree_order(&items)),
            vec![(1, 0, 1), (2, 1, 0), (3, 0, 0)]
        );
    }

    #[test]
    fn drop_descendants_keeps_the_match_and_drops_what_is_under_it() {
        let list = nested();
        let hides = |ids: &'static [usize]| move |item: &TodoItem| ids.contains(&item.id);

        assert_eq!(
            shape(&drop_descendants(tree_order(&list.todos), hides(&[2]))),
            vec![(1, 0, 0), (2, 0, 3), (6, 0, 0)]
        );
        assert_eq!(
            shape(&drop_descendants(tree_order(&list.todos), hides(&[3, 4]))),
            vec![(1, 0, 0), (2, 0, 3), (3, 1, 0), (4, 1, 1), (6, 0, 0)]
        );
        assert_eq!(
            shape(&drop_descendants(tree_order(&list.todos), hides(&[2, 4]))),
            vec![(1, 0, 0), (2, 0, 3), (6, 0, 0)]
        );
    }

    #[test]
    fn model_rows_drop_a_removed_row_and_its_subtree() {
        let mut list = nested();
        list.remove(4, "gone").unwrap();

        assert_eq!(
            shape(&list.model_rows()),
            vec![(1, 0, 0), (2, 0, 3), (3, 1, 0), (6, 0, 0)]
        );
    }

    #[test]
    fn render_markdown_shows_removed_rows_with_their_reason() {
        assert_eq!(
            shipping_list().render_markdown(),
            "**Goal:** Ship X\n\
             \n\
             Progress: 2/5 completed\n\
             \n\
             - [x] 1. Design\n\
             - [ ] 2. Implement\n  \
             - [x] 3. Parser\n  \
             - [ ] 4. Wire into loop\n\
             - [ ] 5. Release\n\
             - ~~6. Old approach~~ (removed: switched to the event bus)\n  \
             - ~~7. Prototype~~ (removed with todo 6)"
        );
    }

    #[test]
    fn render_markdown_omits_a_blank_goal_and_keeps_removed_only_lists() {
        let mut list = TodoList::default();
        list.add("one", None).unwrap();
        list.remove(1, "gone").unwrap();

        assert_eq!(
            list.render_markdown(),
            "Progress: 0/0 completed\n\n- ~~1. one~~ (removed: gone)"
        );
    }

    #[test]
    fn render_for_model_indents_sub_todos_and_hides_removed_ones() {
        assert_eq!(
            shipping_list().render_for_model(),
            "Goal: Ship X\n\
             Progress: 2/5 completed\n  \
             ✓ 1. Design\n  \
             ○ 2. Implement\n    \
             ✓ 3. Parser\n    \
             ○ 4. Wire into loop\n  \
             ○ 5. Release"
        );
    }

    #[test]
    fn todo_error_is_a_std_error() {
        fn _e(_: &dyn std::error::Error) {}
        _e(&TodoError::NotFound(1));
    }

    #[test]
    fn todo_error_messages() {
        let cases = [
            (TodoError::NotFound(3), "Todo 3 not found"),
            (TodoError::ParentNotFound(3), "Parent todo 3 not found"),
            (
                TodoError::ParentDone(3),
                "Todo 3 is done; add sub-todos only under an open todo",
            ),
            (
                TodoError::ParentRemoved(3),
                "Todo 3 was removed; add sub-todos only under an open todo",
            ),
            (
                TodoError::TooDeep { parent: 3 },
                "Todo 3 is at the deepest level; todos nest at most 5 levels",
            ),
            (
                TodoError::OpenSubTodos {
                    id: 3,
                    open: vec![4, 6],
                },
                "Todo 3 has open sub-todos: 4, 6. Finish them with todo__done or remove them \
                 with todo__remove first.",
            ),
            (TodoError::Done(3), "Todo 3 is done and cannot be removed"),
            (TodoError::Removed(3), "Todo 3 was removed"),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text);
        }
    }
}
