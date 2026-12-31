//! Lossless rewrite of the top-level `mesh:` block of `config.yaml`, built on
//! [`config_edit`]: only the `mesh:` value changes, every other byte of the
//! file comes back as it was. [`rewrite_worker`] narrows that to the nested
//! `mesh.worker:` value.

use super::mesh_config::WorkerConfig;
use super::{Config, MeshConfig, RequestContext, config_edit};
use crate::mesh::work::profile_edit::{self, EditPlan};

use anyhow::{Context, Result, anyhow, bail};
use noyalib::Value;
use noyalib::cst::{Document, GreenChild, GreenNode, SyntaxKind, parse_document};
use std::path::Path;

pub(crate) const MESH_FIELD: &str = "mesh";
pub(crate) const WORKER_FIELD: &str = "worker";
const WORKER_PATH: &str = "mesh.worker";

/// The value of the top-level `mesh:` key of `text` as written, placeholders
/// uninterpolated, or `null` when there is none. Refuses text [`rewrite`]
/// cannot edit, so a block read here can be written back.
pub(crate) fn current(text: &str) -> Result<serde_json::Value> {
    config_edit::parse(text)?;
    let value: serde_yaml::Value =
        serde_yaml::from_str(text).context("config.yaml is not valid YAML")?;
    let Some(mesh) = value.get(MESH_FIELD) else {
        return Ok(serde_json::Value::Null);
    };
    serde_json::to_value(mesh)
        .with_context(|| format!("the `{MESH_FIELD}:` block in config.yaml cannot be read"))
}

/// Replaces the value of the top-level `mesh:` key of `text` with `block`,
/// rendered as an indented block, or appends a `mesh:` entry when there is
/// none.
pub(crate) fn rewrite(text: &str, block: &serde_json::Value) -> Result<String> {
    if !block.is_object() {
        bail!("the `{MESH_FIELD}:` block must be a mapping, got {block}");
    }
    let mut doc = parse_editable(text)?;
    let current = doc.as_value().get(MESH_FIELD).cloned();
    match current {
        None => {
            let end = doc.source().len();
            let fragment = appended_block(doc.source(), block, doc.indent_unit())?;
            doc.replace_span(end, end, &fragment)
        }
        Some(Value::Mapping(_)) => {
            let (start, end, column) = block_span(&doc, MESH_FIELD)?;
            let fragment = config_edit::item_fragment(block, column, doc.source())?;
            doc.replace_span(start, end, &fragment)
        }
        Some(_) => doc.grow_value(MESH_FIELD, &config_edit::to_noyalib_value(block)?),
    }
    .with_context(|| format!("cannot rewrite `{MESH_FIELD}` in config.yaml"))?;
    Ok(doc.to_string())
}

/// Rewrites the `mesh:` block of the config file at `path`, whose text was
/// read as `original`, keeping the pre-edit text in `config.yaml.bak`.
/// Returns the mesh settings the new file loads with.
pub(crate) fn write(path: &Path, original: &str, block: &serde_json::Value) -> Result<MeshConfig> {
    let edited = rewrite(original, block)?;
    config_edit::verify_rewrite(original, &edited, MESH_FIELD, block)?;
    let config = Config::load_from_str(&edited)?;
    config_edit::write_with_backup(path, original, &edited)?;
    Ok(config.mesh)
}

/// Refuses a `mesh:` mapping laid out in a way [`rewrite`] cannot replace, with the
/// refusal [`write`] would give, so a caller can refuse before asking anything.
pub(crate) fn check_editable(text: &str) -> Result<()> {
    let doc = config_edit::parse(text)?;
    if let Some(Value::Mapping(_)) = doc.as_value().get(MESH_FIELD) {
        block_span(&doc, MESH_FIELD)?;
    }
    Ok(())
}

/// [`write`], then hands the new mesh settings to the running session.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no command edits mesh settings outside the worker block yet"
    )
)]
pub(crate) fn apply(
    ctx: &mut RequestContext,
    path: &Path,
    original: &str,
    block: &serde_json::Value,
) -> Result<()> {
    let mesh = write(path, original, block)?;
    ctx.update_app_config(|app| app.mesh = mesh);
    Ok(())
}

/// Writes a planned `mesh.worker` edit, then hands the new worker settings to
/// the running session, leaving its other mesh settings as they are.
#[cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "no caller until a command edits the worker profiles"
    )
)]
pub(crate) fn apply_worker(
    ctx: &mut RequestContext,
    path: &Path,
    original: &str,
    plan: &EditPlan,
) -> Result<()> {
    let worker = profile_edit::write(path, original, plan)?;
    ctx.update_app_config(|app| app.mesh.worker = worker);
    Ok(())
}

