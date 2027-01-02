//! Lossless edits to the raw `config.yaml` text.
//!
//! Every function except [`write_with_backup`] is string in, string out: the
//! untouched parts of the file, comments included, come back byte-identical.

use super::CLIENTS_FIELD;
use crate::function::write_file_atomic;

use anyhow::{Context, Result, anyhow, bail};
use noyalib::Value;
use noyalib::cst::{Document, parse_document};
use serde::Deserialize;
use std::fs;
use std::path::Path;

const MODEL_FIELD: &str = "model";

#[derive(Debug, Default, Deserialize)]
struct ConfigView {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    clients: Option<Vec<serde_yaml::Value>>,
    #[serde(flatten)]
    rest: serde_yaml::Mapping,
}

impl ConfigView {
    fn parse(src: &str) -> Result<Self> {
        serde_yaml::from_str::<Option<Self>>(src)
            .map(Option::unwrap_or_default)
            .context("config.yaml is not valid YAML")
    }

    fn clients(&self) -> &[serde_yaml::Value] {
        self.clients.as_deref().unwrap_or_default()
    }
}

/// Fails when the raw text cannot be edited losslessly, for example a
/// hand-written `api_key: {{X}}` that only becomes valid after interpolation.
pub(crate) fn parse_check(src: &str) -> Result<()> {
    parse(src)?;
    ConfigView::parse(src)?;
    Ok(())
}

pub(crate) fn append_client(src: &str, client: &serde_json::Value) -> Result<String> {
    if !client.is_object() {
        bail!("a client entry must be a mapping, got {client}");
    }
    let mut doc = parse(src)?;
    let current = doc.as_value().get(CLIENTS_FIELD).cloned();
    match current {
        None => {
            let clients = Value::Sequence(vec![to_noyalib_value(client)?]);
            doc.insert_entry_value("", CLIENTS_FIELD, &clients)
        }
        Some(Value::Null) => {
            let clients = Value::Sequence(vec![to_noyalib_value(client)?]);
            doc.grow_value(CLIENTS_FIELD, &clients)
        }
        Some(Value::Sequence(items)) if items.is_empty() => {
            doc.push_back_value(CLIENTS_FIELD, &to_noyalib_value(client)?)
        }
        Some(Value::Sequence(items)) => {
            let last = format!("{CLIENTS_FIELD}[{}]", items.len() - 1);
            let (start, _) = doc
                .span_at(&last)
                .ok_or_else(|| anyhow!("cannot locate the last entry of `{CLIENTS_FIELD}`"))?;
            let column = dash_column(doc.source(), start).ok_or_else(|| {
                anyhow!("the layout of `{CLIENTS_FIELD}` in config.yaml is not supported")
            })? + 2;
            let fragment = item_fragment(client, column, src)?;
            doc.push_back(CLIENTS_FIELD, &fragment)
        }
        Some(_) => bail!("`{CLIENTS_FIELD}` in config.yaml is not a list"),
    }
    .with_context(|| format!("cannot append to `{CLIENTS_FIELD}` in config.yaml"))?;
    Ok(doc.to_string())
}

/// Removes the client [`entry_name`] calls `name`, with the comment lines
/// directly above it. Removing the only client leaves `clients: []`.
pub(crate) fn remove_client(src: &str, name: &str) -> Result<String> {
    let index = ConfigView::parse(src)?
        .clients()
        .iter()
        .position(|entry| entry_name(entry) == Some(name))
        .ok_or_else(|| anyhow!("config.yaml has no client named '{name}'"))?;
    let mut doc = parse(src)?;
    doc.remove(&format!("{CLIENTS_FIELD}[{index}]"))
        .with_context(|| format!("cannot remove client '{name}' from config.yaml"))?;
    Ok(doc.to_string())
}

pub(crate) fn set_default_model(src: &str, id: &str) -> Result<String> {
    let mut doc = parse(src)?;
    let model = Value::String(id.to_string());
    let has_model = doc.as_value().get(MODEL_FIELD).is_some();
    if has_model {
        doc.set_value(MODEL_FIELD, &model)
    } else {
        doc.insert_entry_value("", MODEL_FIELD, &model)
    }
    .with_context(|| format!("cannot set `{MODEL_FIELD}` in config.yaml"))?;
    Ok(doc.to_string())
}

