use super::RequestData;

use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};

pub const CONTEXT_MANAGEMENT_BETA: &str = "context-management-2025-06-27";
const CLEAR_TOOL_USES_EDIT: &str = "clear_tool_uses_20250919";
/// Clearing a `skill__load` result would silently drop the skill
/// instructions the agent is still following.
const ALWAYS_EXCLUDED_TOOLS: [&str; 1] = ["skill__load"];

/// Server-side clearing of old tool results on the Anthropic API. Every
/// clear invalidates the prompt cache from the cleared point on, which is
/// why `clear_at_least` defaults high.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(try_from = "RawClaudeContextManagement")]
pub struct ClaudeContextManagement {
    pub trigger_input_tokens: u64,
    pub keep_tool_uses: u64,
    pub clear_at_least: u64,
    pub exclude_tools: Vec<String>,
}

impl Default for ClaudeContextManagement {
    fn default() -> Self {
        Self {
            trigger_input_tokens: 100_000,
            keep_tool_uses: 3,
            clear_at_least: 50_000,
            exclude_tools: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct RawClaudeContextManagement {
    trigger_input_tokens: Option<u64>,
    keep_tool_uses: Option<u64>,
    clear_at_least: Option<u64>,
    exclude_tools: Option<Vec<String>>,
}

impl TryFrom<RawClaudeContextManagement> for ClaudeContextManagement {
    type Error = anyhow::Error;

    fn try_from(raw: RawClaudeContextManagement) -> Result<Self> {
        let defaults = Self::default();
        let config = Self {
            trigger_input_tokens: raw
                .trigger_input_tokens
                .unwrap_or(defaults.trigger_input_tokens),
            keep_tool_uses: raw.keep_tool_uses.unwrap_or(defaults.keep_tool_uses),
            clear_at_least: raw.clear_at_least.unwrap_or(defaults.clear_at_least),
            exclude_tools: raw.exclude_tools.unwrap_or(defaults.exclude_tools),
        };
        for (key, value) in [
            ("trigger_input_tokens", config.trigger_input_tokens),
            ("keep_tool_uses", config.keep_tool_uses),
            ("clear_at_least", config.clear_at_least),
        ] {
            if value == 0 {
                bail!("context_management.{key} must be greater than 0");
            }
        }
        if config.clear_at_least > config.trigger_input_tokens {
            bail!(
                "context_management.clear_at_least ({}) must not exceed trigger_input_tokens ({})",
                config.clear_at_least,
                config.trigger_input_tokens
            );
        }
        Ok(config)
    }
}

pub fn apply_context_management(body: &mut Value, config: &ClaudeContextManagement) {
    let mut exclude_tools: Vec<String> = ALWAYS_EXCLUDED_TOOLS
        .iter()
        .map(|name| name.to_string())
        .collect();
    for name in &config.exclude_tools {
        if !exclude_tools.contains(name) {
            exclude_tools.push(name.clone());
        }
    }
    body["context_management"] = json!({
        "edits": [{
            "type": CLEAR_TOOL_USES_EDIT,
            "trigger": { "type": "input_tokens", "value": config.trigger_input_tokens },
            "keep": { "type": "tool_uses", "value": config.keep_tool_uses },
            "clear_at_least": { "type": "input_tokens", "value": config.clear_at_least },
            "exclude_tools": exclude_tools,
        }]
    });
}

/// Appends `value` to any `anthropic-beta` header already set, such as the
/// OAuth beta, instead of replacing it.
pub fn merge_beta_header(request_data: &mut RequestData, value: &str) {
    match request_data.headers.get_mut("anthropic-beta") {
        Some(existing) => {
            if !existing.split(',').any(|beta| beta.trim() == value) {
                existing.push(',');
                existing.push_str(value);
            }
        }
        None => request_data.header("anthropic-beta", value),
    }
}

/// Logs the edits Anthropic reports in a response's `context_management`.
pub fn log_applied_edits(context_management: &Value) {
    for line in describe_applied_edits(context_management) {
        info!("{line}");
    }
}

fn describe_applied_edits(context_management: &Value) -> Vec<String> {
    let Some(edits) = context_management["applied_edits"].as_array() else {
        return Vec::new();
    };
    edits
        .iter()
        .map(|edit| {
            format!(
                "context editing applied {}: cleared {} tool uses, {} input tokens",
                edit["type"].as_str().unwrap_or("unknown"),
                edit["cleared_tool_uses"].as_u64().unwrap_or(0),
                edit["cleared_input_tokens"].as_u64().unwrap_or(0),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Deserialize)]
    struct Holder {
        context_management: Option<ClaudeContextManagement>,
    }

    fn load_error(yaml: &str) -> String {
        serde_yaml::from_str::<Holder>(yaml)
            .expect_err("config should be rejected")
            .to_string()
    }

    #[test]
    fn config_is_absent_unless_set_and_fills_defaults() {
        let unset: Holder = serde_yaml::from_str("{}").unwrap();
        assert_eq!(unset.context_management, None);

        let set: Holder =
            serde_yaml::from_str("context_management:\n  keep_tool_uses: 5\n").unwrap();
        assert_eq!(
            set.context_management,
            Some(ClaudeContextManagement {
                trigger_input_tokens: 100_000,
                keep_tool_uses: 5,
                clear_at_least: 50_000,
                exclude_tools: vec![],
            })
        );
    }

    #[test]
    fn config_rejects_zero_values() {
        for key in ["trigger_input_tokens", "keep_tool_uses", "clear_at_least"] {
            let error = load_error(&format!("context_management:\n  {key}: 0\n"));
            assert!(
                error.contains(&format!("context_management.{key} must be greater than 0")),
                "{error}"
            );
        }
    }

    #[test]
    fn config_rejects_clear_at_least_above_trigger() {
        let error = load_error(
            "context_management:\n  trigger_input_tokens: 40000\n  clear_at_least: 40001\n",
        );
        assert!(
            error.contains(
                "context_management.clear_at_least (40001) must not exceed trigger_input_tokens (40000)"
            ),
            "{error}"
        );
    }

    #[test]
    fn config_accepts_clear_at_least_equal_to_trigger() {
        let set: Holder = serde_yaml::from_str(
            "context_management:\n  trigger_input_tokens: 40000\n  clear_at_least: 40000\n",
        )
        .unwrap();
        assert_eq!(set.context_management.unwrap().clear_at_least, 40_000);
    }

    #[test]
    fn apply_adds_clear_tool_uses_edit_and_always_excludes_skill_load() {
        let mut body = json!({ "model": "claude-test" });
        let config = ClaudeContextManagement {
            trigger_input_tokens: 120_000,
            keep_tool_uses: 4,
            clear_at_least: 60_000,
            exclude_tools: vec!["web_search".into(), "skill__load".into()],
        };

        apply_context_management(&mut body, &config);

        assert_eq!(body["model"], "claude-test");
        assert_eq!(
            body["context_management"],
            json!({
                "edits": [{
                    "type": "clear_tool_uses_20250919",
                    "trigger": { "type": "input_tokens", "value": 120_000 },
                    "keep": { "type": "tool_uses", "value": 4 },
                    "clear_at_least": { "type": "input_tokens", "value": 60_000 },
                    "exclude_tools": ["skill__load", "web_search"],
                }]
            })
        );
    }

    #[test]
    fn apply_with_defaults_still_excludes_skill_load() {
        let mut body = json!({});
        apply_context_management(&mut body, &ClaudeContextManagement::default());

        let edit = &body["context_management"]["edits"][0];
        assert_eq!(edit["trigger"]["value"], 100_000);
        assert_eq!(edit["keep"]["value"], 3);
        assert_eq!(edit["clear_at_least"]["value"], 50_000);
        assert_eq!(edit["exclude_tools"], json!(["skill__load"]));
    }

    #[test]
    fn merge_beta_header_sets_header_when_absent() {
        let mut request_data = RequestData::new("https://example.test", json!({}));

        merge_beta_header(&mut request_data, CONTEXT_MANAGEMENT_BETA);

        assert_eq!(
            request_data
                .headers
                .get("anthropic-beta")
                .map(String::as_str),
            Some("context-management-2025-06-27")
        );
    }

    #[test]
    fn merge_beta_header_keeps_the_oauth_beta() {
        let mut request_data = RequestData::new("https://example.test", json!({}));
        request_data.header("anthropic-beta", "oauth-2025-04-20");

        merge_beta_header(&mut request_data, CONTEXT_MANAGEMENT_BETA);
        merge_beta_header(&mut request_data, CONTEXT_MANAGEMENT_BETA);

        assert_eq!(
            request_data
                .headers
                .get("anthropic-beta")
                .map(String::as_str),
            Some("oauth-2025-04-20,context-management-2025-06-27")
        );
    }

    #[test]
    fn describe_applied_edits_reads_cleared_counts() {
        let context_management = json!({
            "applied_edits": [{
                "type": "clear_tool_uses_20250919",
                "cleared_tool_uses": 8,
                "cleared_input_tokens": 50_000,
            }]
        });

        assert_eq!(
            describe_applied_edits(&context_management),
            vec![
                "context editing applied clear_tool_uses_20250919: cleared 8 tool uses, 50000 input tokens"
                    .to_string()
            ]
        );
    }

    #[test]
    fn describe_applied_edits_is_empty_without_edits() {
        assert!(describe_applied_edits(&Value::Null).is_empty());
        assert!(describe_applied_edits(&json!({ "applied_edits": [] })).is_empty());
    }
}