/// Replaces the value of `mesh.worker` in `text` with `worker`, rendered as
/// an indented block. A missing `worker:` entry is added at the end of the
/// `mesh:` block, and a missing `mesh:` block is appended holding only it.
/// Comments and keys inside `mesh:` but outside `worker:` are kept as written.
pub(crate) fn rewrite_worker(text: &str, worker: &serde_json::Value) -> Result<String> {
    if !worker.is_object() {
        bail!("the `{WORKER_PATH}:` block must be a mapping, got {worker}");
    }
    let mut doc = parse_editable(text)?;
    let mesh = doc.as_value().get(MESH_FIELD).cloned();
    let wrapped = || serde_json::json!({ WORKER_FIELD: worker });
    match mesh {
        None => {
            let end = doc.source().len();
            let fragment = appended_block(doc.source(), &wrapped(), doc.indent_unit())?;
            doc.replace_span(end, end, &fragment)
        }
        Some(Value::Mapping(entries)) => {
            let (_, mesh_end, mesh_column) = block_span(&doc, MESH_FIELD)?;
            match entries.get(WORKER_FIELD) {
                None => {
                    let src = doc.source();
                    let at = src[mesh_end..]
                        .find(['\r', '\n'])
                        .map_or(src.len(), |i| mesh_end + i);
                    let fragment =
                        appended_worker_entry(src, worker, mesh_column, doc.indent_unit())?;
                    doc.replace_span(at, at, &fragment)
                }
                Some(Value::Mapping(_)) => {
                    let (start, end, column) = block_span(&doc, WORKER_PATH)?;
                    let fragment = config_edit::item_fragment(worker, column, doc.source())?;
                    doc.replace_span(start, end, &fragment)
                }
                Some(_) => doc.grow_value(WORKER_PATH, &config_edit::to_noyalib_value(worker)?),
            }
        }
        Some(_) => doc.grow_value(MESH_FIELD, &config_edit::to_noyalib_value(&wrapped())?),
    }
    .with_context(|| format!("cannot rewrite `{WORKER_PATH}` in config.yaml"))?;
    Ok(doc.to_string())
}

/// Rewrites `mesh.worker` in the config file at `path`, whose text was read
/// as `original`, keeping the pre-edit text in `config.yaml.bak`. Returns the
/// worker settings the new file loads with.
pub(crate) fn write_worker(
    path: &Path,
    original: &str,
    worker: &serde_json::Value,
) -> Result<WorkerConfig> {
    let edited = rewrite_worker(original, worker)?;
    verify_worker_rewrite(original, &edited, worker)?;
    let config = Config::load_from_str(&edited)?;
    config_edit::write_with_backup(path, original, &edited)?;
    Ok(config.mesh.worker)
}

/// Checks that `edited` differs from `original` only in `mesh.worker`, which
/// must read back as `worker`. Placeholders are compared as written.
fn verify_worker_rewrite(original: &str, edited: &str, worker: &serde_json::Value) -> Result<()> {
    let (before, _) = split_worker(original)?;
    let (after, written) = split_worker(edited)?;
    if written != Some(serde_yaml::to_value(worker)?) {
        bail!("`{WORKER_PATH}` in the edited config.yaml does not read back as given");
    }
    if after != before {
        bail!("the edit changed keys other than `{WORKER_PATH}` in config.yaml");
    }
    Ok(())
}

/// The parsed `text` without its `mesh.worker` entry, and that entry. A
/// `mesh:` left empty or null by the split is dropped too, so adding a
/// `worker:` to a file without one compares equal outside it.
fn split_worker(text: &str) -> Result<(serde_yaml::Value, Option<serde_yaml::Value>)> {
    let root: Option<serde_yaml::Value> =
        serde_yaml::from_str(text).context("config.yaml is not valid YAML")?;
    let mut root = root.unwrap_or_else(|| serde_yaml::Mapping::new().into());
    let Some(top) = root.as_mapping_mut() else {
        return Ok((root, None));
    };
    let mut worker = None;
    if let Some(serde_yaml::Value::Mapping(mesh)) = top.get_mut(MESH_FIELD) {
        worker = mesh.remove(WORKER_FIELD);
    }
    if top
        .get(MESH_FIELD)
        .is_some_and(|mesh| mesh.is_null() || mesh.as_mapping().is_some_and(|m| m.is_empty()))
    {
        top.remove(MESH_FIELD);
    }
    Ok((root, worker))
}