/// Parses `original` and `edited` with serde_yaml and checks that `edited`
/// differs only by `client` appended to the clients list, when given, and by
/// `model` set to the given id, when given. Placeholders are compared as
/// written, not interpolated.
pub(crate) fn verify_edit(
    original: &str,
    edited: &str,
    client: Option<&serde_json::Value>,
    model: Option<&str>,
) -> Result<()> {
    let before = ConfigView::parse(original)?;
    let after = ConfigView::parse(edited)?;

    match client {
        Some(client) => {
            let expected = serde_yaml::to_value(client)?;
            let Some((last, prefix)) = after.clients().split_last() else {
                bail!("the edited config.yaml has no clients");
            };
            if prefix != before.clients() {
                bail!("the edit changed the existing clients in config.yaml");
            }
            if *last != expected {
                bail!("the client appended to config.yaml does not read back as given");
            }
        }
        None => {
            if after.clients() != before.clients() {
                bail!("the edit changed the clients in config.yaml");
            }
        }
    }
    let expected_model = model.or(before.model.as_deref());
    if after.model.as_deref() != expected_model {
        bail!("the edit changed `{MODEL_FIELD}` in config.yaml unexpectedly");
    }
    if after.rest != before.rest {
        bail!("the edit changed keys other than `{CLIENTS_FIELD}` and `{MODEL_FIELD}`");
    }
    Ok(())
}

/// The [`verify_edit`] of [`remove_client`]: `edited` must hold the clients
/// of `original` minus the one named `name`, and nothing else may differ.
pub(crate) fn verify_remove(original: &str, edited: &str, name: &str) -> Result<()> {
    let before = ConfigView::parse(original)?;
    let after = ConfigView::parse(edited)?;

    let expected: Vec<serde_yaml::Value> = before
        .clients()
        .iter()
        .filter(|entry| entry_name(entry) != Some(name))
        .cloned()
        .collect();
    if expected.len() + 1 != before.clients().len() {
        bail!("config.yaml does not hold exactly one client named '{name}'");
    }
    if after.clients() != expected {
        bail!("the edit changed clients other than '{name}' in config.yaml");
    }
    if after.model != before.model {
        bail!("the edit changed `{MODEL_FIELD}` in config.yaml unexpectedly");
    }
    if after.rest != before.rest {
        bail!("the edit changed keys other than `{CLIENTS_FIELD}`");
    }
    Ok(())
}

/// Checks that `edited` differs from `original` only in the top-level `key`,
/// which must read back as `value`. Placeholders are compared as written.
pub(crate) fn verify_rewrite(
    original: &str,
    edited: &str,
    key: &str,
    value: &serde_json::Value,
) -> Result<()> {
    let before = ConfigView::parse(original)?;
    let mut after = ConfigView::parse(edited)?;

    let key_value = serde_yaml::Value::String(key.to_string());
    let mut before_rest = before.rest;
    before_rest.remove(&key_value);
    if after.rest.remove(&key_value) != Some(serde_yaml::to_value(value)?) {
        bail!("`{key}` in the edited config.yaml does not read back as given");
    }
    if after.model != before.model || after.clients != before.clients || after.rest != before_rest {
        bail!("the edit changed keys other than `{key}` in config.yaml");
    }
    Ok(())
}

/// Names of the clients already configured in the config text `src`, as
/// [`entry_name`] gives them.
pub(crate) fn client_names_from_str(src: &str) -> Result<Vec<String>> {
    let view = ConfigView::parse(src)?;
    Ok(view
        .clients()
        .iter()
        .filter_map(entry_name)
        .map(str::to_string)
        .collect())
}

/// Like [`client_names_from_str`], but for text that may not be a valid
/// config before interpolation: whatever entries the YAML yields are named,
/// and text that is not YAML at all yields none.
pub(crate) fn client_names_lenient(src: &str) -> Vec<String> {
    let Ok(value) = serde_yaml::from_str::<serde_yaml::Value>(src) else {
        return Vec::new();
    };
    value
        .get(CLIENTS_FIELD)
        .and_then(serde_yaml::Value::as_sequence)
        .into_iter()
        .flatten()
        .filter_map(entry_name)
        .map(str::to_string)
        .collect()
}

