use super::{
    RequestContext, before_emptied_dir_removal, chat_agent_engage_failure,
    normalized_mcp_additions, seed_delegate_shared_variables,
};
use crate::config::child_sessions::{self, ChildSessionRoot, RootFile};
use crate::config::notices::NoticeStore;
use crate::config::session::{
    AUTONAME_LABEL_PREFIX, AUTONAME_PLACEHOLDER, ExitedSession, ForkRekey,
    INTERRUPTED_RESPONSE_TEXT, KeepPolicy, Session, SessionScope, labeled_session_names,
    merged_session_names,
};
use crate::config::todo_state::TodoState;
use crate::config::tool_scope::sanitize_display_text;
use crate::config::{Agent, AppConfig, Input, LastMessage, TEMP_SESSION_NAME};
use crate::events::{self, Event, Origin};
use crate::graph::route::Branch;
use crate::hooks::{self, HookEvent};
use crate::utils::fs::refuse_symlinked_dir;
use crate::utils::process::ProcessStamp;
use anyhow::{Context, Result, bail};
use log::warn;
use std::fs::{read_dir, read_to_string, remove_file};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use uuid::Uuid;

/// A fork written to disk but not yet switched to. The context still holds the original so
/// the caller can re-key the mesh node first and only commit once that succeeded.
#[derive(Debug)]
#[must_use = "commit or abandon the fork; otherwise its file lingers and the context is unchanged"]
pub struct PendingFork {
    pub from: String,
    pub to: String,
    pub rekey: ForkRekey,
    fork_path: PathBuf,
    fork: Session,
    /// The child-session directory copied for the fork, removed again if it is abandoned.
    child_root: Option<ChildSessionRoot>,
}

/// A committed fork: both sessions are on disk and the context now holds the fork.
#[derive(Debug, Clone)]
pub struct ForkedSession {
    pub from: String,
    pub to: String,
}

impl RequestContext {
    pub fn list_sessions(&self) -> Vec<String> {
        merged_session_names(
            &self.sessions_dir_for(SessionScope::Workspace),
            &self.sessions_dir_for(SessionScope::Global),
        )
    }

    pub(super) fn labeled_sessions(&self) -> Vec<(String, Option<String>)> {
        labeled_session_names(
            &self.sessions_dir_for(SessionScope::Workspace),
            &self.sessions_dir_for(SessionScope::Global),
        )
        .into_iter()
        .map(|(name, scope)| (sanitize_display_text(&name), Some(scope.to_string())))
        .collect()
    }

    pub(super) fn labeled_autoname_sessions(&self) -> Vec<(String, Option<String>)> {
        let mut values = labeled_session_names(
            &self
                .sessions_dir_for(SessionScope::Workspace)
                .join(AUTONAME_PLACEHOLDER),
            &self
                .sessions_dir_for(SessionScope::Global)
                .join(AUTONAME_PLACEHOLDER),
        );
        values.sort_unstable_by(|a, b| b.0.cmp(&a.0));
        values
            .into_iter()
            .map(|(name, scope)| {
                (
                    format!("{AUTONAME_LABEL_PREFIX}{}", sanitize_display_text(&name)),
                    Some(scope.to_string()),
                )
            })
            .collect()
    }

    pub fn is_compressing_session(&self) -> bool {
        self.session
            .as_ref()
            .map(|v| v.compressing())
            .unwrap_or_default()
    }

    pub fn compression_keep_last(&self) -> usize {
        self.session
            .as_ref()
            .and_then(|s| s.compression_keep_last())
            .or_else(|| self.agent.as_ref().and_then(|a| a.compression_keep_last()))
            .unwrap_or(self.app.config.compression_keep_last)
    }

    pub fn compression_keep_policy(&self, last_override: Option<usize>) -> KeepPolicy {
        KeepPolicy {
            last: last_override.unwrap_or_else(|| self.compression_keep_last()),
            tokens: self.session.as_ref().map_or(usize::MAX, |session| {
                session.keep_tail_token_budget(&self.app.config)
            }),
        }
    }

