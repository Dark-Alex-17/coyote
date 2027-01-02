use super::{FunctionDeclaration, JsonSchema};
use crate::config::RequestContext;
use crate::config::reserved_agents::ENVOY_AGENT_NAME;

use anyhow::{Result, bail};
use indexmap::IndexMap;
use serde_json::Value;

/// Declared for the built-in envoy alone; `config::mesh_envoy` reads the reason it
/// records as the run's decline.
pub const ENVOY_REFUSE_FUNCTION: &str = "envoy__refuse";

const REFUSAL_RECORDED: &str =
    "Refusal recorded; the peer will be told your reason. End your turn now.";
const NO_PEER_TO_REFUSE: &str = "Refusal noted; this run is not answering a peer.";

pub fn envoy_refuse_function_declaration() -> FunctionDeclaration {
    FunctionDeclaration {
        name: ENVOY_REFUSE_FUNCTION.to_string(),
        description: "Refuse the peer's request. The reason is sent to the peer as the whole \
                      reply, so write it for them in one short line. After calling this, end \
                      your turn: nothing else you write is sent."
            .to_string(),
        parameters: JsonSchema {
            type_value: Some("object".to_string()),
            properties: Some(IndexMap::from([(
                "reason".to_string(),
                JsonSchema {
                    type_value: Some("string".to_string()),
                    ..Default::default()
                },
            )])),
            required: Some(vec!["reason".to_string()]),
            ..Default::default()
        },
        agent: false,
    }
}

/// Records the reason in the run's refusal slot unless an earlier call already did.
/// Any context but the envoy's is refused, even one that somehow declared the tool.
pub fn handle_envoy_refuse(ctx: &RequestContext, args: &Value) -> Result<Value> {
    if ctx
        .agent
        .as_ref()
        .is_none_or(|agent| agent.name() != ENVOY_AGENT_NAME)
    {
        bail!("Unexpected call: {ENVOY_REFUSE_FUNCTION} {args}");
    }
    let Some(slot) = &ctx.refusal else {
        return Ok(Value::String(NO_PEER_TO_REFUSE.to_string()));
    };
    let reason = args
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or_default();
    slot.lock().get_or_insert_with(|| reason.to_string());
    Ok(Value::String(REFUSAL_RECORDED.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_declaration_takes_one_required_string_reason() {
        let declaration = envoy_refuse_function_declaration();
        assert_eq!(declaration.name, "envoy__refuse");
        let parameters = declaration.parameters;
        assert_eq!(parameters.required, Some(vec!["reason".to_string()]));
        let properties = parameters.properties.expect("the schema has properties");
        let names: Vec<&str> = properties.keys().map(String::as_str).collect();
        assert_eq!(names, ["reason"]);
        assert_eq!(properties["reason"].type_value.as_deref(), Some("string"));
    }
}
