use super::*;
use crate::config::agent::AgentConfig;
use crate::config::child_sessions::{self, ChildSessionRoot, RootFile};
use crate::config::request_context::RequestContext;
use crate::config::request_context::test_support::{
    HelperConfigDirGuard, attach_uid_root, child_present, create_test_ctx, hooks_map_of,
    loaded_session_ctx, marker_captures, retention_root_file, retention_time, uid_session_body,
    write_child, write_session_file,
};
use crate::config::session::{Session, SessionScope};
use crate::config::{Agent, Role, SESSIONS_DIR_NAME, ensure_parent_exists, paths};
use crate::hooks::{HookEvent, test_sink};
use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
use crate::testing::EnvVarGuard;
use crate::utils::get_env_name;
use serial_test::serial;
use std::collections::BTreeSet;
use std::fs::{self, create_dir_all, write};
use std::path::PathBuf;
use std::sync::Arc;
use uuid::Uuid;

#[test]
#[serial]
fn delete_role_asks_a_checkbox_and_removes_the_pick() {
    let _guard = HelperConfigDirGuard::new();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    let role_path = roles_dir.join("doomed-role-6w.md");
    fs::write(&role_path, "---\n---\nPrompt").unwrap();

    let mut ctx = create_test_ctx();
    let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Checked(vec![
        "doomed-role-6w".to_string(),
    ])]));
    ctx.prompter = prompter.clone();

    ctx.delete("role").unwrap();

    assert!(!role_path.exists());
    let requests = prompter.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].action, PromptAction::Checkbox);
    assert_eq!(requests[0].question, "Select role to delete:");
    assert_eq!(requests[0].options, vec!["doomed-role-6w".to_string()]);
}

#[test]
#[serial]
fn delete_re_asks_after_an_empty_selection() {
    let _guard = HelperConfigDirGuard::new();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    let role_path = roles_dir.join("kept-role-2j.md");
    fs::write(&role_path, "---\n---\nPrompt").unwrap();

    let mut ctx = create_test_ctx();
    let prompter = Arc::new(ScriptedPrompter::new(vec![
        PromptAnswer::Checked(vec![]),
        PromptAnswer::Checked(vec!["kept-role-2j".to_string()]),
    ]));
    ctx.prompter = prompter.clone();

    ctx.delete("role").unwrap();

    assert_eq!(prompter.requests().len(), 2);
    assert!(!role_path.exists());
}

#[test]
#[serial]
fn delete_refuses_a_name_it_did_not_offer() {
    let _guard = HelperConfigDirGuard::new();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    let role_path = roles_dir.join("offered-role-4n.md");
    fs::write(&role_path, "---\n---\nPrompt").unwrap();

    let mut ctx = create_test_ctx();
    ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Checked(vec![
        "../escaped-role".to_string(),
    ])]));

    let err = ctx.delete("role").unwrap_err();

    assert_eq!(err.to_string(), "Unknown role '../escaped-role'");
    assert!(role_path.exists());
}

#[cfg(unix)]
#[test]
#[serial]
fn delete_role_prints_one_success_line_for_every_pick() {
    let _guard = HelperConfigDirGuard::new();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    for name in ["first-role-8p", "second-role-8p"] {
        fs::write(roles_dir.join(format!("{name}.md")), "---\n---\nPrompt").unwrap();
    }
    let mut ctx = create_test_ctx();
    ctx.prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Checked(vec![
        "first-role-8p".to_string(),
        "second-role-8p".to_string(),
    ])]));

    let (saved, mut reader) = crate::testing::capture_stdout();
    let result = ctx.delete("role");
    drop(saved);
    let out = crate::testing::read_all(&mut reader);

    result.unwrap();
    assert_eq!(out, "✓ Successfully deleted role.\n");
    assert!(paths::list_roles(false).is_empty());
}

#[test]
#[serial]
fn delete_skill_removes_only_the_picked_skill_dir() {
    let guard = HelperConfigDirGuard::new();
    let _skills = EnvVarGuard::set(get_env_name("skills_dir"), guard.path.join("skills"));
    for name in ["doomed-skill-3k", "kept-skill-3k"] {
        let file = paths::skill_file(name);
        create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "---\ndescription: d\n---\nBody.\n").unwrap();
    }
    fs::write(paths::skills_dir().join("stray.md"), "not a skill").unwrap();
    let mut ctx = create_test_ctx();
    let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Checked(vec![
        "doomed-skill-3k".to_string(),
    ])]));
    ctx.prompter = prompter.clone();

    ctx.delete("skill").unwrap();

    let requests = prompter.requests();
    assert_eq!(requests[0].question, "Select skill to delete:");
    assert_eq!(
        requests[0].options,
        vec!["doomed-skill-3k".to_string(), "kept-skill-3k".to_string()]
    );
    assert!(!paths::skill_dir("doomed-skill-3k").exists());
    assert!(paths::skill_file("kept-skill-3k").exists());
}