    pub fn compression_model(&self) -> Option<String> {
        self.agent
            .as_ref()
            .and_then(|a| a.compression_model().map(|s| s.to_string()))
            .or_else(|| self.app.config.compression_model.clone())
    }

    pub fn brief_model(&self) -> Option<String> {
        self.agent
            .as_ref()
            .and_then(|a| a.brief_model().map(|s| s.to_string()))
            .or_else(|| self.app.config.mesh.brief_model.clone())
    }

    pub fn envoy_model(&self) -> Option<String> {
        self.app.config.mesh.envoy_model.clone()
    }

    pub fn exit_session(&mut self) -> Result<()> {
        // Fired while the session is still attached so the hook sees
        // COYOTE_SESSION_ID and session-held role hooks still resolve; no
        // session means no event.
        if self.session.is_some() {
            hooks::fire(
                HookEvent::SessionEnded,
                self,
                &hooks::role_extras(self),
                None,
            );
        }
        self.absorb_descendant_usage();
        let mut taken = self.session.take();
        // A built-in's sessions dir is inside its per-process temp dir, so a saved
        // file would vanish moments later; the session is discarded outright.
        let builtin = self.agent.as_ref().is_some_and(Agent::is_builtin);
        let exited = taken.as_mut().map(|session| {
            if builtin {
                return Ok(None);
            }
            let sessions_dir = self.sessions_dir_for(session.scope());
            session.exit(
                &sessions_dir,
                self.app.config.save_session,
                self.working_mode.is_repl(),
                self.prompter.as_ref(),
                Origin::from(&*self),
            )
        });
        if taken.is_some() {
            // A "Yes for this session" answer lasts as long as the root's
            // session. The memory is shared with forks, children and the
            // isolated macro context, so only the root clears it.
            if self.owns_prompt_memory() {
                self.prompt_memory.clear();
            }
            // The session is gone from ctx whether or not the save succeeds,
            // so the message that belonged to it stops being continuous
            // either way, and the turn state it scoped goes with it: a todo
            // list or pause left behind would steer continuation in the now
            // sessionless context. Its notices go too, or the next new
            // session would carry them in as its own.
            self.discontinuous_last_message();
            self.last_graph_branch = None;
            self.graph_chat_fc_warned = false;
            self.edit_todos(TodoState::reset);
            self.notices = NoticeStore::default();
            if self.owns_mesh_session() && !self.forked_branch {
                self.app.mesh.set_session_note(None);
            }
            if let Some(delegate) = self.delegate_agent_mut() {
                delegate.exit_session();
            }
        }
        // Settlement reads the disk, so it runs whether or not the save
        // succeeded and even with no session attached: a sessionless process
        // root still has a directory to drop.
        if let Some(root) = self.child_session_root.as_ref() {
            child_sessions::settle_parent_exit(root, taken.as_ref(), self.app.config.save_session);
        }
        // The next session engaged in this context resolves its own root;
        // keeping this one would file its children under the exited uid.
        self.child_session_root = None;
        match exited.transpose() {
            Ok(name) => {
                self.exited_session = name.flatten().map(|name| ExitedSession {
                    name,
                    agent: self.agent.as_ref().map(|agent| agent.name().to_string()),
                });
                Ok(())
            }
            Err(err) => {
                self.exited_session = None;
                Err(err)
            }
        }
    }

    /// The root context, excluding the forked context an isolated macro
    /// runs in (the only context with `macro_flag` set and
    /// `macro_non_isolated` unset).
    fn owns_prompt_memory(&self) -> bool {
        let in_isolated_macro = self.macro_flag && !self.macro_non_isolated;
        self.self_agent_id.is_none() && !in_isolated_macro
    }

