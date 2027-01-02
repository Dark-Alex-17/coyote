//! What the roles pop-up lists, read from the context.

use super::RequestContext;
use crate::config::{Role, paths};
use std::fs::read_to_string;

impl RequestContext {
    /// The roles `.role` offers: the role files in the roles dir by name,
    /// each `None` when its file does not read, then the built-in roles no
    /// file shadows. Each is as written, its model left unresolved, so a
    /// model no client serves still shows.
    pub(crate) fn roles_overview(&self) -> (Vec<(String, Option<Role>)>, Vec<Role>) {
        let yours = paths::list_roles(false);
        let user_roles = yours
            .iter()
            .map(|name| {
                let role = read_to_string(paths::role_file(name))
                    .ok()
                    .map(|content| Role::new(name, &content));
                (name.clone(), role)
            })
            .collect();
        let mut builtin_names = Role::list_builtin_role_names();
        builtin_names.retain(|name| !yours.contains(name));
        builtin_names.sort_unstable();
        let builtin = builtin_names
            .iter()
            .filter_map(|name| Role::builtin(name).ok())
            .collect();
        (user_roles, builtin)
    }

    /// The role in use: the session's when a session is open, else the
    /// context's. A temporary role has no name and counts as none.
    pub(crate) fn active_role_name(&self) -> Option<String> {
        let name = match &self.session {
            Some(session) => session.role_name(),
            None => self.role.as_ref().map(|role| role.name()),
        };
        name.filter(|name| !name.is_empty()).map(str::to_string)
    }

    pub(crate) fn session_name(&self) -> Option<String> {
        self.session
            .as_ref()
            .map(|session| session.name().to_string())
    }

    pub(crate) fn agent_name(&self) -> Option<String> {
        self.agent.as_ref().map(|agent| agent.name().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WorkingMode};
    use std::sync::Arc;

    #[test]
    fn the_active_role_is_the_named_one_in_use() {
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl);
        assert_eq!(ctx.active_role_name(), None);
        ctx.role = Some(Role::new("reviewer", "p"));
        assert_eq!(ctx.active_role_name().as_deref(), Some("reviewer"));
        ctx.role = Some(Role::new("", "p"));
        assert_eq!(ctx.active_role_name(), None);
    }
}
