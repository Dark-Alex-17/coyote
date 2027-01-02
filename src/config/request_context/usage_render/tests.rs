use super::*;
use crate::client::{Model, ModelData, TokenUsage, UsageEstimate};
use crate::config::agent::AgentConfig;
use crate::config::mcp_tool_policy::{LayerSource, ToolFilter};
use crate::config::request_context::RequestContext;
use crate::config::request_context::test_support::{
    HelperConfigDirGuard, assert_a_share_warning_is_due, complete_turn, create_test_ctx,
    default_app_state, ledger_lines, loaded_session_ctx, mcp_app_state, priced_model, run_async,
    share_warning_state, test_decl, usage_call, windowed_model, write_global_memory_store,
};
use crate::config::session::{Session, SystemPromptSplit};
use crate::config::tool_scope::test_fixtures::{FixtureServer, fixture_runtime};
use crate::config::usage_ledger::UsagePurpose;
use crate::config::{
    Agent, AppConfig, LEFT_PROMPT, Role, RoleLike, UiMode, WorkingMode, memory, paths,
};
use crate::events::{Event, Origin};
use crate::supervisor::mailbox::Inbox;
use crate::testing::TestConfigDirGuard;
use crate::utils::render_prompt;
use serial_test::serial;
use std::collections::HashMap;
use std::fs::{create_dir_all, read_to_string, write};
use std::path::PathBuf;
use std::sync::Arc;

#[test]
fn sysinfo_appends_mesh_section_after_the_flat_rows() {
    let ctx = create_test_ctx();
    let app = ctx.app.config.clone();

    let info = ctx.sysinfo(&app).unwrap();

    let (flat, mesh) = info.split_once("\nmesh:\n").expect("mesh: header present");
    assert!(flat.contains("function_calling_support"), "{flat}");
    assert!(
        mesh.starts_with("  enabled                               false\n"),
        "{mesh}"
    );
    assert!(
        mesh.contains("  rnsd.instance                         default\n"),
        "{mesh}"
    );
    assert!(!mesh.contains("interfaces["), "{mesh}");
}

#[test]
fn token_usage_log_line_reports_every_bucket_and_the_cache_hit_rate() {
    let usage = TokenUsage {
        input_tokens: Some(100),
        output_tokens: Some(50),
        cache_creation_input_tokens: Some(300),
        cache_read_input_tokens: Some(1_600),
        cache_creation_1h_input_tokens: Some(200),
    };
    assert_eq!(
        token_usage_log_line("root", "claude:sonnet", &usage, Some(0.012_34)),
        "token-usage: agent=root model=claude:sonnet prompt=2000 input=100 cache_read=1600 cache_write_5m=100 cache_write_1h=200 output=50 cache_hit=80.0% cost=$0.0123"
    );
}

#[test]
fn token_usage_log_line_flags_a_cache_miss_on_a_cacheable_prompt() {
    let usage = TokenUsage {
        input_tokens: Some(4),
        output_tokens: Some(1),
        cache_creation_input_tokens: Some(1_020),
        cache_creation_1h_input_tokens: Some(1_020),
        ..Default::default()
    };
    assert_eq!(
        token_usage_log_line("agent_1", "m", &usage, None),
        "token-usage: agent=agent_1 model=m prompt=1024 input=4 cache_read=0 cache_write_5m=0 cache_write_1h=1020 output=1 cache_hit=0.0% cost=unpriced cache_miss"
    );

    let short = TokenUsage {
        cache_creation_input_tokens: Some(1_023),
        ..Default::default()
    };
    assert!(!token_usage_log_line("root", "m", &short, None).ends_with("cache_miss"));
    assert_eq!(
        token_usage_log_line("root", "m", &TokenUsage::default(), Some(0.0)),
        "token-usage: agent=root model=m prompt=0 input=0 cache_read=0 cache_write_5m=0 cache_write_1h=0 output=0 cache_hit=0.0% cost=$0.0000"
    );
}

#[test]
fn generate_prompt_context_emits_token_usage_vars() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(120),
            output_tokens: Some(8),
            cache_creation_input_tokens: None,
            cache_read_input_tokens: Some(100),
            cache_creation_1h_input_tokens: None,
        }),
        &priced_model(),
    );
    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(30),
            output_tokens: Some(2),
            cache_creation_input_tokens: Some(40),
            cache_read_input_tokens: None,
            cache_creation_1h_input_tokens: None,
        }),
        &priced_model(),
    );

    let app = ctx.app.config.clone();
    let vars = ctx.generate_prompt_context(&app);

    assert_eq!(
        vars.get("last_input_tokens").map(String::as_str),
        Some("30")
    );
    assert_eq!(
        vars.get("last_output_tokens").map(String::as_str),
        Some("2")
    );
    assert_eq!(
        vars.get("last_cache_creation_tokens").map(String::as_str),
        Some("40")
    );
    assert!(!vars.contains_key("last_cache_read_tokens"));
    assert_eq!(
        vars.get("total_input_tokens").map(String::as_str),
        Some("150")
    );
    assert_eq!(
        vars.get("total_output_tokens").map(String::as_str),
        Some("10")
    );
    assert_eq!(
        vars.get("total_cache_read_tokens").map(String::as_str),
        Some("100")
    );
    assert_eq!(
        vars.get("total_cache_creation_tokens").map(String::as_str),
        Some("40")
    );
    // 30×10 + 2×100 + 40×20 per 1M = 0.0013; first call adds 0.0021.
    assert_eq!(vars.get("last_cost").map(String::as_str), Some("0.0013"));
    assert_eq!(vars.get("total_cost").map(String::as_str), Some("0.0034"));
}