    /// Saving under a new name (`.save session <name>`) deliberately copies the mesh lineage
    /// id, `mesh_instance_id`, into the copy, so two saved sessions can share a lineage id.
    /// Two processes opening both copies with the mesh on are serialised by `InstanceLock`:
    /// the second acquire is refused, and that process has to run `.mesh on --fresh` to mint
    /// its own id. Only `.fork` gives the new session a lineage of its own. The node keeps
    /// serving this context, so its instance-registry row is filed under the new name.
    pub fn save_session(&mut self, name: Option<&str>, scope: Option<SessionScope>) -> Result<()> {
        let Some(session) = self.session.as_ref() else {
            bail!("No session");
        };
        let session_name = match name {
            Some(v) => v.to_string(),
            None => match session.autoname() {
                Some(autoname) if session.name() == TEMP_SESSION_NAME => autoname,
                _ => session.name(),
            }
            .to_string(),
        };
        self.refuse_builtin_named_session(Some(&session_name))?;
        let scope = scope.unwrap_or_else(|| session.scope());
        if scope == SessionScope::Workspace && session_name == TEMP_SESSION_NAME {
            bail!(
                "Name the session first: {} <name> --{scope}",
                self.render_hints(".save session")
            );
        }
        let session_path = self.session_file_for(&session_name, scope);
        let is_repl = self.working_mode.is_repl();
        self.absorb_descendant_usage();
        let session = self.session.as_mut().unwrap();
        session.save(&session_name, &session_path, is_repl)?;
        session.set_scope(scope);
        self.app.mesh.rename_session(&session_name);
        let (resolved_path, resolved_scope) = self.resolve_session_file(&session_name);
        if is_repl && resolved_path != session_path {
            println!(
                "{}",
                self.render_hints(&shadow_warning(
                    scope,
                    resolved_scope,
                    &sanitize_display_text(&session_name)
                ))
            );
        }
        Ok(())
    }

    /// Saves the active session and writes the fork to disk without switching to it, so a
    /// caller can re-key the mesh node first and `commit_fork` only once that succeeded, or
    /// `abandon_fork` if it did not.
    pub fn prepare_fork(&mut self, fork_name: Option<&str>) -> Result<PendingFork> {
        let (current_name, scope) = match &self.session {
            Some(s) => (s.name().to_string(), s.scope()),
            None => bail!("No active session to fork"),
        };

        let fork_name: String = match fork_name {
            Some(name) => name.to_string(),
            None => {
                let base = fork_base_name(&current_name);
                (1_u32..)
                    .map(|n| format!("{base}-fork-{n}"))
                    .find(|name| !self.resolve_session_file(name).0.exists())
                    .unwrap()
            }
        };
        self.refuse_builtin_named_session(Some(&fork_name))?;

        if fork_name == current_name {
            bail!("Cannot fork '{current_name}' onto its own name; pick a different fork name");
        }
        if fork_name == TEMP_SESSION_NAME {
            bail!("'{TEMP_SESSION_NAME}' is a reserved session name");
        }
        if self.resolve_session_file(&fork_name).0.exists() {
            bail!("Session '{}' already exists", fork_name);
        }
        let fork_path = self.session_file_for(&fork_name, scope);

        self.save_session(None, None)?;

        let session = self.session.as_ref().unwrap();
        let (mut fork, rekey) = session.fork(fork_name.clone());
        // The fresh root below is removed without the root lock on failure:
        // its uid was minted a few lines above, no parent file names it,
        // and nothing else can learn of it before the fork is attached.
        let inherited = match session.uid() {
            Some(uid) => {
                let old_root = ChildSessionRoot::Uid(uid);
                let files = child_files_of(&old_root).with_context(|| {
                    format!("Failed to list the child sessions of '{current_name}'")
                })?;
                (!files.is_empty()).then_some((old_root, files))
            }
            None => None,
        };
        let new_root = match inherited {
            Some((old_root, files)) => {
                let new_uid = Uuid::new_v4();
                fork.set_uid(Some(new_uid));
                let new_root = ChildSessionRoot::Uid(new_uid);
                let copied = new_root
                    .ensure_dir(&RootFile::seed(ProcessStamp::current(), None))
                    .and_then(|()| copy_children_into(&old_root, &new_root, &files));
                if let Err(error) = copied {
                    child_sessions::remove_dir(&new_root.dir(), "fork children not copied");
                    return Err(error);
                }
                Some(new_root)
            }
            None => {
                fork.set_uid(None);
                None
            }
        };
        if let Err(error) = fork.save(&fork_name, &fork_path, self.working_mode.is_repl()) {
            if let Some(new_root) = new_root.as_ref() {
                child_sessions::remove_dir(&new_root.dir(), "fork not saved");
            }
            return Err(error);
        }

        Ok(PendingFork {
            from: current_name,
            to: fork_name,
            rekey,
            fork_path,
            fork,
            child_root: new_root,
        })
    }

