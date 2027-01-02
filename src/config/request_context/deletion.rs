use super::RequestContext;
use crate::config::session::{SessionScope, list_session_names};
use crate::config::tool_scope::sanitize_display_text;
use crate::config::{SESSIONS_DIR_NAME, child_sessions, paths};
use crate::hooks::{self, HookEvent, SessionDeletedHooks};
use crate::prompt::PromptAction;
use anyhow::{Context, Result, bail};
use log::warn;
use std::collections::HashSet;
use std::fs::{read_dir, remove_dir_all, remove_file};
use std::path::{Path, PathBuf};

impl RequestContext {
    pub fn delete(&self, kind: &str) -> Result<()> {
        if kind == "session" {
            return self.delete_sessions();
        }
        let (dir, file_ext) = Self::deletable_dir(kind)?;
        let names = Self::deletable_names(&dir, file_ext);
        let names = if kind == "agent-data" {
            let candidates = self.agent_data_delete_candidates(&dir, names);
            if candidates.offered.is_empty()
                && let Some(name) = candidates.in_use.first()
            {
                bail!("{}", self.agent_data_in_use_message(name));
            }
            candidates.offered
        } else {
            names
        };

        if names.is_empty() {
            bail!("No {kind} to delete")
        }

        let select_names = loop {
            let picked = self
                .prompt(self.prompt_request(
                    PromptAction::Checkbox,
                    format!("Select {kind} to delete:"),
                    names.clone(),
                    None,
                ))?
                .into_checked()?;
            if picked.is_empty() {
                eprintln!("At least one item must be selected");
                continue;
            }
            break picked;
        };
        if let Some(name) = select_names.iter().find(|name| !names.contains(name)) {
            bail!("Unknown {kind} '{name}'");
        }

        if kind == "agent-data" {
            self.delete_agent_data_selection(&dir, &select_names)?;
        } else {
            for name in select_names {
                Self::delete_one(kind, &name)?;
            }
        }
        println!("✓ Successfully deleted {kind}.");
        Ok(())
    }

    /// Removes the one `kind` named `name` that `.delete <kind>` would
    /// offer. Agent data is refused, because what of it is in use depends
    /// on the context. Takes no context, so a pop-up job can run it while a
    /// turn holds the context.
    pub(crate) fn delete_one(kind: &str, name: &str) -> Result<()> {
        if kind == "agent-data" {
            bail!("Unknown kind '{kind}'");
        }
        let (dir, file_ext) = Self::deletable_dir(kind)?;
        if !Self::deletable_names(&dir, file_ext)
            .iter()
            .any(|offered| offered == name)
        {
            bail!("Unknown {kind} '{name}'");
        }
        match file_ext {
            Some(ext) => {
                let path = dir.join(format!("{name}{ext}"));
                // Sidecars FIRST. If this fails, the .yaml is still on disk, the
                // RAG is still listed, and the user can retry. Unlinking the .yaml
                // first would make the deletion unretryable while leaving an
                // orphaned kit that whitelists a host once a sandbox picks it up.
                if kind == "rag" {
                    paths::remove_rag_sidecars(&dir, name)?;
                }
                remove_file(&path)
                    .with_context(|| format!("Failed to delete {kind} at '{}'", path.display()))?;
            }
            None => {
                let path = dir.join(name);
                remove_dir_all(&path)
                    .with_context(|| format!("Failed to delete {kind} at '{}'", path.display()))?;
            }
        }
        Ok(())
    }

    /// The dir `.delete <kind>` lists, and the extension of its files; a
    /// kind kept as one dir per item has none.
    fn deletable_dir(kind: &str) -> Result<(PathBuf, Option<&'static str>)> {
        Ok(match kind {
            "role" => (paths::roles_dir(), Some(".md")),
            "rag" => (paths::rags_dir(), Some(".yaml")),
            "macro" => (paths::macros_dir(), Some(".yaml")),
            "skill" => (paths::skills_dir(), None),
            "agent-data" => (paths::agents_data_dir(), None),
            _ => bail!("Unknown kind '{kind}'"),
        })
    }

    fn deletable_names(dir: &Path, file_ext: Option<&str>) -> Vec<String> {
        let Ok(rd) = read_dir(dir) else {
            return vec![];
        };
        let mut names = vec![];
        for entry in rd.flatten() {
            let name = entry.file_name();
            match file_ext {
                Some(file_ext) => {
                    if let Some(name) = name.to_string_lossy().strip_suffix(file_ext) {
                        names.push(name.to_string());
                    }
                }
                None => {
                    if entry.path().is_dir() {
                        names.push(name.to_string_lossy().to_string());
                    }
                }
            }
        }
        names.sort_unstable();
        names
    }

    pub(super) fn attached_session_file(&self) -> Option<PathBuf> {
        self.session
            .as_ref()
            .map(|session| self.session_file_for(session.name(), session.scope()))
    }