/// A client entry's name: its `name`, or its `type` when it has none.
pub(crate) fn entry_name(entry: &serde_yaml::Value) -> Option<&str> {
    entry
        .get("name")
        .and_then(serde_yaml::Value::as_str)
        .or_else(|| entry.get("type").and_then(serde_yaml::Value::as_str))
}

/// Writes `content` over the file `path` resolves to, keeping `original`, the
/// text `content` was edited from, in a `.bak` sibling that holds only the
/// latest pre-edit version. Writes nothing when the file no longer holds
/// `original`. That re-read narrows the lost-update window without closing
/// it: a change landing between the re-read and the rename is still lost.
/// Both files are written atomically at mode 0600 because older configs can
/// hold plaintext API keys.
pub(crate) fn write_with_backup(path: &Path, original: &str, content: &str) -> Result<()> {
    let target = fs::canonicalize(path)
        .with_context(|| format!("Failed to resolve '{}'", path.display()))?;
    let on_disk =
        fs::read(&target).with_context(|| format!("Failed to read '{}'", target.display()))?;
    if on_disk != original.as_bytes() {
        bail!(
            "'{}' changed since it was read; not overwriting it",
            target.display()
        );
    }
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| {
            anyhow!(
                "Unable to extract file name from path: {}",
                target.display()
            )
        })?;
    let backup = target.with_file_name(format!("{file_name}.bak"));

    write_file_atomic(&backup, original, Some(0o600))
        .with_context(|| format!("Failed to write '{}'", backup.display()))?;
    write_file_atomic(&target, content, Some(0o600))
        .with_context(|| format!("Failed to write '{}'", target.display()))
}

pub(super) fn parse(src: &str) -> Result<Document> {
    let doc = parse_document(src).context("config.yaml cannot be edited in place")?;
    let value: serde_yaml::Value =
        serde_yaml::from_str(src).context("config.yaml is not valid YAML")?;
    if has_collection_key(&value) {
        bail!("config.yaml has an unquoted `{{{{...}}}}` placeholder or another non-scalar key");
    }
    Ok(doc)
}

/// An unquoted `{{SECRET}}` parses as a flow mapping used as a key. Coyote
/// only accepts it because placeholders are interpolated before parsing, so
/// the raw text does not mean what the user wrote.
fn has_collection_key(value: &serde_yaml::Value) -> bool {
    match value {
        serde_yaml::Value::Mapping(map) => map.iter().any(|(key, value)| {
            matches!(
                key,
                serde_yaml::Value::Mapping(_) | serde_yaml::Value::Sequence(_)
            ) || has_collection_key(value)
        }),
        serde_yaml::Value::Sequence(items) => items.iter().any(has_collection_key),
        serde_yaml::Value::Tagged(tagged) => has_collection_key(&tagged.value),
        _ => false,
    }
}

pub(super) fn to_noyalib_value(client: &serde_json::Value) -> Result<Value> {
    noyalib::from_str(&serde_yaml::to_string(client)?)
        .context("cannot convert the client entry to YAML")
}

/// Renders `client` as the body of a block sequence item whose content
/// starts at `column`. `push_back` supplies the `- ` and the first line's
/// indentation but splices the remaining lines verbatim.
pub(super) fn item_fragment(
    client: &serde_json::Value,
    column: usize,
    src: &str,
) -> Result<String> {
    let yaml = serde_yaml::to_string(client)?;
    let newline = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let indent = " ".repeat(column);
    let mut lines = yaml.lines();
    let mut fragment = lines.next().unwrap_or_default().to_string();
    for line in lines {
        fragment.push_str(newline);
        if !line.is_empty() {
            fragment.push_str(&indent);
            fragment.push_str(line);
        }
    }
    Ok(fragment)
}