    /// Cannot fail, so it is safe to run after the mesh node has already been re-keyed onto
    /// the fork.
    pub fn commit_fork(&mut self, pending: PendingFork) -> ForkedSession {
        self.session = Some(pending.fork);
        // The fork owns its own child directory: its next spawn derives
        // the root from the fork's uid, never from the original's. A
        // process root inherited from before the session was attached
        // would otherwise keep filing children under `_proc/` until exit.
        // That state is unreachable once `use_session` settles the process
        // root at attach; this mirror keeps the fork from ever filing
        // children under `_proc/` should a session be attached another way.
        if let Some(root) = self
            .child_session_root
            .take_if(|root| matches!(**root, ChildSessionRoot::Proc { .. }))
        {
            child_sessions::settle_parent_exit(&root, None, None);
        }
        self.child_session_root = None;
        ForkedSession {
            from: pending.from,
            to: pending.to,
        }
    }

    /// Best effort: a leftover file only makes the name unavailable until it is deleted by hand.
    /// The child sessions copied for the fork go with it.
    pub fn abandon_fork(&self, pending: PendingFork) {
        if let Some(child_root) = pending.child_root.as_ref() {
            child_sessions::remove_dir(&child_root.dir(), "fork abandoned");
        }
        if let Err(err) = remove_file(&pending.fork_path) {
            warn!(
                "Failed to remove the abandoned fork file '{}': {err}",
                pending.fork_path.display()
            );
        }
    }

    /// The uid directory goes under its root lock, like every other
    /// deleter, so nothing else is mid-write when it does; the lock never
    /// creates the directory, hence the existence check first.
    pub fn empty_session(&mut self) -> Result<()> {
        // Between turns the graph agent owns the slot; the leave makes sure.
        self.leave_delegate_turn();
        let mut removed_dir = None;
        if let Some(session) = self.session.as_mut() {
            if let Some(agent) = self.agent.as_ref() {
                session.sync_agent(agent);
                // `sync_agent` clears the chat agent triple and writes the
                // graph agent's prompt; the delegate's goes back on top.
                if let Some(delegate) = self.delegate.as_ref() {
                    session.sync_chat_agent(&delegate.agent);
                }
            }
            session.clear_messages();
            if let Some(uid) = session.uid() {
                let root = ChildSessionRoot::Uid(uid);
                let dir = root.dir();
                if !refuse_symlinked_dir(&dir, "session emptied") && dir.is_dir() {
                    match root.lock() {
                        Ok(lock) => {
                            drop(lock);
                            before_emptied_dir_removal(&dir);
                            // Another process may remove the dir once the
                            // lock is let go; only this call's removal is
                            // announced.
                            if child_sessions::remove_dir(&dir, "session emptied") {
                                removed_dir = Some(dir);
                            }
                        }
                        Err(error) => warn!("Keeping {}: {error:#}", dir.display()),
                    }
                }
            }
        } else {
            bail!("No session")
        }
        if let Some(dir) = removed_dir {
            let mut extras = hooks::role_extras(self);
            extras.push(("COYOTE_SESSION_PATH", dir.display().to_string()));
            hooks::fire(HookEvent::SessionDeleted, self, &extras, None);
        }
        self.discontinuous_last_message();
        Ok(())
    }