#[test]
fn generate_prompt_context_omits_token_usage_vars_when_provider_reports_none() {
    let mut ctx = create_test_ctx();
    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(1),
            ..Default::default()
        }),
        &priced_model(),
    );
    ctx.record_token_usage(None, &priced_model());

    let app = ctx.app.config.clone();
    let vars = ctx.generate_prompt_context(&app);
    assert!(!vars.contains_key("last_input_tokens"));
    assert!(!vars.contains_key("total_input_tokens"));
    assert!(!vars.contains_key("last_cost"));
    assert!(!vars.contains_key("total_cost"));
}

#[test]
fn record_token_usage_keeps_last_prompt_tokens_across_failed_requests() {
    let mut ctx = create_test_ctx();
    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(5),
            cache_creation_input_tokens: Some(40),
            cache_read_input_tokens: Some(60),
            cache_creation_1h_input_tokens: None,
        }),
        &priced_model(),
    );

    assert_eq!(ctx.last_prompt_token_usage, Some(200));

    // A request that fails before the provider reports usage records
    // `None`: the display field is clobbered by design, but the safety
    // valve's measurement must survive.
    ctx.record_token_usage(None, &priced_model());

    assert!(ctx.last_token_usage.is_none());
    assert_eq!(ctx.last_prompt_token_usage, Some(200));
}

#[test]
fn record_token_usage_feeds_the_run_usage_accumulator() {
    let mut ctx = create_test_ctx();
    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(120),
            output_tokens: Some(8),
            cache_creation_input_tokens: None,
            cache_read_input_tokens: Some(100),
            cache_creation_1h_input_tokens: None,
        }),
        &priced_model(),
    );
    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(30),
            output_tokens: Some(2),
            cache_creation_input_tokens: Some(40),
            cache_read_input_tokens: None,
            cache_creation_1h_input_tokens: None,
        }),
        &priced_model(),
    );
    ctx.record_token_usage(None, &priced_model());

    let snapshot = ctx.run_usage.snapshot();
    assert_eq!(
        snapshot.tokens,
        TokenUsage {
            input_tokens: Some(150),
            output_tokens: Some(10),
            cache_creation_input_tokens: Some(40),
            cache_read_input_tokens: Some(100),
            cache_creation_1h_input_tokens: None,
        }
    );
    assert_eq!(snapshot.total_tokens(), 300);
    // 0.0021 from the first call plus 0.0013 from the second.
    assert!((snapshot.cost_usd.unwrap() - 0.0034).abs() < 1e-9);
    assert_eq!(snapshot.calls, 2);
    assert_eq!(snapshot.unpriced_calls, 0);
}

#[test]
fn record_token_usage_counts_unpriced_calls_in_run_usage() {
    let mut ctx = create_test_ctx();
    let unpriced = Model::from_config("provider", &[ModelData::new("test")]).remove(0);
    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(5),
            ..Default::default()
        }),
        &unpriced,
    );

    let snapshot = ctx.run_usage.snapshot();
    assert_eq!(snapshot.cost_usd, None);
    assert_eq!(snapshot.calls, 1);
    assert_eq!(snapshot.unpriced_calls, 1);
    assert_eq!(snapshot.tokens.input_tokens, Some(5));
}

#[test]
#[serial]
fn record_token_usage_appends_each_call_to_the_usage_ledger_unless_dry_run() {
    let guard = TestConfigDirGuard::new("usage-ledger");
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.usage_ledger = true);
    ctx.session = Some(Session::default());
    let mut child = RequestContext::new_for_child(
        Arc::clone(&ctx.app),
        &ctx,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );

    ctx.record_token_usage(Some(usage_call(0)), &priced_model());
    child.record_token_usage(Some(usage_call(40)), &priced_model());
    ctx.record_token_usage(None, &priced_model());
    ctx.update_app_config(|app| app.dry_run = true);
    ctx.record_token_usage(Some(usage_call(0)), &priced_model());

    let files: Vec<PathBuf> = std::fs::read_dir(guard.cache_root().join("usage"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let lines: Vec<serde_json::Value> = std::fs::read_to_string(&files[0])
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["label"], "root");
    assert_eq!(lines[0]["agent_id"], serde_json::Value::Null);
    assert_eq!(lines[0]["model"], priced_model().id());
    assert_eq!(lines[0]["input"], 100);
    assert!(
        lines[0]["cost_usd"]
            .as_f64()
            .is_some_and(|cost| (cost - 0.002).abs() < 1e-12)
    );
    assert_eq!(lines[1]["label"], "agent_test_1");
    assert_eq!(lines[1]["agent_id"], "agent_test_1");
    assert_eq!(lines[1]["cache_read"], 40);
}