#[test]
#[serial]
fn delete_one_removes_the_named_role_and_refuses_one_delete_would_not_offer() {
    let guard = HelperConfigDirGuard::new();
    let roles_dir = paths::roles_dir();
    create_dir_all(&roles_dir).unwrap();
    let doomed = roles_dir.join("doomed-role-5t.md");
    let kept = roles_dir.join("kept-role-5t.md");
    for path in [&doomed, &kept] {
        fs::write(path, "---\n---\nPrompt").unwrap();
    }
    let outside = guard.path.join("outside.md");
    fs::write(&outside, "Prompt").unwrap();

    RequestContext::delete_one("role", "doomed-role-5t").unwrap();

    assert!(!doomed.exists());
    assert!(kept.exists());
    let err = RequestContext::delete_one("role", "../outside").unwrap_err();
    assert_eq!(err.to_string(), "Unknown role '../outside'");
    assert!(outside.exists());
    let err = RequestContext::delete_one("agent-data", "kept-role-5t").unwrap_err();
    assert_eq!(err.to_string(), "Unknown kind 'agent-data'");
}

#[test]
#[serial]
fn delete_sessions_removes_only_the_picked_session() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(
        &ctx,
        "first-sess-8d",
        SessionScope::Workspace,
        "messages: []\n",
    );
    write_session_file(
        &ctx,
        "second-sess-8d",
        SessionScope::Workspace,
        "messages: []\n",
    );
    let first = ctx.session_file_for("first-sess-8d", SessionScope::Workspace);
    let second = ctx.session_file_for("second-sess-8d", SessionScope::Workspace);
    let second_label = session_delete_label("second-sess-8d", SessionScope::Workspace);
    let prompter = Arc::new(ScriptedPrompter::new(vec![PromptAnswer::Checked(vec![
        second_label.clone(),
    ])]));
    ctx.prompter = prompter.clone();

    ctx.delete("session").unwrap();

    assert!(first.exists());
    assert!(!second.exists());
    let requests = prompter.requests();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].action, PromptAction::Checkbox);
    assert_eq!(requests[0].question, "Select session to delete:");
    assert!(requests[0].options.contains(&second_label));
}

#[test]
#[serial]
fn delete_sessions_re_asks_after_an_empty_selection() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    write_session_file(
        &ctx,
        "lone-sess-3f",
        SessionScope::Workspace,
        "messages: []\n",
    );
    let path = ctx.session_file_for("lone-sess-3f", SessionScope::Workspace);
    let prompter = Arc::new(ScriptedPrompter::new(vec![
        PromptAnswer::Checked(vec![]),
        PromptAnswer::Checked(vec![session_delete_label(
            "lone-sess-3f",
            SessionScope::Workspace,
        )]),
    ]));
    ctx.prompter = prompter.clone();

    ctx.delete("session").unwrap();

    assert_eq!(prompter.requests().len(), 2);
    assert!(!path.exists());
}

#[test]
#[serial]
fn delete_session_at_retention_follows_the_parent_paths() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();

    let solo_uid = Uuid::new_v4();
    write_session_file(
        &ctx,
        "solo",
        SessionScope::Workspace,
        &uid_session_body(solo_uid),
    );
    let solo_path = ctx.session_file_for("solo", SessionScope::Workspace);
    let solo_root = ChildSessionRoot::Uid(solo_uid);
    solo_root
        .ensure_dir(&retention_root_file(
            vec![std::fs::canonicalize(&solo_path).unwrap()],
            Some(retention_time()),
        ))
        .unwrap();

    let shared_uid = Uuid::new_v4();
    write_session_file(
        &ctx,
        "shared",
        SessionScope::Workspace,
        &uid_session_body(shared_uid),
    );
    write_session_file(
        &ctx,
        "shared-copy",
        SessionScope::Workspace,
        &uid_session_body(shared_uid),
    );
    let shared_path = ctx.session_file_for("shared", SessionScope::Workspace);
    let copy_path =
        std::fs::canonicalize(ctx.session_file_for("shared-copy", SessionScope::Workspace))
            .unwrap();
    let shared_root = ChildSessionRoot::Uid(shared_uid);
    shared_root
        .ensure_dir(&retention_root_file(
            vec![
                std::fs::canonicalize(&shared_path).unwrap(),
                copy_path.clone(),
            ],
            Some(retention_time()),
        ))
        .unwrap();
    write_child(&shared_root, "sess_coder_0123456789ab", retention_time());

    ctx.delete_session_at("solo", SessionScope::Workspace)
        .unwrap();
    ctx.delete_session_at("shared", SessionScope::Workspace)
        .unwrap();

    assert!(!solo_path.exists());
    assert!(!solo_root.dir().exists());
    assert!(!shared_path.exists());
    assert!(copy_path.is_file());
    assert!(shared_root.dir().is_dir());
    assert!(child_present(&shared_root, "sess_coder_0123456789ab"));
    let record = child_sessions::RootFile::load(&shared_root.root_file()).unwrap();
    assert_eq!(record.parent_paths, vec![copy_path]);
    assert_eq!(record.last_saved_at, Some(retention_time()));
}