    pub fn undo_last_exchange(&mut self) -> Result<()> {
        let undone = match self.session.as_mut() {
            Some(session) => session.pop_last_exchange(),
            None => bail!("No session"),
        };
        match undone {
            Some((text, images)) => {
                self.pending_prefill = Some(text);
                self.pending_prefill_images = images;
                self.discontinuous_last_message();
                Ok(())
            }
            None => bail!("Nothing to undo"),
        }
    }

    pub fn set_save_session_this_time(&mut self) -> Result<()> {
        if let Some(session) = self.session.as_mut() {
            session.set_save_session_this_time();
        } else {
            bail!("No session")
        }
        Ok(())
    }

    pub fn exit_rag(&mut self) -> Result<()> {
        self.rag.take();
        self.tool_scope.functions.remove_rag_query_functions();
        Ok(())
    }

    pub fn exit_agent_session(&mut self) -> Result<()> {
        // Between turns the graph agent owns the slot; the leave makes sure.
        self.leave_delegate_turn();
        // The agent stays engaged, so the servers the user added keep
        // running until it exits; the session file keeps its own copy. Any
        // left in memory because MCP support was off when the session was
        // seated are kept too.
        if self.agent_accepting_mcp_additions().is_some() && self.session.is_some() {
            let mut additions = self.stored_mcp_additions();
            for server in normalized_mcp_additions(&self.agent_mcp_additions) {
                if !additions.contains(&server) {
                    additions.push(server);
                }
            }
            self.agent_mcp_additions = additions;
        }
        self.exit_session()?;
        if let Some(agent) = self.agent.as_mut() {
            agent.exit_session();
            if self.working_mode.is_repl() {
                self.init_agent_shared_variables()?;
            }
        }
        // The delegate's shared variables may never have been seeded when
        // it was engaged straight into a session; between REPL sessions it
        // answers with them, so seed them now exactly as the graph agent's
        // were above. Whether seeding may prompt is the delegate's own flag,
        // captured when it was engaged.
        if self.working_mode.is_repl()
            && let Some(delegate) = self.delegate.as_mut()
        {
            let graph_agent = self.agent.as_ref();
            let chat_variables = graph_agent
                .and_then(|graph_agent| graph_agent.graph_session())
                .map(|block| &block.chat.variables);
            // A missing variable is the chat agent's, not the graph agent's;
            // the error says so the way the engage-time failure does.
            let graph_agent_name = graph_agent.map(Agent::name).unwrap_or_default();
            seed_delegate_shared_variables(
                &mut delegate.agent,
                chat_variables,
                self.info_flag,
                delegate.interactive,
                self.prompter.as_ref(),
            )
            .with_context(|| chat_agent_engage_failure(&delegate.name, graph_agent_name))?;
            if !self.info_flag {
                delegate
                    .agent
                    .update_shared_dynamic_instructions(false, self.app.config.tool_timeout)?;
            }
        }
        Ok(())
    }

    pub fn before_chat_completion(&mut self, input: &Input) -> Result<()> {
        // `job__start` validates against exactly what was declared to the
        // model for THIS request; refresh it every time.
        //
        // This is necessary to prevent the model from invoking functions it
        // otherwise wouldn't have access to by going through the free `tool`
        // argument of `job__start`. If a function is disabled, the model
        // shouldn't be able to invoke it at all in any way. This prevents
        // that backdoor.
        self.declared_function_names = input.declared_function_names();
        self.last_message = Some(LastMessage::new(input.clone(), String::new()));
        Ok(())
    }