    /// Splits the agent data directories under `dir` into the ones that may
    /// be offered for deletion and the one holding the attached session's
    /// file.
    pub(super) fn agent_data_delete_candidates(
        &self,
        dir: &Path,
        names: Vec<String>,
    ) -> AgentDataDeleteCandidates {
        let Some(attached) = self.attached_session_file() else {
            return AgentDataDeleteCandidates {
                offered: names,
                in_use: vec![],
            };
        };
        let (offered, in_use) = names
            .into_iter()
            .partition(|name| !file_is_under(&attached, &dir.join(name)));
        AgentDataDeleteCandidates { offered, in_use }
    }

    pub(super) fn agent_data_in_use_message(&self, name: &str) -> String {
        format!(
            "Cannot delete the agent-data of '{}' while its session is in use; run '{}' first",
            sanitize_display_text(name),
            self.render_hints(".exit session")
        )
    }

    /// Deletes the selected agent data directories. The batch is refused
    /// whole when one of them holds the attached session's file: deleting
    /// that would settle the child session root this process still writes
    /// under, and the next flush would re-create the file anyway. Every
    /// session file unlinked is announced, including those removed before a
    /// later failure stopped the batch.
    pub(super) fn delete_agent_data_selection(&self, dir: &Path, names: &[String]) -> Result<()> {
        if let Some(attached) = self.attached_session_file() {
            for name in names {
                if file_is_under(&attached, &dir.join(name)) {
                    bail!("{}", self.agent_data_in_use_message(name));
                }
            }
        }
        let mut unlinked = Vec::new();
        let result = names
            .iter()
            .try_for_each(|name| Self::delete_agent_data_dir(&dir.join(name), &mut unlinked));
        for path in &unlinked {
            let mut extras = hooks::role_extras(self);
            extras.push(("COYOTE_SESSION_PATH", path.display().to_string()));
            hooks::fire(HookEvent::SessionDeleted, self, &extras, None);
        }
        result
    }

