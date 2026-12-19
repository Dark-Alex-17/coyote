//! Where the config file and the MCP config file refer to vault secrets.

use super::SECRET_RE;
use crate::config::paths;
use serde_json::Value;
use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::Path;

/// What a `{{NAME}}` reference belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Owner {
    /// A client in the config file, by its name, or by its type when it
    /// has none.
    Client(String),
    McpServer(String),
    /// Anything else in the config file.
    Config,
}

/// Where in its owner a reference sits.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Place {
    Header(String),
    Env(String),
    Argument,
    /// The key path to the value, such as `api_key` or `rag.url`.
    Field(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Reference {
    pub(crate) owner: Owner,
    pub(crate) place: Place,
    /// The configured text that holds the reference, placeholders and all.
    pub(crate) text: String,
}

/// Every reference to a secret in the config file and the MCP config
/// file, by secret name. A file that is missing or does not parse has
/// none.
pub(crate) fn references() -> HashMap<String, Vec<Reference>> {
    references_in(&paths::config_file(), &paths::mcp_config_file())
}

fn references_in(config_file: &Path, mcp_file: &Path) -> HashMap<String, Vec<Reference>> {
    let mut found = HashMap::new();
    let config = fs::read_to_string(config_file)
        .ok()
        .and_then(|text| serde_yaml::from_str::<Value>(&text).ok());
    if let Some(Value::Object(config)) = config {
        for (key, value) in &config {
            match (key.as_str(), value) {
                ("clients", Value::Array(clients)) => {
                    for client in clients {
                        let name = client
                            .get("name")
                            .or_else(|| client.get("type"))
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let owner = Owner::Client(name.to_string());
                        scan(client, Vec::new(), &owner, &mut found);
                    }
                }
                _ => scan(value, vec![key.clone()], &Owner::Config, &mut found),
            }
        }
    }
    let mcp = fs::read_to_string(mcp_file)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok());
    if let Some(Value::Object(servers)) = mcp.as_ref().and_then(|mcp| mcp.get("mcpServers")) {
        for (name, server) in servers {
            scan(
                server,
                Vec::new(),
                &Owner::McpServer(name.clone()),
                &mut found,
            );
        }
    }
    found
}

/// Records each secret named in a string under `value`, which sits at
/// `path` in its owner.
fn scan(
    value: &Value,
    mut path: Vec<String>,
    owner: &Owner,
    found: &mut HashMap<String, Vec<Reference>>,
) {
    walk(value, &mut path, &mut |path, text| {
        let names: BTreeSet<&str> = SECRET_RE
            .captures_iter(text)
            .flatten()
            .filter_map(|captures| captures.get(1))
            .map(|name| name.as_str().trim())
            .collect();
        for name in names {
            found.entry(name.to_string()).or_default().push(Reference {
                owner: owner.clone(),
                place: place(path),
                text: text.to_string(),
            });
        }
    });
}

fn walk(value: &Value, path: &mut Vec<String>, visit: &mut dyn FnMut(&[String], &str)) {
    match value {
        Value::String(text) => visit(path, text),
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                path.push(index.to_string());
                walk(item, path, visit);
                path.pop();
            }
        }
        Value::Object(map) => {
            for (key, item) in map {
                path.push(key.clone());
                walk(item, path, visit);
                path.pop();
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

fn place(path: &[String]) -> Place {
    match path {
        [.., parent, key] if parent == "headers" => Place::Header(key.clone()),
        [.., parent, key] if parent == "env" => Place::Env(key.clone()),
        [.., parent, _] if parent == "args" => Place::Argument,
        _ => Place::Field(path.join(".")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::unique_dir_suffix;
    use std::path::PathBuf;

    struct Files {
        dir: PathBuf,
    }

    impl Files {
        fn new(config: &str, mcp: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("coyote-refs-{}", unique_dir_suffix()));
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("config.yaml"), config).unwrap();
            fs::write(dir.join("mcp.json"), mcp).unwrap();
            Self { dir }
        }

        fn references(&self) -> HashMap<String, Vec<Reference>> {
            references_in(&self.dir.join("config.yaml"), &self.dir.join("mcp.json"))
        }
    }

    impl Drop for Files {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    const CONFIG: &str = "\
model: claude:claude-sonnet
# api_key: {{COMMENTED_OUT}}
clients:
  - type: claude
    name: claude
    api_key: '{{ANTHROPIC_API_KEY}}'
  - type: openai
    api_key: '{{OPENAI_API_KEY}}'
    extra:
      headers:
        OpenAI-Organization: '{{OPENAI_ORG}}'
rag_reranker_model: '{{RERANKER}}'
";

    const MCP: &str = r#"{
  "mcpServers": {
    "docs-search": {
      "type": "http",
      "url": "https://mcp.example.com/docs",
      "headers": { "Authorization": "Bearer {{DOCS_TOKEN}}" }
    },
    "github": {
      "type": "stdio",
      "command": "mcp-github",
      "args": ["--token", "{{GITHUB_TOKEN}}"],
      "env": { "GH_TOKEN": "{{GITHUB_TOKEN}}", "HOST": "{{ GH_HOST }}" }
    }
  }
}"#;

    #[test]
    fn each_secret_lists_the_clients_and_servers_that_name_it() {
        let files = Files::new(CONFIG, MCP);
        let found = files.references();

        assert_eq!(
            found["ANTHROPIC_API_KEY"],
            [Reference {
                owner: Owner::Client("claude".to_string()),
                place: Place::Field("api_key".to_string()),
                text: "{{ANTHROPIC_API_KEY}}".to_string(),
            }]
        );
        assert_eq!(
            found["OPENAI_ORG"],
            [Reference {
                owner: Owner::Client("openai".to_string()),
                place: Place::Header("OpenAI-Organization".to_string()),
                text: "{{OPENAI_ORG}}".to_string(),
            }]
        );
        assert_eq!(
            found["RERANKER"],
            [Reference {
                owner: Owner::Config,
                place: Place::Field("rag_reranker_model".to_string()),
                text: "{{RERANKER}}".to_string(),
            }]
        );
        assert_eq!(
            found["DOCS_TOKEN"],
            [Reference {
                owner: Owner::McpServer("docs-search".to_string()),
                place: Place::Header("Authorization".to_string()),
                text: "Bearer {{DOCS_TOKEN}}".to_string(),
            }]
        );
        let github = Owner::McpServer("github".to_string());
        assert_eq!(
            found["GITHUB_TOKEN"],
            [
                Reference {
                    owner: github.clone(),
                    place: Place::Argument,
                    text: "{{GITHUB_TOKEN}}".to_string(),
                },
                Reference {
                    owner: github.clone(),
                    place: Place::Env("GH_TOKEN".to_string()),
                    text: "{{GITHUB_TOKEN}}".to_string(),
                },
            ]
        );
        assert_eq!(found["GH_HOST"][0].place, Place::Env("HOST".to_string()));
        assert!(!found.contains_key("COMMENTED_OUT"));
        assert_eq!(found.len(), 7, "{:?}", found.keys());
    }

    #[test]
    fn missing_or_broken_files_refer_to_nothing() {
        let files = Files::new("clients: [", "{ not json");
        assert!(files.references().is_empty());

        let dir = std::env::temp_dir().join(format!("coyote-refs-none-{}", unique_dir_suffix()));
        assert!(references_in(&dir.join("config.yaml"), &dir.join("mcp.json")).is_empty());
    }
}