/// `text` as an editable document, refusing what cannot be edited in place.
fn parse_editable(text: &str) -> Result<Document> {
    // `parse_check` reports a duplicate key only as invalid YAML; counting the
    // keys on the CST first gives the specific refusal.
    if parse_document(text).is_ok_and(|doc| top_level_key_count(&doc, MESH_FIELD) > 1) {
        bail!(
            "config.yaml has more than one top-level `{MESH_FIELD}:` key; keep one and try again"
        );
    }
    config_edit::parse_check(text)?;
    config_edit::parse(text)
}

/// The byte range of the mapping content at `path` and the column it starts
/// at. `set_value` is not used for this replacement because it drops a
/// comment line that follows the block.
fn block_span(doc: &Document, path: &str) -> Result<(usize, usize, usize)> {
    let src = doc.source();
    let (start, end) = doc
        .span_at(path)
        .ok_or_else(|| anyhow!("cannot locate the `{path}:` block in config.yaml"))?;
    let start = end - src[start..end].trim_start().len();
    if src[start..end].starts_with('{') {
        bail!(
            "the `{path}:` block in config.yaml is written as a flow mapping `{{...}}`; \
             rewrite it as an indented block and try again"
        );
    }
    let line_start = src[..start].rfind('\n').map_or(0, |i| i + 1);
    let indent = &src[line_start..start];
    if !indent.chars().all(|c| c == ' ') {
        bail!("the layout of the `{path}:` block in config.yaml is not supported");
    }
    Ok((start, end, indent.len()))
}

/// A `mesh:` entry holding `block`, for the end of `src`. Appended at the
/// very end rather than through `insert_entry_value`, which would place it
/// above a trailing comment.
fn appended_block(src: &str, block: &serde_json::Value, indent: usize) -> Result<String> {
    let newline = newline_of(src);
    let separator = if src.is_empty() || src.ends_with('\n') {
        ""
    } else {
        newline
    };
    let body = config_edit::item_fragment(block, indent, src)?;
    let indent = " ".repeat(indent);
    Ok(format!(
        "{separator}{MESH_FIELD}:{newline}{indent}{body}{newline}"
    ))
}

/// A `worker:` entry holding `worker`, for the end of the last line of a
/// `mesh:` mapping whose keys sit at `column`. It goes after any comment on
/// that line so the comment stays with the key it was written beside.
fn appended_worker_entry(
    src: &str,
    worker: &serde_json::Value,
    column: usize,
    indent_unit: usize,
) -> Result<String> {
    let newline = newline_of(src);
    let body = config_edit::item_fragment(worker, column + indent_unit, src)?;
    let key_indent = " ".repeat(column);
    let body_indent = " ".repeat(column + indent_unit);
    Ok(format!(
        "{newline}{key_indent}{WORKER_FIELD}:{newline}{body_indent}{body}"
    ))
}

fn newline_of(src: &str) -> &'static str {
    if src.contains("\r\n") { "\r\n" } else { "\n" }
}

fn top_level_key_count(doc: &Document, key: &str) -> usize {
    let source = doc.source();
    let mut offset = 0;
    for child in doc.syntax().children() {
        if let GreenChild::Node(mapping) = child
            && mapping.kind() == SyntaxKind::BlockMapping
        {
            let mut count = 0;
            let mut entry_offset = offset;
            for entry in mapping.children() {
                if let GreenChild::Node(node) = entry
                    && node.kind() == SyntaxKind::MappingEntry
                    && entry_key(node, source, entry_offset) == Some(key)
                {
                    count += 1;
                }
                entry_offset += entry.text_len();
            }
            return count;
        }
        offset += child.text_len();
    }
    0
}