#[test]
#[serial]
fn usage_ledger_line_names_the_session_agent_and_graph_node_it_ran_under() {
    let guard = TestConfigDirGuard::new("usage-ledger-context");
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.usage_ledger = true);
    let mut session = Session::default();
    session.set_name("ledger-session".to_string());
    ctx.session = Some(session);
    ctx.agent = Some(Agent::test_new(AgentConfig {
        name: "ledger-agent".to_string(),
        ..AgentConfig::default()
    }));
    ctx.graph_node = Some("plan".to_string());

    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(100),
            output_tokens: Some(10),
            cache_read_input_tokens: Some(40),
            cache_creation_input_tokens: Some(50),
            ..Default::default()
        }),
        &priced_model(),
    );

    let files: Vec<PathBuf> = std::fs::read_dir(guard.cache_root().join("usage"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let contents = std::fs::read_to_string(&files[0]).unwrap();
    let lines: Vec<&str> = contents.lines().collect();
    assert_eq!(lines.len(), 1, "{lines:?}");
    let line: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(line["session"], "ledger-session");
    assert_eq!(line["agent"], "ledger-agent");
    assert_eq!(line["node"], "plan");
    assert_eq!(line["pid"], std::process::id());
    assert_eq!(line["model"], priced_model().id());
    assert_eq!(line["input"], 100);
    assert_eq!(line["output"], 10);
    assert_eq!(line["cache_read"], 40);
    assert_eq!(line["cache_write_5m"], 50);
    assert_eq!(line["cache_write_1h"], 0);
    assert!(
        line["cost_usd"]
            .as_f64()
            .is_some_and(|cost| (cost - 0.00304).abs() < 1e-12),
        "{line}"
    );
}

#[test]
#[serial]
fn a_side_call_adds_to_the_session_cost_and_ledger_without_counting_as_a_turn() {
    let guard = TestConfigDirGuard::new("usage-ledger-side-call");
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.usage_ledger = true);
    ctx.session = Some(Session::default());
    ctx.last_prompt_token_usage = Some(123);
    let calls_before = ctx.run_stats.snapshot().model_calls;
    let window_before = format!("{:?}", ctx.cache_hit_window);

    ctx.record_side_call_usage(
        UsagePurpose::Autoname,
        &priced_model(),
        Some(usage_call(0)),
        UsageEstimate::default(),
    );

    let session = ctx.session.as_ref().unwrap();
    // 100 input at 10/M plus 10 output at 100/M.
    assert!((session.cost() - 0.002).abs() < 1e-12, "{}", session.cost());
    assert_eq!(session.token_usage().input_tokens, Some(100));
    assert_eq!(ctx.last_prompt_token_usage, Some(123));
    assert!(ctx.last_token_usage.is_none());
    assert_eq!(format!("{:?}", ctx.cache_hit_window), window_before);
    assert_eq!(ctx.run_stats.snapshot().model_calls, calls_before);
    let lines = ledger_lines(&guard);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["label"], "autoname");
    assert_eq!(lines[0]["estimated"], false);
    assert_eq!(lines[0]["input"], 100);
}

#[test]
#[serial]
fn an_estimated_prompt_moves_neither_the_prompt_reading_nor_the_cache_window() {
    let guard = TestConfigDirGuard::new("usage-ledger-estimated");
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.usage_ledger = true);
    ctx.last_prompt_token_usage = Some(123);
    let window_before = format!("{:?}", ctx.cache_hit_window);

    ctx.record_token_usage_estimated(
        Some(usage_call(0)),
        &priced_model(),
        UsageEstimate {
            prompt: true,
            output: true,
        },
    );

    assert_eq!(ctx.last_prompt_token_usage, Some(123));
    assert_eq!(format!("{:?}", ctx.cache_hit_window), window_before);
    assert_eq!(ctx.last_token_usage, Some(usage_call(0)));
    let lines = ledger_lines(&guard);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(lines[0]["label"], "root");
    assert_eq!(lines[0]["estimated"], true);

    ctx.record_token_usage_estimated(
        Some(usage_call(0)),
        &priced_model(),
        UsageEstimate {
            prompt: false,
            output: true,
        },
    );
    assert_eq!(ctx.last_prompt_token_usage, Some(100));
    assert_ne!(format!("{:?}", ctx.cache_hit_window), window_before);
}

#[test]
fn a_free_call_is_priced_and_a_call_without_prices_is_unpriced() {
    let mut free = ModelData::new("free");
    free.input_price = Some(0.0);
    free.output_price = Some(0.0);
    let free = Model::from_config("provider", &[free]).remove(0);
    let unpriced = Model::from_config("provider", &[ModelData::new("unpriced")]).remove(0);
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());

    ctx.record_token_usage(Some(usage_call(0)), &free);
    ctx.record_token_usage(Some(usage_call(0)), &unpriced);

    let by_model = ctx.session.as_ref().unwrap().usage_by_model();
    assert_eq!(by_model[&free.id()].unpriced_calls, 0);
    assert_eq!(by_model[&unpriced.id()].unpriced_calls, 1);
    let run = ctx.run_usage.snapshot();
    assert_eq!((run.calls, run.unpriced_calls), (2, 1));
    assert_eq!(run.cost_usd, Some(0.0));
    assert!(
        ctx.cost_report()
            .contains("+? = 1 call(s) had no catalog price")
    );
}

#[test]
fn generate_prompt_context_omits_costs_that_render_as_zero() {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    // 1 input token at $10/1M is 0.00001, which formats to "0.0000".
    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(1),
            ..Default::default()
        }),
        &priced_model(),
    );

    let app = ctx.app.config.clone();
    let vars = ctx.generate_prompt_context(&app);
    assert_eq!(vars.get("last_input_tokens").map(String::as_str), Some("1"));
    assert!(!vars.contains_key("last_cost"));
    assert!(!vars.contains_key("total_cost"));
}

#[test]
#[serial]
fn record_token_usage_publishes_the_rendered_right_prompt_on_every_call() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.right_prompt = Some("usage-probe-x7x".into()));
    let recording = crate::events::RecordingSink::install();

    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(1),
            ..Default::default()
        }),
        &priced_model(),
    );
    ctx.record_token_usage(None, &priced_model());

    let published: Vec<(String, Origin)> = recording
        .drain()
        .into_iter()
        .filter_map(|event| match event {
            Event::UsageUpdated {
                right_prompt,
                origin,
            } if right_prompt.contains("usage-probe-x7x") => Some((right_prompt, origin)),
            _ => None,
        })
        .collect();
    assert_eq!(published.len(), 2, "{published:?}");
    assert!(
        published
            .iter()
            .all(|(_, origin)| *origin == Origin::from(&ctx)),
        "{published:?}"
    );
}