/// Column of the `-` that introduces the sequence item starting at `offset`,
/// the anchor `push_back` indents the new item's dash to. `None` unless the
/// dash is the only thing on the line before the item, so a hyphen inside a
/// flow list is not mistaken for one and a dash alone on the line above the
/// item is reported as unsupported.
fn dash_column(src: &str, offset: usize) -> Option<usize> {
    let line_start = src[..offset].rfind('\n').map_or(0, |i| i + 1);
    let indent = src[line_start..offset].trim_end().strip_suffix('-')?;
    indent
        .chars()
        .all(|c| c == ' ')
        .then(|| indent.chars().count())
}

#[cfg(test)]
mod tests {
    use super::super::{CommandPrefix, render_config_template};
    use super::*;
    use crate::utils::temp_file;
    use pretty_assertions::assert_eq;
    use serde_json::json;

    fn new_client() -> serde_json::Value {
        json!({
            "type": "openai-compatible",
            "name": "groq",
            "api_base": "https://api.groq.com/openai/v1",
            "api_key": "{{GROQ_API_KEY}}",
            "models": [
                { "name": "llama-3.3-70b", "max_input_tokens": 128000 },
                { "name": "mixtral-8x7b" },
            ],
        })
    }

    fn rendered_template() -> String {
        render_config_template(
            "openai:gpt-4o",
            Some(&json!({ "vault_password_file": "/home/user/.coyote_password" })),
            &json!([{ "type": "openai", "api_key": "{{OPENAI_API_KEY}}" }]),
            CommandPrefix::Dot,
        )
        .unwrap()
    }

    fn assert_appended(src: &str) -> String {
        let client = new_client();
        let edited = append_client(src, &client).unwrap();
        verify_edit(src, &edited, Some(&client), None).unwrap();
        edited
    }

    #[test]
    fn append_to_rendered_template_only_adds_the_item() {
        let src = rendered_template();
        assert!(src.ends_with("clients:\n- type: openai\n  api_key: '{{OPENAI_API_KEY}}'\n"));

        let edited = assert_appended(&src);

        assert_eq!(
            edited.strip_prefix(src.as_str()).unwrap(),
            "\
- type: openai-compatible
  name: groq
  api_base: https://api.groq.com/openai/v1
  api_key: '{{GROQ_API_KEY}}'
  models:
  - name: llama-3.3-70b
    max_input_tokens: 128000
  - name: mixtral-8x7b
"
        );
    }

    #[test]
    fn append_to_two_space_list() {
        let src = "model: a\nclients:\n  - type: openai\n    api_key: x\n# trailing\n";
        let edited = assert_appended(src);
        assert!(edited.starts_with("model: a\nclients:\n  - type: openai\n    api_key: x\n"));
        assert!(edited.contains("\n  - type: openai-compatible\n    name: groq\n"));
        assert!(edited.contains("\n    models:\n    - name: llama-3.3-70b\n"));
    }

    #[test]
    fn append_after_last_item_without_trailing_newline() {
        let edited = assert_appended("clients:\n- type: openai");
        assert!(
            edited
                .starts_with("clients:\n- type: openai\n- type: openai-compatible\n  name: groq\n"),
            "{edited}"
        );
    }

    #[test]
    fn append_to_four_space_list() {
        let src = "clients:\n    - type: openai\n      api_key: x\nmodel: a\n";
        let edited = assert_appended(src);
        assert!(edited.starts_with("clients:\n    - type: openai\n      api_key: x\n"));
        assert!(edited.contains("\n    - type: openai-compatible\n      name: groq\n"));
        assert!(edited.contains("\n      models:\n      - name: llama-3.3-70b\n"));
        assert!(edited.ends_with("model: a\n"));
    }

    #[test]
    fn append_after_item_with_wide_dash_gap() {
        let src = "clients:\n    -   type: openai\n        api_key: x\nmodel: a\n";
        let edited = assert_appended(src);
        assert!(edited.ends_with("model: a\n"));
        assert!(edited.contains("    -   type: openai\n        api_key: x\n"));
    }

    #[test]
    fn append_to_empty_flow_list() {
        let edited = assert_appended("model: a\nclients: []\n");
        assert!(edited.starts_with("model: a\nclients: ["));
    }

    #[test]
    fn append_to_non_empty_flow_list_is_rejected() {
        let src = "clients: [{type: openai-compatible}, {type: b}]\n";
        assert!(append_client(src, &new_client()).is_err());
    }