#[test]
#[serial]
fn delete_session_at_retention_without_a_uid_touches_only_the_file() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(&ctx, "plain", SessionScope::Workspace, "messages: []\n");
    let path = ctx.session_file_for("plain", SessionScope::Workspace);
    let unrelated = ChildSessionRoot::Uid(Uuid::new_v4());
    unrelated
        .ensure_dir(&retention_root_file(
            vec![std::fs::canonicalize(&path).unwrap()],
            None,
        ))
        .unwrap();

    ctx.delete_session_at("plain", SessionScope::Workspace)
        .unwrap();

    assert!(!path.exists());
    assert!(unrelated.dir().is_dir());
    assert!(unrelated.root_file().is_file());
}

/// A candidate that reaches the attached file through a symlinked
/// directory is the attached session, whatever it is called.
#[cfg(unix)]
#[test]
#[serial]
fn is_attached_session_recognises_the_attached_file_through_a_symlink() {
    let _config = HelperConfigDirGuard::new();
    let (ctx, path) = loaded_session_ctx("linked");
    let sessions_dir = path.parent().unwrap();
    std::os::unix::fs::symlink(sessions_dir, sessions_dir.join("alias")).unwrap();
    assert_eq!(
        std::fs::canonicalize(ctx.session_file_for("alias/linked", SessionScope::Workspace))
            .unwrap(),
        std::fs::canonicalize(&path).unwrap()
    );

    assert!(ctx.is_attached_session("linked", SessionScope::Workspace));
    assert!(ctx.is_attached_session("alias/linked", SessionScope::Workspace));
    assert!(!ctx.is_attached_session("linked", SessionScope::Global));
    assert!(!ctx.is_attached_session("other", SessionScope::Workspace));
}

/// An unsaved session has no file to resolve, so the name and scope
/// decide.
#[test]
#[serial]
fn is_attached_session_falls_back_to_name_and_scope_for_an_unsaved_session() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_name("unsaved".to_string());
    ctx.session = Some(session);
    let scope = ctx.session.as_ref().unwrap().scope();
    assert!(!ctx.session_file_for("unsaved", scope).exists());

    assert!(ctx.is_attached_session("unsaved", scope));
    assert!(!ctx.is_attached_session("other", scope));
}

/// When the attached session is the only one on disk the delete says
/// why it is refused instead of reporting nothing to delete.
#[test]
#[serial]
fn delete_sessions_refuses_with_the_in_use_message_when_only_the_attached_session_exists() {
    let _config = HelperConfigDirGuard::new();
    let (ctx, path) = loaded_session_ctx("only-one");
    assert_eq!(ctx.session_delete_entries().len(), 1);
    assert!(ctx.session_delete_candidates().is_empty());

    let err = ctx.delete_sessions().unwrap_err();

    let text = format!("{err:#}");
    assert!(
        text.contains("while it is in use") && text.contains("only-one"),
        "{text}"
    );
    assert!(path.is_file());
}

#[test]
#[serial]
fn delete_sessions_reports_nothing_to_delete_without_any_session_on_disk() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    assert!(ctx.session_delete_entries().is_empty());

    let err = ctx.delete_sessions().unwrap_err();

    assert_eq!(format!("{err:#}"), "No session to delete");
}

