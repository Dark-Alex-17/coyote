//! The todo list plus the auto-continue state it drives: whether the model
//! paused for the user, and how many automatic continues this turn has used.
//! One per RequestContext. The session saves the list and the pause, not the
//! count.

use super::todo::TodoList;

#[derive(Debug, Clone, Default)]
pub struct TodoState {
    list: TodoList,
    paused: Option<String>,
    continues: usize,
    /// Moves on every list change; never serialized or compared across states.
    list_rev: u64,
}

impl TodoState {
    pub fn from_saved(list: TodoList, paused: Option<String>) -> Self {
        Self {
            list,
            paused,
            ..Self::default()
        }
    }

    pub fn list(&self) -> &TodoList {
        &self.list
    }

    pub fn paused(&self) -> Option<&str> {
        self.paused.as_deref()
    }

    pub fn continues(&self) -> usize {
        self.continues
    }

    /// What Session::new_from_ctx keeps the session dirty for.
    pub fn has_saved_state(&self) -> bool {
        !self.list.is_default() || self.paused.is_some()
    }

    /// A branch fork: same list and pause, count back to 0.
    pub fn for_branch(&self) -> Self {
        Self {
            list: self.list.clone(),
            paused: self.paused.clone(),
            continues: 0,
            list_rev: self.list_rev,
        }
    }

    /// Returns the dropped list.
    pub fn init(&mut self, goal: &str) -> TodoList {
        self.paused = None;
        self.list_rev += 1;
        std::mem::replace(&mut self.list, TodoList::new(goal))
    }

    pub fn add(&mut self, task: &str) -> usize {
        self.list_rev += 1;
        self.list.add(task)
    }

    pub fn mark_done(&mut self, id: usize) -> bool {
        let marked = self.list.mark_done(id);
        if marked {
            self.list_rev += 1;
        }
        marked
    }

    /// Returns the dropped list.
    pub fn clear(&mut self) -> TodoList {
        self.paused = None;
        self.continues = 0;
        self.list_rev += 1;
        let dropped = self.list.clone();
        self.list.clear();
        dropped
    }

    /// Replaces the whole state with `saved`, count 0. `list_rev` still moves
    /// forward from this state's value, so observers see a change.
    pub fn adopt(&mut self, saved: TodoState) {
        let list_rev = self.list_rev + 1;
        *self = Self {
            continues: 0,
            list_rev,
            ..saved
        };
    }

    pub fn reset(&mut self) {
        self.adopt(Self::default());
    }

    pub fn pause(&mut self, reason: &str) {
        self.paused = Some(reason.to_string());
    }

    pub fn resume(&mut self) {
        self.paused = None;
    }

    pub fn end_turn(&mut self) {
        self.continues = 0;
    }

    pub(crate) fn note_continue(&mut self) {
        self.continues += 1;
    }

    pub(crate) fn list_rev(&self) -> u64 {
        self.list_rev
    }

    #[cfg(test)]
    pub fn set_continues(&mut self, n: usize) {
        self.continues = n;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn populated() -> TodoState {
        let mut state = TodoState::default();
        state.init("Ship feature");
        state.add("Write code");
        state.pause("Which database?");
        state.set_continues(2);
        state
    }

    #[test]
    fn init_clears_the_pause_and_returns_the_dropped_list() {
        let mut state = populated();
        let before = state.list().clone();

        let dropped = state.init("New goal");

        assert_eq!(dropped, before);
        assert_eq!(*state.list(), TodoList::new("New goal"));
        assert_eq!(state.paused(), None);
        assert_eq!(state.continues(), 2);
    }

    #[test]
    fn clear_clears_pause_and_count_and_returns_the_dropped_list() {
        let mut state = populated();
        let before = state.list().clone();

        let dropped = state.clear();

        assert_eq!(dropped, before);
        assert!(state.list().is_default());
        assert_eq!(state.paused(), None);
        assert_eq!(state.continues(), 0);
    }

    #[test]
    fn for_branch_zeroes_the_count_and_keeps_list_and_pause() {
        let state = populated();

        let branch = state.for_branch();

        assert_eq!(branch.list(), state.list());
        assert_eq!(branch.paused(), Some("Which database?"));
        assert_eq!(branch.continues(), 0);
    }

    #[test]
    fn adopt_replaces_list_and_pause_and_zeroes_the_count() {
        let mut state = populated();
        let mut saved_list = TodoList::new("Saved goal");
        saved_list.add("Saved task");
        let mut saved = TodoState::from_saved(saved_list.clone(), Some("Saved question".into()));
        saved.set_continues(5);

        state.adopt(saved);

        assert_eq!(*state.list(), saved_list);
        assert_eq!(state.paused(), Some("Saved question"));
        assert_eq!(state.continues(), 0);
    }

    #[test]
    fn reset_empties_everything() {
        let mut state = populated();

        state.reset();

        assert!(state.list().is_default());
        assert_eq!(state.paused(), None);
        assert_eq!(state.continues(), 0);
        assert!(!state.has_saved_state());
    }

    #[test]
    fn end_turn_zeroes_only_the_count() {
        let mut state = populated();
        let before = state.list().clone();

        state.end_turn();

        assert_eq!(*state.list(), before);
        assert_eq!(state.paused(), Some("Which database?"));
        assert_eq!(state.continues(), 0);
    }

    #[test]
    fn list_rev_moves_only_on_list_changes() {
        type Command = fn(&mut TodoState);
        let cases: &[(&str, Command, bool)] = &[
            (
                "init",
                |t| {
                    t.init("goal");
                },
                true,
            ),
            (
                "clear",
                |t| {
                    t.clear();
                },
                true,
            ),
            ("adopt", |t| t.adopt(TodoState::default()), true),
            ("reset", TodoState::reset, true),
            (
                "add",
                |t| {
                    t.add("task");
                },
                true,
            ),
            ("mark_done", |t| assert!(t.mark_done(1)), true),
            ("mark_done missing", |t| assert!(!t.mark_done(99)), false),
            ("pause", |t| t.pause("why"), false),
            ("resume", TodoState::resume, false),
            ("end_turn", TodoState::end_turn, false),
            ("note_continue", TodoState::note_continue, false),
            ("set_continues", |t| t.set_continues(3), false),
        ];
        for (name, command, moves) in cases {
            let mut state = populated();
            let before = state.list_rev();
            command(&mut state);
            assert_eq!(state.list_rev() != before, *moves, "{name}");
        }
    }

    #[test]
    fn adopt_keeps_list_rev_moving_forward() {
        let mut state = populated();
        let saved = populated();
        let before = state.list_rev();

        state.adopt(saved);

        assert!(state.list_rev() > before);
    }
}