    #[test]
    fn append_after_bare_dash_item_is_rejected() {
        let src = "clients:\n-\n  type: openai\n";
        let err = append_client(src, &new_client()).unwrap_err();
        assert!(format!("{err:#}").contains("not supported"), "{err:#}");
    }

    #[test]
    fn append_non_object_client_is_rejected() {
        let src = "clients:\n- type: openai\n";
        for client in [json!([{ "type": "claude" }]), json!("claude"), json!(null)] {
            assert!(append_client(src, &client).is_err(), "{client}");
        }
    }

    #[test]
    fn append_when_clients_key_is_absent() {
        let src = "model: a\n# keep me\nsave: true\n";
        let edited = assert_appended(src);
        assert!(edited.starts_with(src));
    }

    #[test]
    fn append_when_clients_is_null() {
        let src = "model: a\nclients:\nsave: true\n";
        let edited = assert_appended(src);
        assert!(edited.starts_with("model: a\nclients:\n"));
        assert!(edited.ends_with("save: true\n"));
    }

    #[test]
    fn append_to_crlf_file() {
        let src = "model: a\r\nclients:\r\n- type: openai\r\n  api_key: x\r\n";
        let edited = assert_appended(src);
        assert!(edited.starts_with(src));
        assert!(!edited.replace("\r\n", "").contains('\n'));
    }

    #[test]
    fn append_single_key_item_after_single_key_item() {
        let src = "clients:\n- type: openai\n";
        let client = json!({ "type": "claude" });
        let edited = append_client(src, &client).unwrap();
        verify_edit(src, &edited, Some(&client), None).unwrap();
        assert_eq!(edited, "clients:\n- type: openai\n- type: claude\n");
    }

    #[test]
    fn append_multi_key_item_after_single_key_item() {
        let src = "clients:\n  - type: openai\nsave: true\n";
        let edited = assert_appended(src);
        assert!(edited.ends_with("save: true\n"));
    }

    #[test]
    fn set_default_model_replaces_quoted_value() {
        let src = "# top\nmodel: 'openai:gpt-4o' # pick one\nclients: []\n";
        let edited = set_default_model(src, "groq:llama-3.3-70b").unwrap();
        let view = ConfigView::parse(&edited).unwrap();
        assert_eq!(view.model.as_deref(), Some("groq:llama-3.3-70b"));
        assert!(edited.starts_with("# top\nmodel: "));
        assert!(edited.ends_with(" # pick one\nclients: []\n"));
    }

    #[test]
    fn set_default_model_quotes_values_that_need_it() {
        let edited = set_default_model("model: a\n", "x: {{y}}").unwrap();
        let view = ConfigView::parse(&edited).unwrap();
        assert_eq!(view.model.as_deref(), Some("x: {{y}}"));
    }

    #[test]
    fn set_default_model_inserts_missing_key() {
        let edited = set_default_model("save: true\n", "openai:gpt-4o").unwrap();
        let view = ConfigView::parse(&edited).unwrap();
        assert_eq!(view.model.as_deref(), Some("openai:gpt-4o"));
    }

    #[test]
    fn verify_edit_accepts_model_and_client_together() {
        let src = rendered_template();
        let client = new_client();
        let edited = append_client(&src, &client).unwrap();
        let edited = set_default_model(&edited, "groq:mixtral-8x7b").unwrap();
        verify_edit(&src, &edited, Some(&client), Some("groq:mixtral-8x7b")).unwrap();
    }

    #[test]
    fn add_to_rendered_template_changes_only_the_model_value_and_the_new_item() {
        let src = rendered_template();
        let client = new_client();
        let edited = append_client(&src, &client).unwrap();
        let edited = set_default_model(&edited, "groq:mixtral-8x7b").unwrap();

        let old_line = "\nmodel: openai:gpt-4o\n";
        assert_eq!(src.matches(old_line).count(), 1);
        let mut expected = src.replacen(old_line, "\nmodel: groq:mixtral-8x7b\n", 1);
        expected.push_str(
            "\
- type: openai-compatible
  name: groq
  api_base: https://api.groq.com/openai/v1
  api_key: '{{GROQ_API_KEY}}'
  models:
  - name: llama-3.3-70b
    max_input_tokens: 128000
  - name: mixtral-8x7b
",
        );
        assert_eq!(edited, expected);
        verify_edit(&src, &edited, Some(&client), Some("groq:mixtral-8x7b")).unwrap();
    }