#[cfg(unix)]
#[test]
#[serial]
fn delete_agent_data_dir_refuses_a_symlinked_agent_dir() {
    let _config = HelperConfigDirGuard::new();
    let (agent_dir, root) = agent_data_with_session("coder", "main.yaml", None);
    let alias = paths::agents_data_dir().join("alias");
    std::os::unix::fs::symlink(&agent_dir, &alias).unwrap();

    let err = RequestContext::delete_agent_data_dir(&alias, &mut Vec::new()).unwrap_err();

    assert!(format!("{err:#}").contains("it is a symlink"), "{err:#}");
    assert!(
        std::fs::symlink_metadata(&alias)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(
        agent_dir
            .join(SESSIONS_DIR_NAME)
            .join("main.yaml")
            .is_file()
    );
    assert!(root.dir().is_dir());
    assert!(child_present(&root, "sess_coder_0123456789ab"));
}

/// An agent data dir holding one session file at `relative` (under
/// `sessions/`) whose uid root has one child and names that file as its
/// parent, the way an agent run that spawned children leaves it.
fn agent_data_with_session(
    agent: &str,
    relative: &str,
    extra_parent: Option<PathBuf>,
) -> (PathBuf, ChildSessionRoot) {
    let agent_dir = paths::agents_data_dir().join(agent);
    let yaml = agent_dir.join(SESSIONS_DIR_NAME).join(relative);
    ensure_parent_exists(&yaml).unwrap();
    let uid = Uuid::new_v4();
    write(&yaml, uid_session_body(uid)).unwrap();
    let mut parents = vec![std::fs::canonicalize(&yaml).unwrap()];
    parents.extend(extra_parent);
    let root = ChildSessionRoot::Uid(uid);
    root.ensure_dir(&retention_root_file(parents, Some(retention_time())))
        .unwrap();
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    (agent_dir, root)
}

#[test]
#[serial]
fn delete_agent_data_dir_takes_the_uid_roots_of_its_sessions_with_it() {
    let _config = HelperConfigDirGuard::new();
    let (agent_dir, root) = agent_data_with_session("coder", "main.yaml", None);

    RequestContext::delete_agent_data_dir(&agent_dir, &mut Vec::new()).unwrap();

    assert!(!agent_dir.exists());
    assert!(!root.dir().exists());
}

#[test]
#[serial]
fn delete_agent_data_dir_follows_autonamed_sessions_too() {
    let _config = HelperConfigDirGuard::new();
    let (agent_dir, root) = agent_data_with_session("coder", "_/20260102-auto.yaml", None);

    RequestContext::delete_agent_data_dir(&agent_dir, &mut Vec::new()).unwrap();

    assert!(!agent_dir.exists());
    assert!(!root.dir().exists());
}

#[test]
#[serial]
fn delete_agent_data_dir_follows_sessions_in_nested_subdirs() {
    let _config = HelperConfigDirGuard::new();
    let (agent_dir, root) = agent_data_with_session("coder", "proj/run.yaml", None);

    RequestContext::delete_agent_data_dir(&agent_dir, &mut Vec::new()).unwrap();

    assert!(!agent_dir.exists());
    assert!(!root.dir().exists());
}

#[test]
#[serial]
fn delete_agent_data_dir_tolerates_a_plain_file_where_a_subdir_would_be() {
    let _config = HelperConfigDirGuard::new();
    let (agent_dir, root) = agent_data_with_session("coder", "main.yaml", None);
    write(
        agent_dir.join(SESSIONS_DIR_NAME).join("_"),
        "not a directory",
    )
    .unwrap();

    RequestContext::delete_agent_data_dir(&agent_dir, &mut Vec::new()).unwrap();

    assert!(!agent_dir.exists());
    assert!(!root.dir().exists());
}

#[test]
#[serial]
fn delete_agent_data_dir_keeps_a_root_another_parent_still_names() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(&ctx, "other", SessionScope::Workspace, "messages: []\n");
    let other =
        std::fs::canonicalize(ctx.session_file_for("other", SessionScope::Workspace)).unwrap();
    let (agent_dir, root) = agent_data_with_session("coder", "main.yaml", Some(other.clone()));

    RequestContext::delete_agent_data_dir(&agent_dir, &mut Vec::new()).unwrap();

    assert!(!agent_dir.exists());
    assert!(root.dir().is_dir());
    assert!(child_present(&root, "sess_coder_0123456789ab"));
    let record = RootFile::load(&root.root_file()).unwrap();
    assert_eq!(record.parent_paths, vec![other]);
}

#[test]
#[serial]
fn delete_agent_data_dir_without_sessions_removes_the_dir() {
    let _config = HelperConfigDirGuard::new();
    let agent_dir = paths::agents_data_dir().join("plain");
    create_dir_all(&agent_dir).unwrap();
    write(agent_dir.join("config.yaml"), "name: plain\n").unwrap();

    RequestContext::delete_agent_data_dir(&agent_dir, &mut Vec::new()).unwrap();

    assert!(!agent_dir.exists());
}

