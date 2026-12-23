use super::*;
use crate::function::FunctionDeclaration;
use crate::source_scan;
use std::path::Path;

fn parsed(rest: &str, verb: &str, reach: &str, flags: &[&str]) -> Result<Option<SteeringArgs>> {
    parse_steering_args(Some(rest), verb, reach, flags)
}

#[test]
fn steering_arguments_take_the_reach_word_a_target_and_the_verbs_own_flags() {
    let hash = "ab".repeat(16);
    assert_eq!(
        parse_steering_args(None, "grant", "user", &[]).unwrap(),
        None
    );
    assert_eq!(parsed("user", "grant", "user", &[]).unwrap(), None);
    assert_eq!(
        parsed(
            &format!("user {hash} --max-per-hour 0"),
            "grant",
            "user",
            &[MAX_PER_HOUR]
        )
        .unwrap(),
        Some(SteeringArgs {
            target: hash.clone(),
            max_per_hour: Some(0),
            this_session: false,
        })
    );
    assert_eq!(
        parsed(
            &format!("session --this-session {hash}"),
            "exclude",
            "session",
            &[THIS_SESSION]
        )
        .unwrap(),
        Some(SteeringArgs {
            target: hash.clone(),
            max_per_hour: None,
            this_session: true,
        })
    );

    let refused = |rest: &str, verb: &str, reach: &str, flags: &[&str]| {
        parsed(rest, verb, reach, flags).unwrap_err().to_string()
    };
    let err = refused(&format!("session {hash}"), "grant", "user", &[MAX_PER_HOUR]);
    assert!(err.starts_with("Unexpected 'session'."), "{err}");
    let err = refused(
        &format!("user {hash} --yes"),
        "grant",
        "user",
        &[MAX_PER_HOUR],
    );
    assert!(err.starts_with("Unexpected '--yes'."), "{err}");
    let err = refused(&format!("user {hash} {hash}"), "revoke", "user", &[]);
    assert!(err.starts_with(&format!("Unexpected '{hash}'.")), "{err}");
    let err = refused(
        &format!("session {hash} --this-session"),
        "include",
        "session",
        &[],
    );
    assert!(err.starts_with("Unexpected '--this-session'."), "{err}");
    let err = refused(
        &format!("user {hash} --max-per-hour six"),
        "grant",
        "user",
        &[MAX_PER_HOUR],
    );
    assert!(err.starts_with("'six' is not a whole number"), "{err}");
    let err = refused(
        &format!("user {hash} --max-per-hour -1"),
        "grant",
        "user",
        &[MAX_PER_HOUR],
    );
    assert!(err.starts_with("'-1' is not a whole number"), "{err}");
    let err = refused(
        &format!("user {hash} --max-per-hour"),
        "grant",
        "user",
        &[MAX_PER_HOUR],
    );
    assert!(err.starts_with("'--max-per-hour' needs a value."), "{err}");
}

#[test]
fn a_bound_reads_as_the_grants_own_or_your_default() {
    let grant = |max_per_hour| SteeringGrant {
        granted_at: SystemTime::UNIX_EPOCH,
        max_per_hour,
    };
    assert_eq!(bound_text(&grant(Some(3)), 6), "3 per hour");
    assert_eq!(bound_text(&grant(Some(0)), 6), "unlimited");
    assert_eq!(bound_text(&grant(None), 6), "6 per hour (your default)");
    assert_eq!(bound_text(&grant(None), 0), "unlimited (your default)");
}

/// Every tool a model can be offered, as declared in process.
fn declared_tools() -> Vec<FunctionDeclaration> {
    use crate::function::{
        agents, envoy_refuse, jobs, memory, mesh, rag_query, skill, todo, user_interaction,
    };
    [
        mesh::mesh_function_declarations(),
        agents::escalation_function_declarations(),
        agents::agent_function_declarations(),
        agents::teammate_function_declarations(),
        user_interaction::user_interaction_function_declarations(),
        rag_query::rag_query_function_declarations(),
        memory::memory_function_declarations(),
        skill::skill_function_declarations(),
        todo::todo_function_declarations(),
        jobs::job_function_declarations(),
        vec![envoy_refuse::envoy_refuse_function_declaration()],
    ]
    .concat()
}

/// Steering is the owner's alone to give or shape: no tool a model can call names it, so
/// none can grant, revoke, exclude or include.
#[test]
fn no_model_callable_tool_reaches_steering() {
    let tools = declared_tools();
    assert!(
        tools.iter().any(|tool| tool
            .name
            .starts_with(crate::function::mesh::MESH_FUNCTION_PREFIX)),
        "the mesh tools were enumerated"
    );
    for tool in &tools {
        let declared = serde_json::to_string(tool).unwrap().to_ascii_lowercase();
        assert!(
            !declared.contains("steer"),
            "{} speaks of steering: {declared}",
            tool.name
        );
    }
}

/// Every production call of a method in `writers` from a file `allowed` refuses, as
/// `path:line: method`; the steering verbs must call each of them.
fn writer_calls_outside(writers: &[&str], allowed: impl Fn(&str) -> bool) -> Vec<String> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut callers = Vec::new();
    let mut read = 0;
    for path in source_scan::rust_files(&[&root.join("src")]) {
        let shown = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        for (at, line) in source_scan::production_code(&path).iter().enumerate() {
            read += 1;
            for writer in writers {
                if line.contains(&format!(".{writer}(")) && !allowed(&shown) {
                    callers.push(format!("{shown}:{}: {writer}", at + 1));
                }
            }
        }
    }
    assert!(read > 10_000, "the scan read only {read} lines");
    let steering = source_scan::production_code(&root.join("src/repl/mesh/steering.rs")).join("\n");
    for writer in writers {
        assert!(
            steering.contains(&format!(".{writer}(")),
            "the verbs call {writer}"
        );
    }
    callers
}

/// The steering writers of the trust store have no production caller outside the store
/// and these verbs, so only the owner's own commands change a grant or an exclusion.
#[test]
fn only_the_steering_verbs_call_the_steering_writers() {
    let callers = writer_calls_outside(
        &[
            "grant_steering",
            "revoke_steering",
            "exclude_destination",
            "include_destination",
        ],
        |path| path.starts_with("src/mesh/trust/") || path == "src/repl/mesh/steering.rs",
    );
    assert!(callers.is_empty(), "{}", callers.join("\n"));
}

/// A session's steering settings change only through these verbs, so no tool or other
/// command turns its switch, its autonomous turns or its exclusions.
#[test]
fn only_the_steering_verbs_write_a_sessions_steering() {
    let callers = writer_calls_outside(&["update_session_steering"], |path| {
        path.starts_with("src/config/") || path == "src/repl/mesh/steering.rs"
    });
    assert!(callers.is_empty(), "{}", callers.join("\n"));
}
