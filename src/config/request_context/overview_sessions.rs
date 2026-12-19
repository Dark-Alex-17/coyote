//! What the sessions pop-up lists, read from the context.

use super::RequestContext;
use crate::config::agent::list_agents;
use crate::config::session::{SessionScope, list_session_names, session_scope_dirs};
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

/// A saved session file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionEntry {
    /// As `.session` takes it: a nested file is `dir/name`.
    pub(crate) name: String,
    pub(crate) scope: SessionScope,
    /// The agent whose session directory holds the file.
    pub(crate) agent: Option<String>,
    /// When the file last changed; the epoch when that can't be read.
    pub(crate) modified: SystemTime,
    pub(crate) path: PathBuf,
    /// Whether it is the file of the session this context is in.
    pub(crate) attached: bool,
}

impl RequestContext {
    /// Every session file, plain sessions first and then each agent's,
    /// workspace before global within each. A global file with a
    /// workspace twin of the same name is listed too, unlike
    /// `list_sessions`, so it can still be deleted.
    pub(crate) fn session_entries(&self) -> Vec<SessionEntry> {
        let attached = self
            .attached_session_file()
            .and_then(|path| fs::canonicalize(path).ok());
        let agents = list_agents();
        let owners = std::iter::once(None).chain(agents.iter().map(|agent| Some(agent.as_str())));
        let mut entries = Vec::new();
        for agent in owners {
            let (workspace, global) = session_scope_dirs(agent);
            for (dir, scope) in [
                (workspace, SessionScope::Workspace),
                (global, SessionScope::Global),
            ] {
                for name in list_session_names(&dir) {
                    let path = dir.join(format!("{name}.yaml"));
                    let modified = fs::metadata(&path)
                        .and_then(|metadata| metadata.modified())
                        .unwrap_or(UNIX_EPOCH);
                    let is_attached = attached.is_some()
                        && fs::canonicalize(&path).ok().as_ref() == attached.as_ref();
                    entries.push(SessionEntry {
                        name,
                        scope,
                        agent: agent.map(str::to_string),
                        modified,
                        path,
                        attached: is_attached,
                    });
                }
            }
        }
        entries
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, Session, WorkingMode, paths};
    use crate::testing::TestConfigDirGuard;
    use serial_test::serial;
    use std::path::Path;
    use std::sync::Arc;

    fn write(path: &Path) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "messages: []\n").unwrap();
    }

    fn context() -> RequestContext {
        RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Repl)
    }

    fn listed(entries: &[SessionEntry]) -> Vec<(&str, SessionScope, Option<&str>)> {
        entries
            .iter()
            .map(|entry| (entry.name.as_str(), entry.scope, entry.agent.as_deref()))
            .collect()
    }

    #[test]
    #[serial]
    fn every_file_in_both_scopes_and_every_agents_dirs_is_an_entry() {
        let _guard = TestConfigDirGuard::new("session-entries");
        let (workspace, global) = session_scope_dirs(None);
        write(&workspace.join("parser-fix.yaml"));
        write(&workspace.join("shared.yaml"));
        write(&global.join("shared.yaml"));
        write(&global.join("oncall").join("incident-1.yaml"));
        write(&paths::agent_sessions_dir("writer").join("launch-blog.yaml"));

        let entries = context().session_entries();

        assert_eq!(
            listed(&entries),
            [
                ("parser-fix", SessionScope::Workspace, None),
                ("shared", SessionScope::Workspace, None),
                ("oncall/incident-1", SessionScope::Global, None),
                ("shared", SessionScope::Global, None),
                ("launch-blog", SessionScope::Global, Some("writer")),
            ]
        );
        assert_eq!(
            entries[2].path,
            global.join("oncall").join("incident-1.yaml")
        );
        assert!(entries.iter().all(|entry| entry.modified > UNIX_EPOCH));
        assert!(entries.iter().all(|entry| !entry.attached));
    }

    #[test]
    #[serial]
    fn the_file_of_the_session_in_use_is_marked_attached() {
        let _guard = TestConfigDirGuard::new("session-entries-attached");
        let (_, global) = session_scope_dirs(None);
        write(&global.join("parser-fix.yaml"));
        write(&global.join("other.yaml"));
        let mut ctx = context();
        let app = Arc::clone(&ctx.app.config);
        let mut session = Session::new_from_ctx(&ctx, &app, "parser-fix").unwrap();
        session.set_scope(SessionScope::Global);
        ctx.session = Some(session);

        let attached: Vec<String> = ctx
            .session_entries()
            .into_iter()
            .filter(|entry| entry.attached)
            .map(|entry| entry.name)
            .collect();

        assert_eq!(attached, ["parser-fix"]);
    }
}