/// A `sessions/` that is a symlink is not walked: its target's session
/// files and their uid roots belong to whoever owns the target.
#[cfg(unix)]
#[test]
#[serial]
fn delete_agent_data_dir_does_not_follow_a_symlinked_sessions_dir() {
    let _config = HelperConfigDirGuard::new();
    let target = _config.path.join("linked-sessions");
    create_dir_all(&target).unwrap();
    let yaml = target.join("x.yaml");
    let uid = Uuid::new_v4();
    write(&yaml, uid_session_body(uid)).unwrap();
    let root = ChildSessionRoot::Uid(uid);
    root.ensure_dir(&retention_root_file(
        vec![std::fs::canonicalize(&yaml).unwrap()],
        Some(retention_time()),
    ))
    .unwrap();
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    let agent_dir = paths::agents_data_dir().join("linked");
    create_dir_all(&agent_dir).unwrap();
    std::os::unix::fs::symlink(&target, agent_dir.join(SESSIONS_DIR_NAME)).unwrap();

    RequestContext::delete_agent_data_dir(&agent_dir, &mut Vec::new()).unwrap();

    assert!(!agent_dir.exists());
    assert!(yaml.is_file());
    assert!(root.dir().is_dir());
    assert!(child_present(&root, "sess_coder_0123456789ab"));
}

/// A symlinked subdirectory inside `sessions/` is skipped the same way.
#[cfg(unix)]
#[test]
#[serial]
fn delete_agent_data_dir_does_not_follow_a_symlinked_subdir() {
    let _config = HelperConfigDirGuard::new();
    let target = _config.path.join("linked-proj");
    create_dir_all(&target).unwrap();
    let yaml = target.join("x.yaml");
    let uid = Uuid::new_v4();
    write(&yaml, uid_session_body(uid)).unwrap();
    let root = ChildSessionRoot::Uid(uid);
    root.ensure_dir(&retention_root_file(
        vec![std::fs::canonicalize(&yaml).unwrap()],
        Some(retention_time()),
    ))
    .unwrap();
    write_child(&root, "sess_coder_0123456789ab", retention_time());
    let (agent_dir, own_root) = agent_data_with_session("coder", "main.yaml", None);
    std::os::unix::fs::symlink(&target, agent_dir.join(SESSIONS_DIR_NAME).join("proj")).unwrap();

    RequestContext::delete_agent_data_dir(&agent_dir, &mut Vec::new()).unwrap();

    assert!(!agent_dir.exists());
    assert!(!own_root.dir().exists());
    assert!(yaml.is_file());
    assert!(root.dir().is_dir());
    assert!(child_present(&root, "sess_coder_0123456789ab"));
}

/// The agent whose session is attached is refused, and nothing in the
/// batch goes: a selection that stops half way would leave the user
/// guessing which directories are still there.
#[test]
#[serial]
fn delete_agent_data_selection_refuses_the_attached_agent_and_deletes_nothing() {
    let _config = HelperConfigDirGuard::new();
    let (agent_dir, root) = agent_data_with_session("coder", "main.yaml", None);
    let other_dir = paths::agents_data_dir().join("other");
    create_dir_all(&other_dir).unwrap();
    let mut ctx = create_test_ctx();
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "coder".to_string(),
        ..AgentConfig::default()
    }));
    let mut session = Session::default();
    session.set_name("main".into());
    ctx.session = Some(session);
    assert_eq!(
        ctx.session_file_for("main", SessionScope::Global),
        agent_dir.join(SESSIONS_DIR_NAME).join("main.yaml")
    );
    let names = ["other".to_string(), "coder".to_string()];

    let err = ctx
        .delete_agent_data_selection(&paths::agents_data_dir(), &names)
        .unwrap_err();

    assert!(
        format!("{err:#}").contains("agent-data of 'coder' while its session is in use")
            && format!("{err:#}").contains(".exit session"),
        "{err:#}"
    );
    assert!(agent_dir.is_dir());
    assert!(other_dir.is_dir());
    assert!(root.dir().is_dir());
    assert!(child_present(&root, "sess_coder_0123456789ab"));

    // The same agent's other session attached leaves the batch refused
    // too; no session attached lets it through.
    ctx.session.as_mut().unwrap().set_name("side".into());
    assert!(
        ctx.delete_agent_data_selection(&paths::agents_data_dir(), &names)
            .is_err()
    );
    assert!(agent_dir.is_dir());
    ctx.session = None;
    ctx.delete_agent_data_selection(&paths::agents_data_dir(), &names)
        .unwrap();
    assert!(!agent_dir.exists());
    assert!(!other_dir.exists());
    assert!(!root.dir().exists());
}