    /// Removes an agent's data directory, first unlinking every session file
    /// it holds one by one so each one's child session root forgets it (and
    /// goes when that was its last parent). A bare `remove_dir_all` would
    /// leave those roots pointing at files that no longer exist. Each session
    /// file unlinked is pushed onto `unlinked`, even when an error follows.
    pub(super) fn delete_agent_data_dir(path: &Path, unlinked: &mut Vec<PathBuf>) -> Result<()> {
        let dir_is_symlink = std::fs::symlink_metadata(path)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false);
        if dir_is_symlink {
            bail!(
                "Refusing to delete agent-data at '{}': it is a symlink",
                path.display()
            );
        }
        let sessions = path.join(SESSIONS_DIR_NAME);
        // `read_dir` would follow a symlinked `sessions/`; `remove_dir_all`
        // below takes the link itself without following it.
        let is_symlink = std::fs::symlink_metadata(&sessions)
            .map(|metadata| metadata.file_type().is_symlink())
            .unwrap_or(false);
        if is_symlink {
            warn!(
                "Not following symlink {} while deleting agent-data",
                sessions.display()
            );
        } else {
            Self::unlink_session_yamls_under(&sessions, unlinked)?;
        }
        remove_dir_all(path)
            .with_context(|| format!("Failed to delete agent-data at '{}'", path.display()))
    }

    /// Routes every session file below `dir`, however deep, through
    /// `unlink_parent_yaml`. Symlinks are never followed: their targets'
    /// session files and uid roots belong to whoever owns the target. Each
    /// file unlinked is pushed onto `unlinked`.
    fn unlink_session_yamls_under(dir: &Path, unlinked: &mut Vec<PathBuf>) -> Result<()> {
        let entries = match read_dir(dir) {
            Ok(entries) => entries,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                return Ok(());
            }
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to read '{}'", dir.display()));
            }
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("Failed to read '{}'", dir.display()))?;
            let file = entry.path();
            let file_type = entry
                .file_type()
                .with_context(|| format!("Failed to read '{}'", file.display()))?;
            if file_type.is_symlink() {
                warn!(
                    "Not following symlink {} while deleting agent-data",
                    file.display()
                );
            } else if file_type.is_dir() {
                Self::unlink_session_yamls_under(&file, unlinked)?;
            } else if file_type.is_file()
                && file
                    .extension()
                    .is_some_and(|extension| extension == "yaml")
            {
                child_sessions::unlink_parent_yaml(&file).with_context(|| {
                    format!("Failed to delete session file '{}'", file.display())
                })?;
                unlinked.push(file);
            }
        }
        Ok(())
    }

    pub(super) fn delete_sessions(&self) -> Result<()> {
        let entries = self.session_delete_candidates();
        if entries.is_empty() {
            // Every session on disk being the attached one is a refusal
            // the user can act on, not an empty list.
            if let Some(session) = self.session.as_ref()
                && !self.session_delete_entries().is_empty()
            {
                bail!(
                    "{}",
                    self.session_in_use_message(session.name(), session.scope())
                );
            }
            bail!("No session to delete")
        }
        let labels: Vec<String> = entries
            .iter()
            .map(|(name, scope)| session_delete_label(name, *scope))
            .collect();

        let selected = loop {
            let picked = self
                .prompt(self.prompt_request(
                    PromptAction::Checkbox,
                    "Select session to delete:",
                    labels.clone(),
                    None,
                ))?
                .into_checked()?;
            if picked.is_empty() {
                eprintln!("At least one item must be selected");
                continue;
            }
            break picked;
        };

        for label in selected {
            let Some(index) = labels.iter().position(|candidate| *candidate == label) else {
                bail!("Unknown session '{label}'");
            };
            let (name, scope) = &entries[index];
            self.delete_session_at(name, *scope)?;
        }
        println!("✓ Successfully deleted session.");
        Ok(())
    }

    /// Every session in both scopes, workspace first and NOT deduped: a
    /// shadowed global twin must stay deletable.
    pub(super) fn session_delete_entries(&self) -> Vec<(String, SessionScope)> {
        [SessionScope::Workspace, SessionScope::Global]
            .into_iter()
            .flat_map(|scope| {
                list_session_names(&self.sessions_dir_for(scope))
                    .into_iter()
                    .map(move |name| (name, scope))
            })
            .collect()
    }

    /// The sessions `.delete session` offers: every entry except the attached
    /// session, whose deletion is refused and would otherwise stop a
    /// multi-select half way through.
    pub(super) fn session_delete_candidates(&self) -> Vec<(String, SessionScope)> {
        self.session_delete_entries()
            .into_iter()
            .filter(|(name, scope)| !self.is_attached_session(name, *scope))
            .collect()
    }

    /// Display rows for `.list sessions`: every file in both scopes, workspace
    /// first, with a global twin flagged as shadowed. Names are sanitized for
    /// terminal output.
    pub(super) fn session_list_rows(&self) -> Vec<(String, SessionScope, bool)> {
        let entries = self.session_delete_entries();
        let workspace_names: HashSet<&str> = entries
            .iter()
            .filter(|(_, scope)| *scope == SessionScope::Workspace)
            .map(|(name, _)| name.as_str())
            .collect();
        entries
            .iter()
            .map(|(name, scope)| {
                let shadowed =
                    *scope == SessionScope::Global && workspace_names.contains(name.as_str());
                (sanitize_display_text(name), *scope, shadowed)
            })
            .collect()
    }

    /// Whether `name` in `scope` is the session this context has attached.
    /// Decided on canonical paths when both files resolve, so a candidate
    /// reaching the attached file through a symlinked sessions directory
    /// is recognised; an unsaved session has no file yet and falls back to
    /// the name and scope.
    pub(super) fn is_attached_session(&self, name: &str, scope: SessionScope) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        let candidate = std::fs::canonicalize(self.session_file_for(name, scope));
        let attached = self
            .attached_session_file()
            .and_then(|path| std::fs::canonicalize(path).ok());
        match (candidate, attached) {
            (Ok(candidate), Some(attached)) => candidate == attached,
            _ => session.name() == name && session.scope() == scope,
        }
    }

    /// Deleting the attached session's own file would also settle the
    /// child session root this process still writes under; the next flush
    /// would re-create the file anyway, so the delete is refused instead.
    fn session_in_use_message(&self, name: &str, scope: SessionScope) -> String {
        format!(
            "Cannot delete the {scope} session '{}' while it is in use; run '{}' first",
            sanitize_display_text(name),
            self.render_hints(".exit session")
        )
    }

    pub(super) fn delete_session_at(&self, name: &str, scope: SessionScope) -> Result<()> {
        if self.is_attached_session(name, scope) {
            bail!("{}", self.session_in_use_message(name, scope));
        }
        let path = self.session_file_for(name, scope);
        let deleted =
            Self::delete_session_file(&path, name, scope, &SessionDeletedHooks::resolve(self))?;
        println!("{deleted}");
        Ok(())
    }

    /// Removes a session file and the child sessions only it kept, fires
    /// `session.deleted`, and returns the line that reports it. Takes no
    /// context so a pop-up job can run it while a turn holds the context.
    pub(crate) fn delete_session_file(
        path: &Path,
        name: &str,
        scope: SessionScope,
        hooks: &SessionDeletedHooks,
    ) -> Result<String> {
        let shown = sanitize_display_text(name);
        child_sessions::unlink_parent_yaml(path).with_context(|| {
            format!(
                "Failed to delete {scope} session '{shown}' at '{}'",
                path.display()
            )
        })?;
        hooks.fire(path);
        Ok(format!("Deleted {scope} session '{shown}'"))
    }
}

/// Whether `file` lies under `dir`: by canonical path when both exist, so
/// a symlinked component cannot hide the containment, lexically otherwise.
fn file_is_under(file: &Path, dir: &Path) -> bool {
    match (std::fs::canonicalize(file), std::fs::canonicalize(dir)) {
        (Ok(file), Ok(dir)) => file.starts_with(dir),
        _ => file.starts_with(dir),
    }
}

/// Agent data directories split by whether the attached session's file
/// lives in them.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct AgentDataDeleteCandidates {
    pub(super) offered: Vec<String>,
    pub(super) in_use: Vec<String>,
}

pub(super) fn session_delete_label(name: &str, scope: SessionScope) -> String {
    format!("{} ({scope})", sanitize_display_text(name))
}

#[cfg(test)]
mod tests;