    #[test]
    fn verify_edit_accepts_a_model_only_edit() {
        let src = rendered_template();
        let edited = set_default_model(&src, "groq:mixtral-8x7b").unwrap();
        verify_edit(&src, &edited, None, Some("groq:mixtral-8x7b")).unwrap();

        assert!(verify_edit(&src, &edited, None, Some("openai:gpt-4o")).is_err());
        let client_added = append_client(&edited, &new_client()).unwrap();
        assert!(verify_edit(&src, &client_added, None, Some("groq:mixtral-8x7b")).is_err());
    }

    #[test]
    fn verify_edit_rejects_a_different_client() {
        let src = "clients:\n- type: openai\n";
        let edited = append_client(src, &json!({ "type": "claude" })).unwrap();
        assert!(verify_edit(src, &edited, Some(&json!({ "type": "gemini" })), None).is_err());
        assert!(verify_edit(src, src, Some(&json!({ "type": "openai" })), None).is_err());
    }

    #[test]
    fn verify_edit_rejects_changes_outside_the_appended_client() {
        let src = "model: a\nsave: true\nclients:\n- type: openai\n";
        let client = json!({ "type": "claude" });
        let edited = append_client(src, &client).unwrap();
        verify_edit(src, &edited, Some(&client), None).unwrap();

        let model_changed = edited.replace("model: a", "model: b");
        assert!(verify_edit(src, &model_changed, Some(&client), None).is_err());
        let other_changed = edited.replace("save: true", "save: false");
        assert!(verify_edit(src, &other_changed, Some(&client), None).is_err());
    }

    const THREE_CLIENTS: &str = "\
# header
model: openai:gpt-4o
clients:
# the main one
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
# groq for speed
- type: openai-compatible
  name: groq
  api_base: https://api.groq.com/openai/v1
  models:
  - name: llama-3.3-70b
# local box
- type: ollama
  api_base: http://localhost:11434 # default port
# trailing
save: true
";

    #[test]
    fn remove_the_middle_client_cuts_only_its_lines() {
        let edited = remove_client(THREE_CLIENTS, "groq").unwrap();
        verify_remove(THREE_CLIENTS, &edited, "groq").unwrap();

        assert_eq!(
            edited,
            "\
# header
model: openai:gpt-4o
clients:
# the main one
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
# local box
- type: ollama
  api_base: http://localhost:11434 # default port
# trailing
save: true
"
        );
    }

    #[test]
    fn remove_the_first_and_last_clients() {
        let edited = remove_client(THREE_CLIENTS, "openai").unwrap();
        verify_remove(THREE_CLIENTS, &edited, "openai").unwrap();
        assert_eq!(client_names_from_str(&edited).unwrap(), ["groq", "ollama"]);
        assert!(edited.starts_with("# header\nmodel: openai:gpt-4o\nclients:\n"));

        let edited = remove_client(THREE_CLIENTS, "ollama").unwrap();
        verify_remove(THREE_CLIENTS, &edited, "ollama").unwrap();
        assert_eq!(client_names_from_str(&edited).unwrap(), ["openai", "groq"]);
        assert!(edited.ends_with("# trailing\nsave: true\n"), "{edited}");
    }

    #[test]
    fn remove_the_only_client_leaves_an_empty_list() {
        let src = "model: a\nclients:\n- type: openai\n  api_key: x\nsave: true\n";
        let edited = remove_client(src, "openai").unwrap();
        verify_remove(src, &edited, "openai").unwrap();
        assert!(client_names_from_str(&edited).unwrap().is_empty());
        assert!(edited.starts_with("model: a\nclients:"), "{edited}");
        assert!(edited.ends_with("save: true\n"), "{edited}");
    }

    #[test]
    fn remove_an_unknown_client_is_rejected() {
        let err = remove_client(THREE_CLIENTS, "claude").unwrap_err();
        assert_eq!(err.to_string(), "config.yaml has no client named 'claude'");
    }