#[test]
#[serial]
fn record_token_usage_publishes_nothing_for_a_child_context() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.right_prompt = Some("usage-probe-x7x".into()));
    ctx.self_agent_id = Some("agent-usage-x7x".into());
    let recording = crate::events::RecordingSink::install();

    ctx.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(1),
            ..Default::default()
        }),
        &priced_model(),
    );
    ctx.record_token_usage(None, &priced_model());

    let published = recording.drain().into_iter().any(|event| {
        matches!(
            event,
            Event::UsageUpdated { right_prompt, .. } if right_prompt.contains("usage-probe-x7x")
        )
    });
    assert!(!published);
    assert!(ctx.last_prompt_token_usage.is_some());
}

#[test]
#[serial]
fn record_token_usage_publishes_nothing_for_a_graph_branch() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.right_prompt = Some("usage-probe-x7x".into()));
    let mut branch = ctx.fork_for_branch();
    assert!(!branch.persists_session);
    let recording = crate::events::RecordingSink::install();

    branch.record_token_usage(
        Some(TokenUsage {
            input_tokens: Some(1),
            ..Default::default()
        }),
        &priced_model(),
    );

    let published = recording.drain().into_iter().any(|event| {
        matches!(
            event,
            Event::UsageUpdated { right_prompt, .. } if right_prompt.contains("usage-probe-x7x")
        )
    });
    assert!(!published);
    assert!(branch.last_prompt_token_usage.is_some());
}

fn root_with_run_stats() -> RequestContext {
    let mut ctx = create_test_ctx();
    ctx.session = Some(Session::default());
    ctx.begin_run_stats();
    ctx
}

#[test]
fn root_own_usage_stays_out_of_descendants() {
    let mut ctx = root_with_run_stats();
    ctx.record_token_usage(Some(usage_call(0)), &priced_model());
    ctx.record_token_usage(Some(usage_call(0)), &priced_model());

    assert!(ctx.run_stats.descendants().is_empty());
    let session = ctx.session.as_ref().unwrap();
    let by_model = &session.usage_by_model()[&priced_model().id()];
    assert_eq!(by_model.calls, 2);
    assert_eq!(&by_model.tokens, session.token_usage());
    assert!((by_model.cost_usd - session.cost()).abs() < 1e-12);
    assert!((session.cost() - 0.004).abs() < 1e-12);
}

#[test]
fn descendant_usage_of_a_child_a_two_branch_fork_and_a_map_sums_into_the_root_session() {
    let mut ctx = root_with_run_stats();
    let model = priced_model();
    ctx.record_token_usage(Some(usage_call(0)), &model);
    let own_tokens = ctx.session.as_ref().unwrap().token_usage().clone();
    let own_cost = ctx.session.as_ref().unwrap().cost();

    let mut child = RequestContext::new_for_child(
        Arc::clone(&ctx.app),
        &ctx,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );
    for _ in 0..3 {
        child.record_token_usage(Some(usage_call(50)), &model);
    }
    for node in ["left", "right"] {
        let mut branch = ctx.fork_for_branch();
        branch.graph_node = Some(node.to_string());
        branch.record_token_usage(Some(usage_call(20)), &model);
    }
    for _ in 0..2 {
        let mut item = ctx.fork_for_branch();
        item.record_token_usage(Some(usage_call(0)), &model);
    }

    ctx.absorb_descendant_usage();

    let session = ctx.session.as_ref().unwrap();
    assert_eq!(session.token_usage(), &own_tokens);
    assert_eq!(session.cost(), own_cost);
    let descendants = session.descendants();
    let total = descendants.total();
    assert_eq!(total.calls, 7);
    assert_eq!(total.tokens.input_tokens, Some(700));
    assert_eq!(total.tokens.output_tokens, Some(70));
    assert_eq!(total.tokens.cache_read_input_tokens, Some(190));
    assert!((total.cost_usd - 7.0 * 0.002 - 190.0 / 1_000_000.0).abs() < 1e-12);
    let calls: Vec<(&str, u64)> = descendants
        .by_agent()
        .iter()
        .map(|(agent, entry)| (agent.as_str(), entry.calls))
        .collect();
    assert_eq!(
        calls,
        [
            ("agent_test_1", 3),
            ("left", 1),
            ("right", 1),
            ("branch", 2)
        ]
    );
    assert_eq!(descendants.by_model()[&model.id()], total);
    assert!(ctx.run_stats.descendants().is_empty());
}

#[test]
fn descendant_usage_reaches_a_bootstrapped_root_without_begin_run_stats() {
    let mut ctx = RequestContext::bootstrap(default_app_state(), WorkingMode::Cmd, true)
        .expect("an empty model_id with info_flag bootstraps on the default model");
    ctx.session = Some(Session::default());
    let mut child = RequestContext::new_for_child(
        Arc::clone(&ctx.app),
        &ctx,
        1,
        Arc::new(Inbox::new()),
        "agent_test_1".to_string(),
    );
    child.record_token_usage(Some(usage_call(0)), &priced_model());

    ctx.absorb_descendant_usage();

    let descendants = ctx.session.as_ref().unwrap().descendants();
    assert_eq!(descendants.by_agent()["agent_test_1"].calls, 1);
}