/// The picker never offers the attached agent, so the refusal above is
/// only reached by a selection made before the session was engaged.
#[test]
#[serial]
fn agent_data_delete_candidates_leave_out_the_attached_agent() {
    let _config = HelperConfigDirGuard::new();
    let (agent_dir, _root) = agent_data_with_session("coder", "main.yaml", None);
    create_dir_all(paths::agents_data_dir().join("other")).unwrap();
    let mut ctx = create_test_ctx();
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "coder".to_string(),
        ..AgentConfig::default()
    }));
    let mut session = Session::default();
    session.set_name("main".into());
    ctx.session = Some(session);
    assert_eq!(
        ctx.attached_session_file(),
        Some(agent_dir.join(SESSIONS_DIR_NAME).join("main.yaml"))
    );
    let names = vec!["coder".to_string(), "other".to_string()];

    assert_eq!(
        ctx.agent_data_delete_candidates(&paths::agents_data_dir(), names.clone()),
        AgentDataDeleteCandidates {
            offered: vec!["other".to_string()],
            in_use: vec!["coder".to_string()],
        }
    );
    assert_eq!(
        ctx.agent_data_delete_candidates(&paths::agents_data_dir(), vec!["coder".to_string()]),
        AgentDataDeleteCandidates {
            offered: vec![],
            in_use: vec!["coder".to_string()],
        }
    );

    ctx.session = None;
    assert_eq!(
        ctx.agent_data_delete_candidates(&paths::agents_data_dir(), names.clone()),
        AgentDataDeleteCandidates {
            offered: names,
            in_use: vec![],
        }
    );
}

#[test]
fn agent_data_in_use_message_names_the_agent_and_the_way_out() {
    let ctx = create_test_ctx();

    let message = ctx.agent_data_in_use_message("coder");

    assert!(
        message.contains("agent-data of 'coder' while its session is in use")
            && message.contains(".exit session"),
        "{message}"
    );
}

/// The attached session's own file is refused: its root is the one this
/// process still files children under, and the refusal names the exit.
#[test]
#[serial]
fn delete_session_at_refuses_the_attached_session_and_keeps_its_root() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("retention-live");
    let root = attach_uid_root(&mut ctx, &path, Some(retention_time()));
    write_child(&root, "sess_coder_0123456789ab", retention_time());

    let err = ctx
        .delete_session_at("retention-live", SessionScope::Workspace)
        .unwrap_err();

    assert!(
        format!("{err:#}").contains("while it is in use")
            && format!("{err:#}").contains(".exit session"),
        "{err:#}"
    );
    assert!(path.is_file());
    assert!(root.dir().is_dir());
    assert!(child_present(&root, "sess_coder_0123456789ab"));

    // A same-named file in the other scope is not the attached session.
    write_session_file(
        &ctx,
        "retention-live",
        SessionScope::Global,
        "messages: []\n",
    );
    ctx.delete_session_at("retention-live", SessionScope::Global)
        .unwrap();
    assert!(root.dir().is_dir());
}

/// `.delete session` never offers the attached session, so a selection
/// cannot stop half way at the refusal, while `.list sessions` still
/// shows it.
#[test]
#[serial]
fn session_delete_candidates_leave_out_the_attached_session() {
    let _config = HelperConfigDirGuard::new();
    let (ctx, _path) = loaded_session_ctx("retention-live");
    write_session_file(&ctx, "other", SessionScope::Workspace, "messages: []\n");
    write_session_file(
        &ctx,
        "retention-live",
        SessionScope::Global,
        "messages: []\n",
    );

    let candidates = ctx.session_delete_candidates();
    assert!(!candidates.contains(&("retention-live".to_string(), SessionScope::Workspace)));
    assert!(candidates.contains(&("other".to_string(), SessionScope::Workspace)));
    assert!(candidates.contains(&("retention-live".to_string(), SessionScope::Global)));
    assert!(
        ctx.session_delete_entries()
            .contains(&("retention-live".to_string(), SessionScope::Workspace))
    );

    let sessionless = create_test_ctx();
    assert_eq!(
        sessionless.session_delete_candidates(),
        sessionless.session_delete_entries()
    );
}

