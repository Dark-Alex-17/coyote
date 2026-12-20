//! The todo list plus the auto-continue state it drives: whether the model
//! paused for the user, and how many automatic continues this turn has used.
//! One per RequestContext. The session saves the list and the pause, not the
//! count.

use super::todo::{TodoError, TodoList};

/// What the context's config says about auto-continue, resolved once.
pub struct ContinuePolicy {
    /// Function calling is supported and auto_continue is enabled.
    pub enabled: bool,
    pub max: usize,
    /// The configured continuation prompt, or DEFAULT_CONTINUATION_PROMPT.
    pub prompt: String,
}

/// The next automatic continue: the text to send and the counts to report
/// (the maximum is `policy.max`, already in the caller's scope).
pub struct Continuation {
    pub text: String,
    /// After the increment.
    pub count: usize,
    /// Incomplete todos.
    pub remaining: usize,
}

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

    #[cfg(test)]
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

    pub fn add(&mut self, task: &str, parent: Option<usize>) -> Result<usize, TodoError> {
        let id = self.list.add(task, parent)?;
        self.list_rev += 1;
        Ok(id)
    }

    pub fn mark_done(&mut self, id: usize) -> Result<(), TodoError> {
        self.list.mark_done(id)?;
        self.list_rev += 1;
        Ok(())
    }

    /// Returns the removed ids, `id` first.
    #[allow(dead_code)] // TASK-1184 adds the todo__remove caller
    pub fn remove(&mut self, id: usize, reason: &str) -> Result<Vec<usize>, TodoError> {
        let removed = self.list.remove(id, reason)?;
        self.list_rev += 1;
        Ok(removed)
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

    /// A message the user sent: the count starts over and a pause ends.
    pub fn user_turn(&mut self) {
        self.continues = 0;
        self.resume();
    }

    pub fn would_continue(&self, policy: &ContinuePolicy) -> bool {
        policy.enabled
            && self.continues < policy.max
            && self.list.has_incomplete()
            && self.paused.is_none()
    }

    /// Re-checks would_continue; on Some, the count has gone up by one.
    pub fn next_continuation(&mut self, policy: &ContinuePolicy) -> Option<Continuation> {
        if !self.would_continue(policy) {
            return None;
        }
        self.continues += 1;
        Some(Continuation {
            text: format!("{}\n\n{}", policy.prompt, self.list.render_for_model()),
            count: self.continues,
            remaining: self.list.incomplete_count(),
        })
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
        state.add("Write code", None).unwrap();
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
        saved_list.add("Saved task", None).unwrap();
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
    fn user_turn_zeroes_the_count_and_clears_the_pause() {
        let mut state = populated();
        let before = state.list().clone();

        state.user_turn();

        assert_eq!(*state.list(), before);
        assert_eq!(state.paused(), None);
        assert_eq!(state.continues(), 0);
    }

    #[test]
    fn next_continuation_fires_only_when_the_policy_and_state_allow_it() {
        fn policy(enabled: bool) -> ContinuePolicy {
            ContinuePolicy {
                enabled,
                max: 3,
                prompt: "Keep going".to_string(),
            }
        }
        fn active() -> TodoState {
            let mut state = populated();
            state.resume();
            state.set_continues(1);
            state
        }
        type Setup = fn() -> TodoState;
        let cases: &[(&str, bool, Setup, bool)] = &[
            ("function calling off", false, active, false),
            ("auto_continue disabled", false, active, false),
            (
                "at max",
                true,
                || {
                    let mut state = active();
                    state.set_continues(3);
                    state
                },
                false,
            ),
            (
                "no incomplete items",
                true,
                || {
                    let mut state = active();
                    state.mark_done(1).unwrap();
                    state
                },
                false,
            ),
            (
                "paused",
                true,
                || {
                    let mut state = active();
                    state.pause("why");
                    state
                },
                false,
            ),
            ("continues", true, active, true),
        ];
        for (name, enabled, setup, fires) in cases {
            let policy = policy(*enabled);
            let mut state = setup();
            let before = state.continues();
            let would = state.would_continue(&policy);

            let next = state.next_continuation(&policy);

            assert_eq!(would, *fires, "{name}");
            match next {
                None => {
                    assert!(!fires, "{name}");
                    assert_eq!(state.continues(), before, "{name}");
                }
                Some(next) => {
                    assert!(fires, "{name}");
                    assert_eq!(next.count, before + 1, "{name}");
                    assert_eq!(state.continues(), before + 1, "{name}");
                    assert_eq!(next.remaining, state.list().incomplete_count(), "{name}");
                    assert_eq!(
                        next.text,
                        format!("Keep going\n\n{}", state.list().render_for_model()),
                        "{name}"
                    );
                }
            }
        }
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
                    t.add("task", None).unwrap();
                },
                true,
            ),
            (
                "add under a missing parent",
                |t| assert!(t.add("task", Some(99)).is_err()),
                false,
            ),
            ("mark_done", |t| t.mark_done(1).unwrap(), true),
            (
                "mark_done missing",
                |t| assert!(t.mark_done(99).is_err()),
                false,
            ),
            (
                "remove",
                |t| assert_eq!(t.remove(1, "why"), Ok(vec![1])),
                true,
            ),
            (
                "remove missing",
                |t| assert!(t.remove(99, "why").is_err()),
                false,
            ),
            ("pause", |t| t.pause("why"), false),
            ("resume", TodoState::resume, false),
            ("end_turn", TodoState::end_turn, false),
            ("user_turn", TodoState::user_turn, false),
            (
                "next_continuation",
                |t| {
                    t.resume();
                    let policy = ContinuePolicy {
                        enabled: true,
                        max: 5,
                        prompt: "go".to_string(),
                    };
                    assert!(t.next_continuation(&policy).is_some());
                },
                false,
            ),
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