#[test]
fn isolated_macro_usage_is_descendant_usage() {
    let mut ctx = root_with_run_stats();
    ctx.macro_flag = true;
    ctx.record_token_usage(Some(usage_call(0)), &priced_model());

    let ledger = ctx.run_stats.descendants();
    assert_eq!(ledger.by_agent()["macro"].calls, 1);
    ctx.absorb_descendant_usage();
    assert!(
        !ctx.run_stats.descendants().is_empty(),
        "only the root drains the shared ledger"
    );
}

#[test]
fn descendant_cost_report_counts_usage_not_yet_absorbed() {
    let mut ctx = root_with_run_stats();
    ctx.record_token_usage(Some(usage_call(0)), &priced_model());
    let mut branch = ctx.fork_for_branch();
    branch.graph_node = Some("left".to_string());
    branch.record_token_usage(Some(usage_call(0)), &priced_model());

    let report = ctx.cost_report();

    assert!(report.starts_with("Cost of this session\n"), "{report}");
    assert!(report.contains("\nchildren      1    100"), "{report}");
    assert!(report.contains("\ntotal         2    200"), "{report}");
    assert!(report.contains("\nleft "), "{report}");
}

#[test]
fn descendant_cost_report_without_a_session_shows_the_run_unpersisted() {
    let mut ctx = create_test_ctx();
    ctx.begin_run_stats();
    ctx.record_token_usage(Some(usage_call(0)), &priced_model());

    let report = ctx.cost_report();

    assert!(
        report.starts_with("Cost of this run (not persisted)\n"),
        "{report}"
    );
    assert!(report.contains("\nown           1    100"), "{report}");
}

#[test]
fn log_token_usage_flag_selects_info() {
    let mut app = AppConfig::default();
    assert_eq!(token_usage_log_level(&app), log::Level::Debug);
    app.log_token_usage = true;
    assert_eq!(token_usage_log_level(&app), log::Level::Info);
}

#[test]
#[serial]
fn low_cache_hit_warns_once_at_the_root_and_forks_start_their_own_window() {
    let mut ctx = root_with_run_stats();
    let recording = crate::events::RecordingSink::install();
    let low_hit = TokenUsage {
        input_tokens: Some(7_000),
        cache_read_input_tokens: Some(3_000),
        ..Default::default()
    };
    for _ in 0..20 {
        ctx.record_token_usage(Some(low_hit.clone()), &priced_model());
    }

    let warnings = recording
        .drain()
        .into_iter()
        .filter(|event| {
            matches!(event, Event::Notice { text, .. } if text.contains("prompt-cache hit rate is 30%"))
        })
        .count();
    assert_eq!(warnings, 1);
    let mut fork = ctx.fork_for_branch();
    let fresh = (0..12)
        .filter_map(|_| {
            fork.cache_hit_window
                .observe(&low_hit, CACHE_MISS_MIN_PROMPT_TOKENS, 0.6)
        })
        .count();
    assert_eq!(fresh, 1);
}

#[test]
fn generate_prompt_context_counts_pending_images() {
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    assert!(!ctx.generate_prompt_context(&app).contains_key("images"));

    ctx.pending_images = vec!["/tmp/a.png".into(), "/tmp/b.png".into()];
    let vars = ctx.generate_prompt_context(&app);
    assert_eq!(vars.get("images").map(String::as_str), Some("2"));
}

/// The context part of the default left prompt rendered with highlight
/// off: the model and its `)` cut from the front, the closing `)` or
/// `>` from the back, and the bare `>` and `@` the REPL joins with
/// spaced out.
fn repl_context(vars: &HashMap<&str, String>) -> String {
    let mut vars = vars.clone();
    vars.insert("model", "m".to_string());
    let rendered = render_prompt(LEFT_PROMPT, &vars);
    let context = rendered
        .strip_prefix("m)")
        .unwrap()
        .strip_suffix(' ')
        .unwrap();
    let context = context
        .strip_suffix(')')
        .or_else(|| context.strip_suffix('>'))
        .unwrap();
    context
        .trim_end_matches('>')
        .replace('>', " > ")
        .replace('@', " @")
        .trim_start()
        .to_string()
}

#[test]
fn context_label_matches_the_repl_left_prompt_without_the_model() {
    let cases = [
        (vec![], None),
        (vec![("agent", "architect")], Some("architect")),
        (vec![("session", "coyote-tui")], Some("coyote-tui")),
        (
            vec![("agent", "architect"), ("session", "coyote-tui")],
            Some("architect > coyote-tui"),
        ),
        (vec![("role", "coder")], Some("coder")),
        (
            vec![("session", "coyote-tui"), ("role", "coder")],
            Some("coyote-tui/coder"),
        ),
        (
            vec![
                ("agent", "architect"),
                ("session", "coyote-tui"),
                ("rag", "docs"),
            ],
            Some("architect > coyote-tui @docs"),
        ),
    ];
    for (pairs, expected) in cases {
        let vars: HashMap<&str, String> =
            pairs.iter().map(|(k, v)| (*k, (*v).to_string())).collect();
        let label = context_label(&vars);
        assert_eq!(label.as_deref(), expected, "{pairs:?}");
        assert_eq!(label.unwrap_or_default(), repl_context(&vars), "{pairs:?}");
    }
}

#[test]
fn context_label_reads_the_context_s_own_variables() {
    let mut ctx = create_test_ctx();
    let app = ctx.app.config.clone();
    assert_eq!(ctx.context_label(&app), None);
    let mut session = Session::default();
    session.set_name("coyote-tui".to_string());
    ctx.session = Some(session);
    assert_eq!(ctx.context_label(&app).as_deref(), Some("coyote-tui"));
}