#[test]
#[serial]
fn session_delete_entries_list_both_twins_and_delete_one_scope_at_a_time() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(&ctx, "both", SessionScope::Global, "messages: []\n");
    write_session_file(&ctx, "both", SessionScope::Workspace, "messages: []\n");
    write_session_file(&ctx, "only-global", SessionScope::Global, "messages: []\n");

    let entries = ctx.session_delete_entries();
    assert_eq!(
        entries,
        vec![
            ("both".to_string(), SessionScope::Workspace),
            ("both".to_string(), SessionScope::Global),
            ("only-global".to_string(), SessionScope::Global),
        ]
    );
    let labels: Vec<String> = entries
        .iter()
        .map(|(name, scope)| session_delete_label(name, *scope))
        .collect();
    assert_eq!(labels[..2], ["both (workspace)", "both (global)"]);

    ctx.delete_session_at("both", SessionScope::Workspace)
        .unwrap();
    assert!(
        !ctx.session_file_for("both", SessionScope::Workspace)
            .exists()
    );
    assert!(ctx.session_file_for("both", SessionScope::Global).exists());
}

#[test]
#[serial]
fn session_list_rows_show_both_twins_and_mark_the_shadowed_global() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(&ctx, "both", SessionScope::Global, "messages: []\n");
    write_session_file(&ctx, "both", SessionScope::Workspace, "messages: []\n");
    write_session_file(&ctx, "only-ws", SessionScope::Workspace, "messages: []\n");
    write_session_file(&ctx, "only-global", SessionScope::Global, "messages: []\n");

    assert_eq!(
        ctx.session_list_rows(),
        vec![
            ("both".to_string(), SessionScope::Workspace, false),
            ("only-ws".to_string(), SessionScope::Workspace, false),
            ("both".to_string(), SessionScope::Global, true),
            ("only-global".to_string(), SessionScope::Global, false),
        ]
    );
}

// Windows rejects control characters (0x00-0x1F) in filenames, so a session
// file named with an ESC byte cannot exist there; the scenario is Unix-only.
#[test]
#[serial]
#[cfg(not(windows))]
fn session_list_rows_strip_terminal_escapes() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    write_session_file(
        &ctx,
        "evil\x1b[31mred",
        SessionScope::Global,
        "messages: []\n",
    );

    assert_eq!(
        ctx.session_list_rows(),
        vec![("evilred".to_string(), SessionScope::Global, false)]
    );
}

#[test]
fn session_labels_strip_terminal_escapes() {
    let label = session_delete_label("evil\x1b[31mred", SessionScope::Global);
    assert!(!label.contains('\x1b'));
    assert_eq!(label, "evilred (global)");
}

fn session_paths_of(captures: &[test_sink::Capture]) -> BTreeSet<String> {
    captures
        .iter()
        .map(|capture| capture.envs["COYOTE_SESSION_PATH"].clone())
        .collect()
}

#[test]
#[serial]
fn delete_session_at_fires_session_deleted_with_the_yaml_path() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-plain-w3c";
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));
    ctx.role = Some(Role::new("deleting-role", "Prompt"));
    write_session_file(&ctx, "doomed", SessionScope::Workspace, "messages: []\n");
    let path = ctx.session_file_for("doomed", SessionScope::Workspace);

    ctx.delete_session_at("doomed", SessionScope::Workspace)
        .unwrap();

    let captures = marker_captures(marker);
    assert_eq!(captures.len(), 1, "{captures:?}");
    assert_eq!(captures[0].event, HookEvent::SessionDeleted);
    assert_eq!(
        captures[0].envs["COYOTE_SESSION_PATH"],
        path.display().to_string()
    );
    assert_eq!(
        captures[0].envs.get("COYOTE_ROLE").map(String::as_str),
        Some("deleting-role")
    );
}

/// The uid root that goes with its last parent file is not announced
/// on its own: the one event names the session file.
#[test]
#[serial]
fn delete_session_at_fires_once_when_the_uid_root_goes_too() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-uid-r7m";
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));
    let uid = Uuid::new_v4();
    write_session_file(
        &ctx,
        "rooted",
        SessionScope::Workspace,
        &uid_session_body(uid),
    );
    let path = ctx.session_file_for("rooted", SessionScope::Workspace);
    let root = ChildSessionRoot::Uid(uid);
    root.ensure_dir(&retention_root_file(
        vec![std::fs::canonicalize(&path).unwrap()],
        Some(retention_time()),
    ))
    .unwrap();
    write_child(&root, "sess_coder_0123456789ab", retention_time());

    ctx.delete_session_at("rooted", SessionScope::Workspace)
        .unwrap();

    assert!(!root.dir().exists());
    let captures = marker_captures(marker);
    assert_eq!(captures.len(), 1, "{captures:?}");
    assert_eq!(
        captures[0].envs["COYOTE_SESSION_PATH"],
        path.display().to_string()
    );
}