    pub fn on_chat_completion_error(&mut self, app: &AppConfig, input: &Input) {
        self.last_message = Some(LastMessage::new(input.clone(), String::new()));
        if input.session(&self.session).is_none() {
            if let Some(lm) = self.last_message.as_mut() {
                lm.continuous = false;
            }

            return;
        }

        let mut i = input.clone();
        i.clear_patch();
        self.withhold_unhanded_steers(&mut i);
        if let Some(session) = i.session_mut(&mut self.session) {
            let _ = session.add_message(&i, INTERRUPTED_RESPONSE_TEXT);
        }
        // The turn is already reporting an error, so this write's own
        // failure is only logged. The session stays dirty: a root context
        // retries it on its next flush, while a child's run ends here with
        // no later flush.
        let _ = self.checkpoint_session_to_disk(app.dry_run);
    }

    /// Writes a named session to its file once the mesh gave it an instance id, so its
    /// mesh address, and the invites made under it, outlive an exit that saves nothing.
    /// Temp and auto-named sessions are left to their exit, and `save_session: false`
    /// writes nothing. Quiet like a flush: a failed write is logged and the mesh stays on.
    pub(crate) fn save_session_for_mesh_id(&mut self) {
        if !self.persists_session {
            return;
        }
        let save_default = self.app.config.save_session;
        let (name, path) = match &self.session {
            Some(session)
                if session.name() != TEMP_SESSION_NAME
                    && session.name() != AUTONAME_PLACEHOLDER
                    && session.resolved_save_session(save_default) != Some(false) =>
            {
                let name = session.name().to_string();
                let path = session
                    .path()
                    .map(Path::to_path_buf)
                    .unwrap_or_else(|| self.session_file_for(&name, session.scope()));
                (name, path)
            }
            _ => return,
        };
        if let Some(session) = self.session.as_mut()
            && let Err(err) = session.save(&name, &path, false)
        {
            warn!("Failed to save session '{name}' after the mesh came on: {err:#}");
        }
    }

    /// Writes a dirty, auto-saving session to disk. A failed write is
    /// logged; it is also returned for a child context, whose session file
    /// is the record its spawner resumes from, so the child's run ends
    /// failed instead of completing on a transcript that was never stored.
    /// A root context keeps the warn-only behaviour its turn relies on.
    pub(crate) fn checkpoint_session_to_disk(&mut self, dry_run: bool) -> Result<()> {
        if dry_run || !self.persists_session {
            return Ok(());
        }
        self.absorb_descendant_usage();
        let is_child = self.self_agent_id.is_some();
        let save_default = self.app.config.save_session;
        let Some(session) = self.session.as_mut() else {
            return Ok(());
        };
        if session.resolved_save_session(save_default) != Some(true) {
            return Ok(());
        }
        match session.flush() {
            Ok(()) if is_child => events::bus().publish(Event::ChildTranscriptFlushed {
                session_id: session.name().to_string(),
            }),
            Ok(()) => {}
            Err(err) => {
                warn!("Failed to checkpoint session '{}': {err:#}", session.name());
                if is_child {
                    return Err(err).context("final session flush failed");
                }
            }
        }
        Ok(())
    }