#[test]
#[serial]
fn sysinfo_reports_the_configured_ui() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = RequestContext::new(default_app_state(), WorkingMode::Cmd);
    let ui_row = |ctx: &RequestContext| {
        let info = ctx.sysinfo(&ctx.app.config).unwrap();
        info.lines()
            .find(|line| line.split_whitespace().next() == Some("ui"))
            .unwrap_or_else(|| panic!("ui row missing from:\n{info}"))
            .to_string()
    };
    assert!(ui_row(&ctx).ends_with("null"), "{}", ui_row(&ctx));
    ctx.update_app_config(|app| app.ui = Some(UiMode::Repl));
    assert!(ui_row(&ctx).ends_with("repl"), "{}", ui_row(&ctx));
    ctx.update_app_config(|app| app.ui = Some(UiMode::Tui));
    assert!(ui_row(&ctx).ends_with("tui"), "{}", ui_row(&ctx));
}

#[test]
#[serial]
fn memory_info_with_a_role_does_not_store_split_or_warn() {
    let _guard = HelperConfigDirGuard::new();
    write_global_memory_store();
    let mut ctx = create_test_ctx();
    let mut role = Role::new("windowed", "prompt");
    role.set_model(windowed_model(100));
    ctx.role = Some(role);
    let app = ctx.app.config.clone();
    assert_a_share_warning_is_due(&ctx, &app);
    let before = share_warning_state(&ctx);
    assert_eq!(before.2, None);

    ctx.info(&app).unwrap();

    assert_eq!(share_warning_state(&ctx), before);
}

#[test]
#[serial]
fn memory_info_without_session_role_agent_or_rag_does_not_store_split_or_warn() {
    let _guard = HelperConfigDirGuard::new();
    let index = paths::global_memory_index_file();
    create_dir_all(index.parent().unwrap()).unwrap();
    write(index, "# Memory\n- the user prefers terse answers\n").unwrap();
    let mut ctx = create_test_ctx();
    ctx.model = windowed_model(100);
    assert!(ctx.session.is_none());
    assert!(ctx.role.is_none());
    assert!(ctx.agent.is_none());
    assert!(ctx.rag.is_none());
    let app = ctx.app.config.clone();
    assert_a_share_warning_is_due(&ctx, &app);
    let before = share_warning_state(&ctx);
    assert_eq!(before.2, None);

    let info = ctx.info(&app).unwrap();

    assert_eq!(share_warning_state(&ctx), before);
    assert!(
        info.lines()
            .any(|line| line.starts_with("system_prompt_share ") && line.ends_with("% of 100")),
        "{info}"
    );
}

#[test]
#[serial]
fn memory_info_with_a_session_does_not_store_split_or_warn() {
    let _guard = HelperConfigDirGuard::new();
    write_global_memory_store();
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_model(windowed_model(100));
    ctx.session = Some(session);
    *ctx.system_prompt_split.lock() = Some(SystemPromptSplit {
        role_tokens: 1,
        memory_tokens: 2,
        instructions_tokens: 3,
        truncated: None,
    });
    let app = ctx.app.config.clone();
    assert_a_share_warning_is_due(&ctx, &app);
    let before = share_warning_state(&ctx);

    ctx.info(&app).unwrap();

    assert_eq!(share_warning_state(&ctx), before);
}

#[test]
#[serial]
fn memory_session_info_renders_n_a_before_a_split_exists() {
    let _guard = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_model(windowed_model(20_000));
    ctx.session = Some(session);
    let app = ctx.app.config.clone();

    let info = ctx.info(&app).unwrap();

    assert!(
        info.contains("  system_prompt_role_tokens: n/a\n"),
        "{info}"
    );
    assert!(info.contains("  system_prompt_share: n/a\n"), "{info}");
}

#[test]
fn todo_info_returns_empty_message_when_list_is_empty() {
    let mut ctx = create_test_ctx();

    ctx.update_app_config(|app| app.auto_continue = true);

    let info = ctx.todo_info().unwrap();
    assert!(
        info.contains("No todos in the running list"),
        "expected 'No todos' message, got: {info}"
    );
}

#[test]
fn todo_info_renders_running_list() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.edit_todos(|t| t.init("Map Labs"));
    ctx.edit_todos(|t| t.add("Discover columns", None)).unwrap();
    ctx.edit_todos(|t| t.add("Write report", None)).unwrap();

    ctx.edit_todos(|t| t.mark_done(1)).unwrap();

    let info = ctx.todo_info().unwrap();
    assert!(
        info.contains("Goal: Map Labs"),
        "expected goal in output, got: {info}"
    );
    assert!(
        info.contains("Progress: 1/2 completed"),
        "expected progress line, got: {info}"
    );
    assert!(
        info.contains("Discover columns"),
        "expected first task, got: {info}"
    );
    assert!(
        info.contains("Write report"),
        "expected second task, got: {info}"
    );
}

#[test]
fn tools_info_returns_message_when_no_tools_enabled() {
    let ctx = create_test_ctx();

    let info = ctx.tools_info().unwrap();

    assert!(
        info.contains("No tools enabled"),
        "expected 'No tools enabled' message, got: {info}"
    );
}