#[test]
#[serial]
fn delete_session_at_fires_nothing_when_refused_or_failed() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-refused-k2p";
    let (mut ctx, path) = loaded_session_ctx("deleted-live");
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));

    assert!(
        ctx.delete_session_at("deleted-live", SessionScope::Workspace)
            .is_err()
    );
    assert!(
        ctx.delete_session_at("never-written", SessionScope::Workspace)
            .is_err()
    );

    assert!(path.is_file());
    assert!(marker_captures(marker).is_empty());
}

#[test]
#[serial]
fn delete_agent_data_selection_fires_session_deleted_once_per_session_file() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-agent-data-h5t";
    let (coder_dir, _) = agent_data_with_session("coder", "main.yaml", None);
    agent_data_with_session("coder", "proj/run.yaml", None);
    write(coder_dir.join("config.yaml"), "name: coder\n").unwrap();
    let (other_dir, _) = agent_data_with_session("other", "_/20260102-auto.yaml", None);
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));
    let names = ["coder".to_string(), "other".to_string()];

    ctx.delete_agent_data_selection(&paths::agents_data_dir(), &names)
        .unwrap();

    let captures = marker_captures(marker);
    assert_eq!(captures.len(), 3, "{captures:?}");
    let expected: BTreeSet<String> = [
        coder_dir.join(SESSIONS_DIR_NAME).join("main.yaml"),
        coder_dir
            .join(SESSIONS_DIR_NAME)
            .join("proj")
            .join("run.yaml"),
        other_dir
            .join(SESSIONS_DIR_NAME)
            .join("_")
            .join("20260102-auto.yaml"),
    ]
    .iter()
    .map(|path| path.display().to_string())
    .collect();
    assert_eq!(session_paths_of(&captures), expected);
}

#[cfg(unix)]
#[test]
#[serial]
fn delete_agent_data_selection_fires_nothing_for_symlinked_session_files() {
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-agent-link-z9q";
    let target = _config.path.join("linked-proj");
    create_dir_all(&target).unwrap();
    let yaml = target.join("x.yaml");
    write(&yaml, "messages: []\n").unwrap();
    let (agent_dir, _) = agent_data_with_session("coder", "main.yaml", None);
    let sessions = agent_dir.join(SESSIONS_DIR_NAME);
    std::os::unix::fs::symlink(&target, sessions.join("proj")).unwrap();
    std::os::unix::fs::symlink(&yaml, sessions.join("link.yaml")).unwrap();
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));

    ctx.delete_agent_data_selection(&paths::agents_data_dir(), &["coder".to_string()])
        .unwrap();

    assert!(yaml.is_file());
    let captures = marker_captures(marker);
    assert_eq!(
        session_paths_of(&captures),
        BTreeSet::from([sessions.join("main.yaml").display().to_string()])
    );
    assert_eq!(captures.len(), 1, "{captures:?}");
}

/// A session file unlinked before the batch fails is still announced:
/// the read-only `locked/` lets the walk through `sessions/` finish and
/// then stops the directory's removal, so `other` is never reached.
#[cfg(unix)]
#[test]
#[serial]
fn delete_agent_data_selection_fires_for_files_unlinked_before_a_failure() {
    use std::os::unix::fs::PermissionsExt;
    let _config = HelperConfigDirGuard::new();
    let _sink = test_sink::install();
    let marker = "sess-deleted-agent-partial-b4n";
    let (coder_dir, _) = agent_data_with_session("coder", "main.yaml", None);
    let (other_dir, other_root) = agent_data_with_session("other", "main.yaml", None);
    let locked = coder_dir.join("locked");
    create_dir_all(&locked).unwrap();
    write(locked.join("notes.txt"), "kept\n").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
    let _restore = crate::testing::RestoreMode(locked.clone(), 0o700);
    if crate::testing::mode_bits_are_ignored_in(&locked) {
        return;
    }
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.hooks = hooks_map_of(&["session.deleted"], marker));
    let names = ["coder".to_string(), "other".to_string()];

    let err = ctx
        .delete_agent_data_selection(&paths::agents_data_dir(), &names)
        .unwrap_err();

    assert!(
        format!("{err:#}").contains("Failed to delete agent-data"),
        "{err:#}"
    );
    let unlinked = coder_dir.join(SESSIONS_DIR_NAME).join("main.yaml");
    assert!(!unlinked.exists());
    assert!(
        other_dir
            .join(SESSIONS_DIR_NAME)
            .join("main.yaml")
            .is_file()
    );
    assert!(other_root.dir().is_dir());
    let captures = marker_captures(marker);
    assert_eq!(captures.len(), 1, "{captures:?}");
    assert_eq!(
        captures[0].envs["COYOTE_SESSION_PATH"],
        unlinked.display().to_string()
    );
}