    /// Resolves, once, the directory identity this context's child sessions
    /// live under. A root context with a persisted session keys it on the
    /// session's uid, minting one if needed (a session that already had one
    /// keeps it). "Persisted" here is `persists_session`, the ownership flag
    /// saying this context is the one that writes the session file; the
    /// `save_session` config knob only decides whether a session is saved at
    /// all. A sessionless root keys it on this process's stamp. A fork
    /// or child inherits its parent's handle and never resolves one itself.
    /// Resolving touches no directory: the first child file write creates it.
    /// A root context announces the root it resolves on the event bus. So
    /// does a sessionless fork of a root that had not resolved one yet: it
    /// keys on the same process stamp, so it announces a root equal to the
    /// one its parent would, and observers compare roots by value.
    pub(crate) fn ensure_child_session_root(&mut self) -> Option<Arc<ChildSessionRoot>> {
        if let Some(root) = &self.child_session_root {
            return Some(Arc::clone(root));
        }
        let is_root = self.self_agent_id.is_none();
        let root = match self.session.as_mut() {
            Some(session) if self.persists_session && is_root => {
                let uid = match session.uid() {
                    Some(uid) => uid,
                    None => {
                        let uid = Uuid::new_v4();
                        session.set_uid(Some(uid));
                        uid
                    }
                };
                ChildSessionRoot::Uid(uid)
            }
            None if is_root => ChildSessionRoot::from_stamp(ProcessStamp::current()),
            _ => return None,
        };
        let root = Arc::new(root);
        self.child_session_root = Some(Arc::clone(&root));
        events::bus().publish(Event::ChildSessionRootResolved {
            root: Arc::clone(&root),
        });
        Some(root)
    }

    pub fn has_recoverable_interruption(&self) -> bool {
        let live = self
            .last_message
            .as_ref()
            .map(|v| v.continuous && v.input.with_session())
            .unwrap_or(false);
        live || self
            .session
            .as_ref()
            .is_some_and(Session::has_interrupted_error_checkpoint)
    }

    pub fn discontinuous_last_message(&mut self) {
        if let Some(last_message) = self.last_message.as_mut() {
            last_message.continuous = false;
        }
    }

    pub fn set_last_graph_branch(&mut self, branch: Branch, forced: bool) {
        self.last_graph_branch = Some((branch, forced));
    }
}

pub(super) fn fork_base_name(name: &str) -> &str {
    if let Some(pos) = name.rfind("-fork-") {
        let suffix = &name[pos + 6..];
        if !suffix.is_empty() && suffix.chars().all(|c| c.is_ascii_digit()) {
            return &name[..pos];
        }
    }

    name
}

/// The names of the regular files under `root`'s `children/`. A missing
/// directory is an empty listing; directories and symlinks in there are
/// left out rather than followed, and so are `*.tmp` files: those are
/// write_private_atomic's in-flight siblings, not children.
fn child_files_of(root: &ChildSessionRoot) -> Result<Vec<std::ffi::OsString>> {
    let dir = root.children_dir();
    let entries = match read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(error).with_context(|| format!("Failed to read {}", dir.display()));
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("Failed to read {}", dir.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("Failed to inspect {}", entry.path().display()))?;
        if !file_type.is_file() {
            continue;
        }
        let name = entry.file_name();
        if Path::new(&name).extension().is_some_and(|ext| ext == "tmp") {
            continue;
        }
        files.push(name);
    }
    Ok(files)
}

/// Copies the named files from `old_root`'s `children/` into `new_root`'s
/// as UTF-8 text (via `read_to_string`). The names come from the directory
/// listing, never from a sidecar's body, so a child whose sidecar does not
/// parse is copied too. A file gone since the listing is skipped: a child
/// settling under the original between the two is not a reason to fail.
pub(super) fn copy_children_into(
    old_root: &ChildSessionRoot,
    new_root: &ChildSessionRoot,
    files: &[std::ffi::OsString],
) -> Result<()> {
    for name in files {
        let src = old_root.children_dir().join(name);
        let dst = new_root.children_dir().join(name);
        let contents = match read_to_string(&src) {
            Ok(contents) => contents,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => {
                return Err(error).with_context(|| format!("Failed to read {}", src.display()));
            }
        };
        crate::utils::fs::write_private_atomic(&dst, &contents)
            .with_context(|| format!("Failed to write {}", dst.display()))?;
    }
    Ok(())
}

pub(super) fn shadow_warning(
    scope: SessionScope,
    resolved_scope: SessionScope,
    name: &str,
) -> String {
    format!(
        "⚠ Saved to {scope}, but a {resolved_scope} session '{name}' shadows it. '.session {name}' will load the {resolved_scope} copy."
    )
}

#[cfg(test)]
mod tests;