#[test]
fn tools_info_lists_enabled_tool_names_alphabetically() {
    let mut ctx = create_test_ctx();
    ctx.update_app_config(|app| app.auto_continue = true);
    ctx.tool_scope.functions.append_todo_functions();
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["all".to_string()]));
    ctx.role = Some(role);

    let info = ctx.tools_info().unwrap();

    assert!(
        info.contains("Tools enabled for the next request:"),
        "expected count line, got: {info}"
    );
    assert!(
        info.contains("todo__init"),
        "expected todo__init in output, got: {info}"
    );

    let positions: Vec<usize> = info
        .lines()
        .filter(|line| line.trim().starts_with("todo__"))
        .enumerate()
        .map(|(i, _)| i)
        .collect();
    assert!(
        !positions.is_empty(),
        "expected at least one todo__ entry, got: {info}"
    );

    let todo_lines: Vec<&str> = info
        .lines()
        .filter(|line| line.trim().starts_with("todo__"))
        .collect();
    let mut sorted = todo_lines.clone();
    sorted.sort_unstable();
    assert_eq!(
        todo_lines, sorted,
        "expected todo__ entries to be alphabetically sorted, got: {todo_lines:?}"
    );
}

#[test]
fn role_info_succeeds_with_role() {
    let mut ctx = create_test_ctx();
    ctx.role = Some(Role::new("test", "be helpful"));
    let info = ctx.role_info().unwrap();
    assert!(info.contains("be helpful"));
}

#[test]
#[serial]
fn drain_before_checkpoint_persists_descendants() {
    let _config = HelperConfigDirGuard::new();
    let (mut ctx, path) = loaded_session_ctx("per-turn-descendants");
    ctx.session.as_mut().unwrap().set_save_session(Some(true));
    ctx.begin_run_stats();
    let mut child = RequestContext::new_for_child(
        Arc::clone(&ctx.app),
        &ctx,
        1,
        Arc::new(Inbox::new()),
        "agent-descendant-x7x".to_string(),
    );
    child.record_token_usage(Some(usage_call(0)), &priced_model());

    complete_turn(&mut ctx, "hello", "reply");

    let saved = read_to_string(&path).unwrap();
    assert!(saved.contains("descendants:"), "{saved}");
    assert!(saved.contains("agent-descendant-x7x"), "{saved}");
    let reloaded: Session = serde_yaml::from_str(&saved).unwrap();
    assert_eq!(reloaded.descendants().total().calls, 1);
    assert_eq!(reloaded.cost(), 0.0);
    assert!(ctx.run_stats.descendants().is_empty());
}

#[test]
#[serial]
fn sysinfo_reports_both_sessions_dirs() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    let app = ctx.app.config.clone();

    let info = ctx.sysinfo(&app).unwrap();

    assert!(info.contains("sessions_dir"));
    assert!(info.contains("workspace_sessions_dir"));
}

#[test]
#[serial]
fn sysinfo_reports_sbx_kits_dir_row() {
    let _config = HelperConfigDirGuard::new();
    let ctx = create_test_ctx();
    let app = ctx.app.config.clone();

    let info = ctx.sysinfo(&app).unwrap();

    let row_key = |line: &str| line.split_whitespace().next().unwrap_or("").to_string();
    let keys: Vec<String> = info.lines().map(row_key).collect();
    assert!(keys.iter().any(|key| key == "sbx_kits_dir"), "{info}");
    assert!(!keys.iter().any(|key| key == "sbx_kit_dir"), "{info}");
    let row = info
        .lines()
        .find(|line| row_key(line) == "sbx_kits_dir")
        .unwrap();
    assert!(row.trim_end().ends_with("sbx-kits"), "{row}");
}

#[test]
#[serial]
fn session_info_reports_the_stored_system_prompt_split() {
    let _config = HelperConfigDirGuard::new();
    let mut ctx = create_test_ctx();
    let mut session = Session::default();
    session.set_model(windowed_model(20_000));
    ctx.session = Some(session);
    *ctx.system_prompt_split.lock() = Some(SystemPromptSplit {
        role_tokens: 1234,
        memory_tokens: 5678,
        instructions_tokens: 0,
        truncated: Some(memory::Truncated {
            lines: 9,
            chars: 321,
            global_lines: 4,
            workspace_lines: 5,
        }),
    });
    let app = ctx.app.config.clone();

    let info = ctx.info(&app).unwrap();

    assert!(
        info.contains("  system_prompt_role_tokens: 1234\n"),
        "{info}"
    );
    assert!(
        info.contains("  system_prompt_memory_tokens: 5678\n"),
        "{info}"
    );
    assert!(
        info.contains("  system_prompt_share: 34% of 20000\n"),
        "{info}"
    );
    assert!(
        info.contains("  memory_facts_truncated: 9 lines / 321 chars\n"),
        "{info}"
    );
}

#[test]
fn tools_info_lists_job_tools_when_enabled() {
    let mut ctx = create_test_ctx();
    ctx.tool_scope.functions.append_job_functions();
    ctx.tool_scope
        .functions
        .append_declaration(test_decl("echo"));
    let mut role = Role::new("r", "p");
    role.set_enabled_tools(Some(vec!["echo".to_string()]));
    ctx.role = Some(role);

    let info = ctx.tools_info().unwrap();

    for name in [
        "job__start",
        "job__check",
        "job__collect",
        "job__wait",
        "job__cancel",
        "job__list",
    ] {
        assert!(
            info.contains(name),
            "expected {name} in output, got: {info}"
        );
    }
}