fn entry_key<'s>(entry: &GreenNode, source: &'s str, mut offset: usize) -> Option<&'s str> {
    for child in entry.children() {
        match child {
            GreenChild::Token {
                kind: SyntaxKind::Whitespace | SyntaxKind::Newline | SyntaxKind::Comment,
                ..
            } => {}
            GreenChild::Token {
                kind:
                    SyntaxKind::PlainScalar
                    | SyntaxKind::SingleQuotedScalar
                    | SyntaxKind::DoubleQuotedScalar,
                ..
            } => {
                return child
                    .token_text(source, offset)
                    .map(|key| key.trim_matches(['\'', '"']));
            }
            _ => return None,
        }
        offset += child.text_len();
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{AppState, WorkingMode};
    use crate::utils::temp_file;

    use serde_json::json;
    use std::fs;
    use std::sync::Arc;

    const BEFORE_MESH: &str = "\
# coyote settings
model: openai:gpt-4o # the default

# keys before the mesh
save: true
mesh:
";

    const MESH_BODY: &str = "  # mesh comment\n  enabled: false\n  display_name: old # was this\n  rnsd:\n    port: 4242\n";

    const AFTER_MESH: &str = "\
# between
clients:
- type: openai
  api_key: '{{OPENAI_API_KEY}}'
# trailing
";

    const NEW_BODY: &str = "  enabled: true\n  display_name: Ada\n  rnsd:\n    port: 4243\n";

    fn source() -> String {
        format!("{BEFORE_MESH}{MESH_BODY}{AFTER_MESH}")
    }

    fn new_block() -> serde_json::Value {
        json!({ "enabled": true, "display_name": "Ada", "rnsd": { "port": 4243 } })
    }

    fn temp_config(src: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let dir = temp_file("-mesh-block-", "");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.yaml");
        fs::write(&path, src).unwrap();
        (dir, path)
    }

    #[test]
    fn rewrite_changes_only_the_mesh_value() {
        let src = source();
        let block = new_block();
        let edited = rewrite(&src, &block).unwrap();

        assert_eq!(
            edited,
            format!("{BEFORE_MESH}  # mesh comment\n{NEW_BODY}{AFTER_MESH}")
        );
        config_edit::verify_rewrite(&src, &edited, MESH_FIELD, &block).unwrap();
    }

    #[test]
    fn current_reads_the_mesh_value_as_written() {
        assert_eq!(
            current(&source()).unwrap(),
            json!({ "enabled": false, "display_name": "old", "rnsd": { "port": 4242 } })
        );
        assert_eq!(
            current(&format!("{BEFORE_MESH}{AFTER_MESH}")).unwrap(),
            json!(null)
        );
        assert_eq!(current("save: true\n").unwrap(), json!(null));
        assert_eq!(
            current("mesh:\n  display_name: '{{NAME}}'\n").unwrap(),
            json!({ "display_name": "{{NAME}}" })
        );
    }

    #[test]
    fn current_refuses_text_rewrite_refuses() {
        for src in [
            "mesh:\n  enabled: [true\n",
            "clients:\n- type: openai\n  api_key: {{OPENAI_API_KEY}}\n",
        ] {
            assert!(current(src).is_err(), "{src}");
        }
    }

    #[test]
    fn rewrite_follows_the_block_indentation() {
        let src = "mesh:\n    enabled: false\nsave: true\n";
        let edited = rewrite(src, &new_block()).unwrap();
        assert_eq!(
            edited,
            "mesh:\n    enabled: true\n    display_name: Ada\n    rnsd:\n      port: 4243\nsave: true\n"
        );
    }

    #[test]
    fn rewrite_appends_a_missing_block() {
        let src = format!("{BEFORE_MESH}{AFTER_MESH}").replace("mesh:\n", "");
        let block = new_block();
        let edited = rewrite(&src, &block).unwrap();

        assert_eq!(
            edited.strip_prefix(src.as_str()).unwrap(),
            format!("mesh:\n{NEW_BODY}")
        );
        config_edit::verify_rewrite(&src, &edited, MESH_FIELD, &block).unwrap();
    }

    #[test]
    fn rewrite_appends_after_a_last_line_without_newline() {
        let edited = rewrite("save: true", &new_block()).unwrap();
        assert_eq!(edited, format!("save: true\nmesh:\n{NEW_BODY}"));
    }

    #[test]
    fn rewrite_fills_a_null_block() {
        let src = format!("{BEFORE_MESH}{AFTER_MESH}");
        let block = new_block();
        let edited = rewrite(&src, &block).unwrap();

        assert_eq!(edited, format!("{BEFORE_MESH}{NEW_BODY}{AFTER_MESH}"));
        config_edit::verify_rewrite(&src, &edited, MESH_FIELD, &block).unwrap();
    }

    #[test]
    fn a_flow_mapping_block_is_refused() {
        let err = rewrite("save: true\nmesh: {enabled: true}\n", &new_block()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the `mesh:` block in config.yaml is written as a flow mapping `{...}`; \
             rewrite it as an indented block and try again"
        );
    }

    #[test]
    fn the_editable_check_refuses_what_a_write_would_refuse_and_nothing_else() {
        let flow = "save: true\nmesh: {enabled: true}\n";
        assert_eq!(
            check_editable(flow).unwrap_err().to_string(),
            rewrite(flow, &new_block()).unwrap_err().to_string()
        );
        for src in ["save: true\nmesh:\n  enabled: true\n", "save: true\n"] {
            check_editable(src).unwrap_or_else(|err| panic!("{src:?}: {err}"));
        }
    }

    #[test]
    fn a_duplicate_mesh_key_is_refused() {
        let src = "mesh:\n  enabled: true\nsave: true\nmesh:\n  announce: false\n";
        let err = rewrite(src, &new_block()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "config.yaml has more than one top-level `mesh:` key; keep one and try again"
        );
    }

    #[test]
    fn a_nested_mesh_key_is_not_a_duplicate() {
        let src = "mesh:\n  enabled: false\nother:\n  mesh: 1\n";
        let edited = rewrite(src, &new_block()).unwrap();
        assert!(edited.ends_with("other:\n  mesh: 1\n"), "{edited}");
    }

    #[test]
    fn a_flow_mapping_block_with_a_comment_is_refused() {
        let err = rewrite("mesh: {enabled: true} # on\nsave: true\n", &new_block()).unwrap_err();
        assert!(err.to_string().contains("flow mapping"), "{err}");
    }

    #[test]
    fn a_quoted_duplicate_mesh_key_is_refused() {
        let src = "mesh:\n  enabled: true\n\"mesh\":\n  enabled: false\n";
        let err = rewrite(src, &new_block()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "config.yaml has more than one top-level `mesh:` key; keep one and try again"
        );
    }

    #[test]
    fn more_than_one_document_is_refused() {
        let src = "save: true\n---\nmesh:\n  enabled: false\n";
        let err = rewrite(src, &new_block()).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.starts_with("config.yaml cannot be edited in place: ")
                && text.contains("more than one document"),
            "{text}"
        );
    }

    #[test]
    fn a_leading_document_marker_is_kept() {
        let src = "---\nmesh:\n  enabled: false\nsave: true\n";
        let edited = rewrite(src, &new_block()).unwrap();
        assert_eq!(edited, format!("---\nmesh:\n{NEW_BODY}save: true\n"));
    }

    #[test]
    fn text_that_is_not_yaml_is_refused() {
        let err = rewrite("mesh:\n  enabled: [true\n", &new_block()).unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.starts_with("config.yaml cannot be edited in place: ") && text.contains("line "),
            "{text}"
        );
    }

    #[test]
    fn a_single_value_block_is_replaced_by_the_settings() {
        let src = "mesh: false\nsave: true\n";
        let block = new_block();
        let edited = rewrite(src, &block).unwrap();
        config_edit::verify_rewrite(src, &edited, MESH_FIELD, &block).unwrap();
        assert!(edited.ends_with("save: true\n"), "{edited}");
    }

    #[test]
    fn a_crlf_file_keeps_its_line_endings() {
        let src = "save: true\r\nmesh:\r\n  enabled: false\r\nmodel: a\r\n";
        let block = new_block();
        let edited = rewrite(src, &block).unwrap();
        config_edit::verify_rewrite(src, &edited, MESH_FIELD, &block).unwrap();
        assert!(!edited.replace("\r\n", "").contains('\n'), "{edited:?}");
    }

    #[test]
    fn refusals_use_the_mesh_glossary() {
        let (dir, path) = temp_config("save: false\n");
        let refused = [
            rewrite("mesh: {enabled: true}\n", &new_block()),
            rewrite("mesh:\n  enabled: true\nmesh: {}\n", &new_block()),
            rewrite("save: true\n", &json!(["on"])),
            rewrite("save: true\n---\nmesh:\n  enabled: false\n", &new_block()),
            rewrite("mesh:\n  enabled: [true\n", &new_block()),
            rewrite(
                "clients:\n- type: openai\n  api_key: {{OPENAI_API_KEY}}\n",
                &new_block(),
            ),
            write(&path, &source(), &new_block()).map(|_| String::new()),
        ];
        fs::remove_dir_all(&dir).unwrap();
        for err in refused {
            let text = format!("{:#}", err.unwrap_err());
            assert!(
                crate::mesh::vocabulary::retired_terms(&text).is_empty(),
                "{text}"
            );
        }
    }

    #[test]
    fn an_unquoted_placeholder_is_refused() {
        let src =
            "clients:\n- type: openai\n  api_key: {{OPENAI_API_KEY}}\nmesh:\n  enabled: false\n";
        assert!(config_edit::parse_check(src).is_err());
        let err = rewrite(src, &new_block()).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "config.yaml has an unquoted `{{...}}` placeholder or another non-scalar key"
        );
    }

    #[test]
    fn a_block_that_is_not_a_mapping_is_refused() {
        let err = rewrite(&source(), &json!([true])).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the `mesh:` block must be a mapping, got [true]"
        );
    }

    #[test]
    fn verify_rewrite_refuses_a_change_outside_the_mesh_block() {
        let src = source();
        let block = new_block();
        let edited = rewrite(&src, &block).unwrap();

        let other_changed = edited.replace("save: true", "save: false");
        assert!(config_edit::verify_rewrite(&src, &other_changed, MESH_FIELD, &block).is_err());
        let model_changed = edited.replace("model: openai:gpt-4o", "model: b");
        assert!(config_edit::verify_rewrite(&src, &model_changed, MESH_FIELD, &block).is_err());
        let mesh_changed = edited.replace("port: 4243", "port: 4244");
        assert!(config_edit::verify_rewrite(&src, &mesh_changed, MESH_FIELD, &block).is_err());
    }

    #[test]
    fn edited_text_loads_with_the_given_mesh_settings() {
        let block = new_block();
        let edited = rewrite(&source(), &block).unwrap();

        let config = Config::load_from_str(&edited).unwrap();
        let expected: MeshConfig = serde_json::from_value(block).unwrap();
        assert_eq!(config.mesh, expected);
    }

    #[test]
    fn write_keeps_the_original_in_a_0600_backup() {
        let src = source();
        let (dir, path) = temp_config(&src);

        let mesh = write(&path, &src, &new_block()).unwrap();

        assert!(mesh.enabled);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            rewrite(&src, &new_block()).unwrap()
        );
        let backup = dir.join("config.yaml.bak");
        assert_eq!(fs::read_to_string(&backup).unwrap(), src);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);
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
    fn refused_writes_leave_the_file_alone() {
        for (src, block) in [
            ("mesh: {enabled: true}\n", new_block()),
            (
                "mesh:\n  enabled: true\nmesh:\n  announce: false\n",
                new_block(),
            ),
            (
                "clients:\n- type: openai\n  api_key: {{OPENAI_API_KEY}}\n",
                new_block(),
            ),
            ("save: true\n", json!("on")),
            ("save: true\n", json!({ "enabled": "maybe" })),
        ] {
            let (dir, path) = temp_config(src);

            assert!(write(&path, src, &block).is_err(), "{src}");

            assert_eq!(fs::read_to_string(&path).unwrap(), src);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn write_refuses_a_file_changed_since_it_was_read() {
        let src = source();
        let (dir, path) = temp_config("save: false\n");

        let err = write(&path, &src, &new_block()).unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "'{}' changed since it was read; not overwriting it",
                fs::canonicalize(&path).unwrap().display()
            )
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "save: false\n");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_replaces_a_stale_backup() {
        let src = source();
        let (dir, path) = temp_config(&src);
        let backup = dir.join("config.yaml.bak");
        fs::write(&backup, "save: false\n").unwrap();

        write(&path, &src, &new_block()).unwrap();

        assert_eq!(fs::read_to_string(&backup).unwrap(), src);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn write_tightens_a_0644_config_and_its_backup_to_0600() {
        use std::os::unix::fs::PermissionsExt;
        let src = source();
        let (dir, path) = temp_config(&src);
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        write(&path, &src, &new_block()).unwrap();

        for file in [path, dir.join("config.yaml.bak")] {
            assert_eq!(
                fs::metadata(&file).unwrap().permissions().mode() & 0o777,
                0o600,
                "{}",
                file.display()
            );
        }
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn write_round_trips_the_example_config() {
        let src = include_str!("../../config.example.yaml");
        let (dir, path) = temp_config(src);
        let block = new_block();

        write(&path, src, &block).unwrap();

        let edited = fs::read_to_string(&path).unwrap();
        let value_start = src.find("\nmesh:\n").unwrap() + "\nmesh:\n".len();
        let after_block = src.find("# ---- Clients ----\n").unwrap();
        assert_eq!(edited[..value_start], src[..value_start]);
        assert!(edited.ends_with(&src[after_block..]));
        config_edit::verify_rewrite(src, &edited, MESH_FIELD, &block).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("config.yaml.bak")).unwrap(),
            src
        );
        let expected: MeshConfig = serde_json::from_value(block).unwrap();
        assert_eq!(Config::load_from_str(&edited).unwrap().mesh, expected);
        fs::remove_dir_all(&dir).unwrap();
    }

    fn new_worker() -> serde_json::Value {
        json!({ "enabled": true, "queue_max": 5 })
    }

    const NEW_WORKER_BODY: &str = "    enabled: true\n    queue_max: 5\n";

    #[test]
    fn rewrite_worker_appends_a_missing_mesh_block() {
        let src = "# settings\nsave: true\n";
        let worker = new_worker();
        let edited = rewrite_worker(src, &worker).unwrap();

        assert_eq!(edited, format!("{src}mesh:\n  worker:\n{NEW_WORKER_BODY}"));
        verify_worker_rewrite(src, &edited, &worker).unwrap();
    }

    #[test]
    fn rewrite_worker_fills_a_null_mesh_block() {
        let src = "save: true\nmesh:\n# trailing\n";
        let worker = new_worker();
        let edited = rewrite_worker(src, &worker).unwrap();

        assert_eq!(
            edited,
            format!("save: true\nmesh:\n  worker:\n{NEW_WORKER_BODY}# trailing\n")
        );
        verify_worker_rewrite(src, &edited, &worker).unwrap();
    }

    #[test]
    fn rewrite_worker_replaces_a_scalar_mesh_value() {
        let src = "mesh: off\nsave: true\n";
        let edited = rewrite_worker(src, &new_worker()).unwrap();

        assert_eq!(
            edited,
            format!("mesh:\n  worker:\n{NEW_WORKER_BODY}save: true\n")
        );
    }

    #[test]
    fn rewrite_worker_appends_the_entry_after_a_trailing_comment() {
        let src = "mesh:\n  # mesh comment\n  enabled: true # on\nsave: true\n";
        let worker = new_worker();
        let edited = rewrite_worker(src, &worker).unwrap();

        assert_eq!(
            edited,
            format!(
                "mesh:\n  # mesh comment\n  enabled: true # on\n  worker:\n{NEW_WORKER_BODY}save: true\n"
            )
        );
        verify_worker_rewrite(src, &edited, &worker).unwrap();
    }

    #[test]
    fn rewrite_worker_replaces_only_the_worker_mapping() {
        let before = "# top\nmesh:\n  # mesh comment\n  enabled: true # on\n  worker:\n";
        let after = "  # after worker\n  display_name: Ada # name\n# between\nsave: true\n";
        let src = format!("{before}    enabled: false\n    profiles: []\n{after}");
        let worker = new_worker();
        let edited = rewrite_worker(&src, &worker).unwrap();

        assert_eq!(edited, format!("{before}{NEW_WORKER_BODY}{after}"));
        verify_worker_rewrite(&src, &edited, &worker).unwrap();
    }

    #[test]
    fn rewrite_worker_fills_a_null_worker() {
        let src = "mesh:\n  worker:\n  display_name: Ada\n";
        let worker = new_worker();
        let edited = rewrite_worker(src, &worker).unwrap();

        assert_eq!(
            edited,
            format!("mesh:\n  worker:\n{NEW_WORKER_BODY}  display_name: Ada\n")
        );
        verify_worker_rewrite(src, &edited, &worker).unwrap();
    }

    #[test]
    fn a_flow_mapping_worker_is_refused() {
        let src = "mesh:\n  worker: {enabled: false}\n";
        let err = rewrite_worker(src, &new_worker()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the `mesh.worker:` block in config.yaml is written as a flow mapping `{...}`; \
             rewrite it as an indented block and try again"
        );
    }

    #[test]
    fn rewrite_worker_keeps_crlf_newlines() {
        let worker = new_worker();
        let crlf_body = NEW_WORKER_BODY.replace('\n', "\r\n");
        for (src, expected) in [
            (
                "save: true\r\n".to_string(),
                format!("save: true\r\nmesh:\r\n  worker:\r\n{crlf_body}"),
            ),
            (
                "mesh:\r\n  enabled: true\r\nsave: true\r\n".to_string(),
                format!("mesh:\r\n  enabled: true\r\n  worker:\r\n{crlf_body}save: true\r\n"),
            ),
            (
                "mesh:\r\n  worker:\r\n    enabled: false\r\nsave: true\r\n".to_string(),
                format!("mesh:\r\n  worker:\r\n{crlf_body}save: true\r\n"),
            ),
        ] {
            let edited = rewrite_worker(&src, &worker).unwrap();
            assert_eq!(edited, expected, "{src:?}");
            verify_worker_rewrite(&src, &edited, &worker).unwrap();
        }
    }

    #[test]
    fn a_worker_that_is_not_a_mapping_is_refused() {
        let err = rewrite_worker("save: true\n", &json!([true])).unwrap_err();
        assert_eq!(
            err.to_string(),
            "the `mesh.worker:` block must be a mapping, got [true]"
        );
    }

    #[test]
    fn verify_worker_rewrite_refuses_a_tampered_edit() {
        let src = "save: true\nmesh:\n  enabled: true\n  worker:\n    enabled: false\n";
        let worker = new_worker();
        let edited = rewrite_worker(src, &worker).unwrap();

        let worker_changed = edited.replace("queue_max: 5", "queue_max: 6");
        assert_eq!(
            verify_worker_rewrite(src, &worker_changed, &worker)
                .unwrap_err()
                .to_string(),
            "`mesh.worker` in the edited config.yaml does not read back as given"
        );
        for tampered in [
            edited.replace("save: true", "save: false"),
            edited.replace("  enabled: true\n  worker:", "  enabled: false\n  worker:"),
        ] {
            assert_eq!(
                verify_worker_rewrite(src, &tampered, &worker)
                    .unwrap_err()
                    .to_string(),
                "the edit changed keys other than `mesh.worker` in config.yaml",
                "{tampered}"
            );
        }
    }

    #[test]
    fn write_worker_keeps_the_original_in_a_backup() {
        let src = "save: true\nmesh:\n  display_name: Ada\n";
        let (dir, path) = temp_config(src);

        let worker = write_worker(&path, src, &new_worker()).unwrap();

        assert!(worker.enabled);
        assert_eq!(worker.queue_max, 5);
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{src}  worker:\n{NEW_WORKER_BODY}")
        );
        assert_eq!(
            fs::read_to_string(dir.join("config.yaml.bak")).unwrap(),
            src
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn refused_worker_writes_leave_the_file_alone() {
        for (src, worker) in [
            ("mesh:\n  worker: {enabled: false}\n", new_worker()),
            ("save: true\n", json!("on")),
            ("save: true\n", json!({ "queue_max": "many" })),
        ] {
            let (dir, path) = temp_config(src);

            assert!(write_worker(&path, src, &worker).is_err(), "{src}");

            assert_eq!(fs::read_to_string(&path).unwrap(), src);
            assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
            fs::remove_dir_all(&dir).unwrap();
        }
    }

    #[test]
    fn apply_hands_the_new_settings_to_the_session() {
        let src = source();
        let (dir, path) = temp_config(&src);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        assert!(!ctx.app.config.mesh.enabled);

        apply(&mut ctx, &path, &src, &new_block()).unwrap();

        assert!(ctx.app.config.mesh.enabled);
        assert_eq!(ctx.app.config.mesh.display_name.as_deref(), Some("Ada"));
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn apply_worker_hands_the_new_worker_to_the_session() {
        let src = "mesh:\n  display_name: Ada\n  worker:\n    enabled: true\n    profiles:\n    - name: review\n      macro: [\"Review {{r}}\"]\n      params:\n        r: {type: str}\n";
        let (dir, path) = temp_config(src);
        let mut ctx = RequestContext::new(Arc::new(AppState::test_default()), WorkingMode::Cmd);
        let current = Config::load_from_str(src).unwrap().mesh.worker;
        let fix = serde_json::from_value(json!({
            "name": "fix",
            "macro": ["Fix {{r}}"],
            "params": { "r": { "type": "str" } },
        }))
        .unwrap();
        let plan = profile_edit::add(&current, fix).unwrap();
        let display_name = ctx.app.config.mesh.display_name.clone();

        apply_worker(&mut ctx, &path, src, &plan).unwrap();

        assert_eq!(ctx.app.config.mesh.worker, plan.after);
        assert_eq!(ctx.app.config.mesh.display_name, display_name);
        let edited = fs::read_to_string(&path).unwrap();
        assert_eq!(
            Config::load_from_str(&edited).unwrap().mesh.worker,
            plan.after
        );
        assert_eq!(
            fs::read_to_string(dir.join("config.yaml.bak")).unwrap(),
            src
        );
        fs::remove_dir_all(&dir).unwrap();
    }
}