    #[test]
    fn verify_remove_rejects_changes_beyond_the_removed_client() {
        let edited = remove_client(THREE_CLIENTS, "groq").unwrap();

        assert!(verify_remove(THREE_CLIENTS, &edited, "openai").is_err());
        assert!(verify_remove(THREE_CLIENTS, THREE_CLIENTS, "groq").is_err());
        let model_changed = edited.replace("model: openai:gpt-4o", "model: b");
        assert!(verify_remove(THREE_CLIENTS, &model_changed, "groq").is_err());
        let other_changed = edited.replace("save: true", "save: false");
        assert!(verify_remove(THREE_CLIENTS, &other_changed, "groq").is_err());
        let client_changed = edited.replace("11434", "11435");
        assert!(verify_remove(THREE_CLIENTS, &client_changed, "groq").is_err());
    }

    #[test]
    fn rejected_files_return_errors_and_nothing_is_written() {
        for src in [
            "clients:\n- type: openai\n  api_key: {{OPENAI_API_KEY}}\n",
            "model: a\nclients: [\n",
        ] {
            let dir = temp_file("-config-edit-", "");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("config.yaml");
            fs::write(&path, src).unwrap();

            assert!(parse_check(src).is_err(), "{src}");
            assert!(append_client(src, &new_client()).is_err(), "{src}");
            assert!(set_default_model(src, "openai:gpt-4o").is_err(), "{src}");
            assert!(remove_client(src, "openai").is_err(), "{src}");
            assert_eq!(fs::read_to_string(&path).unwrap(), src);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn client_names_prefer_name_over_type() {
        assert_eq!(
            client_names_from_str(
                "clients:\n- type: openai\n- type: openai-compatible\n  name: groq\n"
            )
            .unwrap(),
            ["openai", "groq"]
        );
    }

    #[test]
    fn a_null_or_non_string_name_falls_back_to_the_type() {
        assert_eq!(
            client_names_from_str(
                "clients:\n- type: openai\n  name: null\n- type: claude\n  name: 7\n"
            )
            .unwrap(),
            ["openai", "claude"]
        );
    }

    #[test]
    fn lenient_names_are_read_from_a_config_that_only_loads_after_interpolation() {
        let src = "model: [a]\nclients:\n- type: openai\n  api_key: {{OPENAI_API_KEY}}\n\
                   - type: openai-compatible\n  name: groq\n";
        assert!(client_names_from_str(src).is_err());
        assert_eq!(client_names_lenient(src), ["openai", "groq"]);
        assert!(client_names_lenient("clients: [\n").is_empty());
    }

    #[test]
    fn write_with_backup_keeps_original_at_0600() {
        let dir = temp_file("-config-edit-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        fs::write(&path, "model: a\n").unwrap();

        write_with_backup(&path, "model: a\n", "model: b\n").unwrap();

        assert_eq!(fs::read_to_string(&path).unwrap(), "model: b\n");
        let backup = dir.join("config.yaml.bak");
        assert_eq!(fs::read_to_string(&backup).unwrap(), "model: a\n");
        assert_eq!(
            fs::read_dir(&dir).unwrap().count(),
            2,
            "no tmp files left behind"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for file in [&path, &backup] {
                assert_eq!(
                    fs::metadata(file).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }

        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_with_backup_refuses_a_file_changed_since_it_was_read() {
        let dir = temp_file("-config-edit-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        fs::write(&path, "model: changed\n").unwrap();

        assert!(write_with_backup(&path, "model: a\n", "model: b\n").is_err());

        assert_eq!(fs::read_to_string(&path).unwrap(), "model: changed\n");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);

        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_with_backup_writes_through_symlink() {
        let dir = temp_file("-config-edit-", "");
        fs::create_dir_all(&dir).unwrap();
        let target = dir.join("dotfiles-config.yaml");
        let link = dir.join("config.yaml");
        fs::write(&target, "model: a\n").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        write_with_backup(&link, "model: a\n", "model: b\n").unwrap();

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "model: b\n");
        assert_eq!(
            fs::read_to_string(dir.join("dotfiles-config.yaml.bak")).unwrap(),
            "model: a\n"
        );

        fs::remove_dir_all(&dir).unwrap();
    }
}