#[test]
fn info_mcp_server_renders_layers_chains_and_dead_patterns() {
    let mut ctx = RequestContext::new(mcp_app_state(&["fixture"]), WorkingMode::Cmd);

    let info = run_async(async {
        let (runtime, _server) = fixture_runtime(FixtureServer {
            tool_names: vec!["get_issue", "list_prs", "delete_repo"],
            ..Default::default()
        })
        .await;
        ctx.tool_scope.mcp_runtime = runtime;
        let mut filter = ToolFilter::default();
        filter.push_layer(
            LayerSource::Global,
            &["get_*".to_string(), "list_*".to_string()],
        );
        filter.push_layer(
            LayerSource::Role("reviewer".to_string()),
            &["get_*".to_string(), "bogus_zzz*".to_string()],
        );
        ctx.tool_scope
            .mcp_runtime
            .tool_filters
            .insert("fixture".to_string(), filter);
        ctx.mcp_server_info("fixture").await.unwrap()
    });

    assert!(
        info.contains("server         fixture (stdio, connected)"),
        "got:\n{info}"
    );
    let cap_line = info
        .lines()
        .find(|line| line.starts_with("capabilities"))
        .unwrap();
    assert_eq!(cap_line, "capabilities   tools", "got:\n{info}");
    assert!(info.contains("global (mcp.json):"), "got:\n{info}");
    assert!(info.contains("get_* | list_*"), "got:\n{info}");
    assert!(info.contains("role (reviewer):"), "got:\n{info}");
    assert!(info.contains("get_* | bogus_zzz*"), "got:\n{info}");
    assert!(info.contains("tools (1 allowed / 3 total)"), "got:\n{info}");
    assert!(
        info.lines().any(|line| line.contains('✓')
            && line.contains("get_issue")
            && line.contains("get_* (global) ∧ get_* (role)")),
        "got:\n{info}"
    );
    assert!(
        info.lines().any(|line| line.contains('✗')
            && line.contains("list_prs")
            && line.contains("hidden by role layer")),
        "got:\n{info}"
    );
    assert!(
        info.lines().any(|line| line.contains('✗')
            && line.contains("delete_repo")
            && line.contains("hidden by global layer")),
        "got:\n{info}"
    );
    assert!(
        info.contains("⚠ role pattern 'bogus_zzz*' matches no allowed tools"),
        "got:\n{info}"
    );
}

#[test]
fn info_mcp_server_counts_served_prompts_and_resources() {
    let mut ctx = RequestContext::new(mcp_app_state(&["fixture"]), WorkingMode::Cmd);

    let info = run_async(async {
        let (runtime, _server) = fixture_runtime(FixtureServer {
            resources_capability: true,
            prompts_capability: true,
            ..Default::default()
        })
        .await;
        ctx.tool_scope.mcp_runtime = runtime;
        ctx.mcp_server_info("fixture").await.unwrap()
    });

    assert!(
        info.contains("capabilities   tools, resources (3), prompts (1)"),
        "got:\n{info}"
    );
}

#[test]
fn info_mcp_server_omits_declared_but_empty_capabilities() {
    let mut ctx = RequestContext::new(mcp_app_state(&["fixture"]), WorkingMode::Cmd);

    let info = run_async(async {
        let (runtime, _server) = fixture_runtime(FixtureServer {
            resources_capability: true,
            prompts_capability: true,
            empty_resource_listings: true,
            empty_prompt_listings: true,
            ..Default::default()
        })
        .await;
        ctx.tool_scope.mcp_runtime = runtime;
        ctx.mcp_server_info("fixture").await.unwrap()
    });

    let cap_line = info
        .lines()
        .find(|line| line.starts_with("capabilities"))
        .unwrap();
    assert_eq!(cap_line, "capabilities   tools", "got:\n{info}");
}

#[test]
fn info_mcp_server_annotates_failed_capability_listings() {
    let mut ctx = RequestContext::new(mcp_app_state(&["fixture"]), WorkingMode::Cmd);

    let info = run_async(async {
        let (runtime, _server) = fixture_runtime(FixtureServer {
            resources_capability: true,
            prompts_capability: true,
            fail_resource_listings: true,
            fail_prompt_listings: true,
            ..Default::default()
        })
        .await;
        ctx.tool_scope.mcp_runtime = runtime;
        ctx.mcp_server_info("fixture").await.unwrap()
    });

    assert!(
        info.contains(
            "capabilities   tools, resources (declared, list failed), prompts (declared, list failed)"
        ),
        "got:\n{info}"
    );
}

#[test]
fn info_mcp_server_annotates_partial_resource_listing_failure() {
    let mut ctx = RequestContext::new(mcp_app_state(&["fixture"]), WorkingMode::Cmd);

    let info = run_async(async {
        let (runtime, _server) = fixture_runtime(FixtureServer {
            resources_capability: true,
            empty_resource_listings: true,
            fail_template_listings: true,
            ..Default::default()
        })
        .await;
        ctx.tool_scope.mcp_runtime = runtime;
        ctx.mcp_server_info("fixture").await.unwrap()
    });

    let cap_line = info
        .lines()
        .find(|line| line.starts_with("capabilities"))
        .unwrap();
    assert_eq!(
        cap_line, "capabilities   tools, resources (declared, list failed)",
        "got:\n{info}"
    );
}

#[test]
fn info_mcp_server_unfiltered_renders_all_allowed() {
    let mut ctx = RequestContext::new(mcp_app_state(&["fixture"]), WorkingMode::Cmd);

    let info = run_async(async {
        let (runtime, _server) = fixture_runtime(FixtureServer::default()).await;
        ctx.tool_scope.mcp_runtime = runtime;
        ctx.mcp_server_info("fixture").await.unwrap()
    });

    assert!(info.contains("(none, all tools allowed)"), "got:\n{info}");
    assert!(info.contains("tools (1 allowed / 1 total)"), "got:\n{info}");
    assert!(
        info.lines()
            .any(|line| line.contains('✓') && line.contains("dup")),
        "got:\n{info}"
    );
    assert!(!info.contains('∧'), "got:\n{info}");
}
