use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use indexmap::IndexMap;
use serde_json::{Value, json};

use super::{FunctionDeclaration, JsonSchema};
use crate::artifacts::limits::{BUNDLE_MAX, FILE_MAX, MAX_FILES, NAME_MAX, TITLE_MAX};
use crate::artifacts::manifest::{CheckedManifest, ManifestRule, Origin};
use crate::artifacts::store::Store;
use crate::artifacts::{ArtifactId, Kind};
use crate::config::{AppConfig, RequestContext};

pub const ARTIFACT_FUNCTION_PREFIX: &str = "artifact__";

const MIB: u64 = 1024 * 1024;
const UTF8: &str = "utf8";
const BASE64: &str = "base64";

/// Whether the config offers the artifact tools. Agents and graph nodes never get them,
/// whatever this says.
pub(crate) fn artifact_tools_available(app: &AppConfig) -> bool {
    app.function_calling_support && app.artifacts.enabled
}

fn string_schema(description: String) -> JsonSchema {
    JsonSchema {
        type_value: Some("string".to_string()),
        description: Some(description),
        ..Default::default()
    }
}

fn object_schema(properties: Vec<(&str, JsonSchema)>, required: &[&str]) -> JsonSchema {
    JsonSchema {
        type_value: Some("object".to_string()),
        properties: Some(
            properties
                .into_iter()
                .map(|(name, schema)| (name.to_string(), schema))
                .collect::<IndexMap<_, _>>(),
        ),
        required: Some(required.iter().map(|name| name.to_string()).collect()),
        ..Default::default()
    }
}

fn id_schema() -> JsonSchema {
    string_schema("The artifact id: 16 lowercase hex digits, as artifact__list shows.".into())
}

fn title_schema() -> JsonSchema {
    string_schema(format!(
        "A title of at most {TITLE_MAX} characters, with no control characters and no surrounding spaces."
    ))
}

fn entry_schema() -> JsonSchema {
    string_schema(
        "The name of the file that opens the artifact; one of `files`. Required when `files` holds more than one file."
            .into(),
    )
}

fn files_schema(description: &str) -> JsonSchema {
    let file = object_schema(
        vec![
            (
                "name",
                string_schema(format!(
                    "A bare file name of 1 to {NAME_MAX} letters, digits, '.', '_' or '-', starting with a letter or digit; no directories."
                )),
            ),
            (
                "content",
                string_schema(
                    "The file's content: plain text, or base64 when `encoding` is base64.".into(),
                ),
            ),
            (
                "encoding",
                JsonSchema {
                    enum_value: Some(vec![UTF8.to_string(), BASE64.to_string()]),
                    ..string_schema(format!(
                        "How `content` is written: {UTF8} (the default) or {BASE64} for binary files such as images."
                    ))
                },
            ),
        ],
        &["name", "content"],
    );
    JsonSchema {
        type_value: Some("array".to_string()),
        description: Some(format!(
            "{description} At most {MAX_FILES} files, each at most {} MiB and {} MiB in all.",
            FILE_MAX / MIB,
            BUNDLE_MAX / MIB
        )),
        items: Some(Box::new(file)),
        ..Default::default()
    }
}

pub fn artifact_function_declarations() -> Vec<FunctionDeclaration> {
    let kinds: Vec<String> = Kind::ALL
        .iter()
        .map(|kind| kind.as_str().to_string())
        .collect();
    vec![
        FunctionDeclaration {
            name: format!("{ARTIFACT_FUNCTION_PREFIX}create"),
            description: format!(
                "Create an artifact: a titled document kept on this machine that the user can open and \
                 later share. markdown is one .md file, code is one file under any name, svg is one .svg \
                 file, and html is up to {MAX_FILES} pages, styles, scripts, JSON, images, fonts or text \
                 files opened from an .html entry. Returns the new id at version 1."
            ),
            parameters: object_schema(
                vec![
                    ("title", title_schema()),
                    (
                        "kind",
                        JsonSchema {
                            enum_value: Some(kinds),
                            ..string_schema("What the artifact is, which decides its files.".into())
                        },
                    ),
                    ("files", files_schema("The artifact's files.")),
                    ("entry", entry_schema()),
                    (
                        "language",
                        string_schema(
                            "For a code artifact only: the language name, e.g. rust or python.".into(),
                        ),
                    ),
                ],
                &["title", "kind", "files"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{ARTIFACT_FUNCTION_PREFIX}update"),
            description: "Write the next version of an artifact you created. `files` replaces the \
                          whole file set, so pass every file, changed or not. The kind and language \
                          stay as created."
                .to_string(),
            parameters: object_schema(
                vec![
                    ("id", id_schema()),
                    (
                        "files",
                        files_schema("The full new file set; files left out are dropped."),
                    ),
                    ("title", title_schema()),
                    ("entry", entry_schema()),
                ],
                &["id", "files"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{ARTIFACT_FUNCTION_PREFIX}list"),
            description: "List the artifacts you created, most recently updated first, with their \
                          id, title, kind, newest version, update time and whether they are published \
                          to trusted peers."
                .to_string(),
            parameters: object_schema(vec![], &[]),
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{ARTIFACT_FUNCTION_PREFIX}read"),
            description: "Read one file of an artifact so you can edit it. Text comes back as is; \
                          a binary file comes back as base64, and `encoding` says which."
                .to_string(),
            parameters: object_schema(
                vec![
                    ("id", id_schema()),
                    (
                        "version",
                        JsonSchema {
                            type_value: Some("integer".to_string()),
                            description: Some("The version to read (default: the newest).".into()),
                            ..Default::default()
                        },
                    ),
                    (
                        "name",
                        string_schema("The file to read (default: the entry file).".into()),
                    ),
                ],
                &["id"],
            ),
            agent: false,
        },
        FunctionDeclaration {
            name: format!("{ARTIFACT_FUNCTION_PREFIX}delete"),
            description: "Delete an artifact you created, every version of it.".to_string(),
            parameters: object_schema(vec![("id", id_schema())], &["id"]),
            agent: false,
        },
    ]
}

pub fn handle_artifact_tool(
    ctx: &mut RequestContext,
    cmd_name: &str,
    args: &Value,
) -> Result<Value> {
    if ctx.agent.is_some() || ctx.in_graph_llm_node {
        bail!(
            "Artifact tools are only available to a top-level session, not to an agent or a graph node."
        );
    }
    if !artifact_tools_available(&ctx.app.config) {
        bail!(
            "Artifact tools are disabled. Set `artifacts.enabled: true` in config.yaml and turn on function calling to use them."
        );
    }

    let action = cmd_name
        .strip_prefix(ARTIFACT_FUNCTION_PREFIX)
        .unwrap_or(cmd_name);
    let store = Store::new(Store::default_root());
    match action {
        "create" => {
            let title = required_str(args, "title")?;
            let kind_name = required_str(args, "kind")?;
            let kind = Kind::parse(kind_name)
                .ok_or_else(|| ManifestRule::UnknownKind.with_origin(Origin::Local))?;
            let files = files_arg(args)?;
            let entry = match optional_str(args, "entry")? {
                Some(entry) => entry.to_string(),
                None => match files.as_slice() {
                    [(name, _)] => name.clone(),
                    [] => String::new(),
                    _ => bail!(
                        "`entry` is required when `files` holds more than one file; name the file that opens the artifact."
                    ),
                },
            };
            let language = optional_str(args, "language")?.map(str::to_string);
            let manifest = store.create(title, kind, language, &entry, files)?;
            Ok(json!({
                "id": manifest.id().as_str(),
                "version": manifest.version(),
                "title": manifest.title(),
                "kind": manifest.kind().as_str(),
                "files": file_names(&manifest),
            }))
        }
        "update" => {
            let id = id_arg(args)?;
            let files = files_arg(args)?;
            let manifest = store.update(
                &id,
                files,
                optional_str(args, "title")?,
                optional_str(args, "entry")?,
            )?;
            Ok(json!({
                "id": manifest.id().as_str(),
                "version": manifest.version(),
            }))
        }
        "list" => {
            let artifacts: Vec<Value> = store
                .list()?
                .into_iter()
                .map(|(manifest, meta)| {
                    json!({
                        "id": manifest.id().as_str(),
                        "title": manifest.title(),
                        "kind": manifest.kind().as_str(),
                        "version": manifest.version(),
                        "updated": meta.updated,
                        "published": meta.published,
                    })
                })
                .collect();
            Ok(json!({ "artifacts": artifacts }))
        }
        "read" => {
            let id = id_arg(args)?;
            let version = match args.get("version") {
                None | Some(Value::Null) => None,
                Some(value) => Some(
                    value
                        .as_u64()
                        .and_then(|version| u32::try_from(version).ok())
                        .context("`version` must be a whole number of 1 or more.")?,
                ),
            };
            let name = optional_str(args, "name")?;
            let (manifest, bytes) = store.read(&id, version, name)?;
            let name = name.unwrap_or(manifest.entry());
            let (encoding, content) = match String::from_utf8(bytes) {
                Ok(text) => (UTF8, text),
                Err(err) => (BASE64, STANDARD.encode(err.into_bytes())),
            };
            Ok(json!({
                "id": manifest.id().as_str(),
                "version": manifest.version(),
                "name": name,
                "encoding": encoding,
                "content": content,
            }))
        }
        "delete" => {
            store.delete(&id_arg(args)?)?;
            Ok(json!({ "deleted": true }))
        }
        _ => bail!("Unknown artifact tool '{cmd_name}'."),
    }
}

fn required_str<'a>(args: &'a Value, key: &str) -> Result<&'a str> {
    optional_str(args, key)?.with_context(|| format!("`{key}` is required."))
}

fn optional_str<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text)),
        Some(_) => bail!("`{key}` must be a string."),
    }
}

fn id_arg(args: &Value) -> Result<ArtifactId> {
    ArtifactId::parse(required_str(args, "id")?)
        .map_err(|rule| rule.with_origin(Origin::Local).into())
}

fn files_arg(args: &Value) -> Result<Vec<(String, Vec<u8>)>> {
    let files = args
        .get("files")
        .and_then(Value::as_array)
        .context("`files` is required: a list of {name, content, encoding} objects.")?;
    files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let field = |key: &str| match file.get(key) {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(text)) => Ok(Some(text.as_str())),
                Some(_) => Err(anyhow!("files[{index}].{key} must be a string.")),
            };
            let name = field("name")?.with_context(|| format!("files[{index}].name is required."))?;
            let content =
                field("content")?.with_context(|| format!("files[{index}].content is required."))?;
            let bytes = match field("encoding")?.unwrap_or(UTF8) {
                UTF8 => content.as_bytes().to_vec(),
                BASE64 => STANDARD.decode(content).with_context(|| {
                    format!("files[{index}].content is not valid base64; encode the bytes with the standard alphabet and padding.")
                })?,
                other => bail!(
                    "files[{index}].encoding must be {UTF8} or {BASE64}, not '{other}'."
                ),
            };
            Ok((name.to_string(), bytes))
        })
        .collect()
}

fn file_names(manifest: &CheckedManifest) -> Vec<&str> {
    manifest
        .files()
        .iter()
        .map(|file| file.name.as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Agent, AgentConfig, create_test_ctx};
    use crate::testing::TestConfigDirGuard;
    use serial_test::serial;

    fn call(ctx: &mut RequestContext, action: &str, args: Value) -> Result<Value> {
        handle_artifact_tool(ctx, &format!("{ARTIFACT_FUNCTION_PREFIX}{action}"), &args)
    }

    fn declaration(action: &str) -> FunctionDeclaration {
        artifact_function_declarations()
            .into_iter()
            .find(|f| f.name == format!("{ARTIFACT_FUNCTION_PREFIX}{action}"))
            .unwrap()
    }

    fn local_refusal(rule: ManifestRule) -> String {
        rule.with_origin(Origin::Local).to_string()
    }

    #[test]
    fn the_kind_enum_is_every_kind() {
        let create = declaration("create");
        let kind = &create.parameters.properties.as_ref().unwrap()["kind"];
        let names: Vec<&str> = Kind::ALL.iter().map(|kind| kind.as_str()).collect();
        assert_eq!(kind.enum_value.as_deref().unwrap(), names.as_slice());
    }

    #[test]
    fn the_files_description_states_the_caps() {
        let create = declaration("create");
        let files = &create.parameters.properties.as_ref().unwrap()["files"];
        let text = files.description.as_deref().unwrap();
        assert!(
            text.contains(&format!("At most {MAX_FILES} files")),
            "{text}"
        );
        assert!(
            text.contains(&format!("{} MiB in all", BUNDLE_MAX / MIB)),
            "{text}"
        );
    }

    #[test]
    #[serial]
    fn an_artifact_is_created_updated_listed_read_and_deleted() {
        let guard = TestConfigDirGuard::new("artifact-tools-lifecycle");
        let mut ctx = create_test_ctx();

        let created = call(
            &mut ctx,
            "create",
            json!({
                "title": "Notes",
                "kind": "markdown",
                "files": [{"name": "notes.md", "content": "# Notes\n"}],
            }),
        )
        .unwrap();
        let id = created["id"].as_str().unwrap().to_string();
        assert_eq!(created["version"], 1);
        assert_eq!(created["title"], "Notes");
        assert_eq!(created["kind"], "markdown");
        assert_eq!(created["files"], json!(["notes.md"]));
        assert!(guard.cache_root().join("artifacts").is_dir());
        let parsed = ArtifactId::parse(&id).unwrap();
        let (_, stored) = Store::new(Store::default_root())
            .read(&parsed, None, Some("notes.md"))
            .unwrap();
        assert_eq!(stored, b"# Notes\n");

        let updated = call(
            &mut ctx,
            "update",
            json!({"id": id, "files": [{"name": "notes.md", "content": "# Notes\n\nMore.\n"}]}),
        )
        .unwrap();
        assert_eq!(updated, json!({"id": id, "version": 2}));

        let listed = call(&mut ctx, "list", json!({})).unwrap();
        let artifacts = listed["artifacts"].as_array().unwrap();
        assert_eq!(artifacts.len(), 1, "{listed}");
        assert_eq!(artifacts[0]["id"], id.as_str());
        assert_eq!(artifacts[0]["title"], "Notes");
        assert_eq!(artifacts[0]["kind"], "markdown");
        assert_eq!(artifacts[0]["version"], 2);
        assert_eq!(artifacts[0]["published"], false);
        assert!(artifacts[0]["updated"].is_string());

        let read = call(&mut ctx, "read", json!({"id": id})).unwrap();
        assert_eq!(
            read,
            json!({
                "id": id,
                "version": 2,
                "name": "notes.md",
                "encoding": "utf8",
                "content": "# Notes\n\nMore.\n",
            })
        );
        let first = call(&mut ctx, "read", json!({"id": id, "version": 1})).unwrap();
        assert_eq!(first["content"], "# Notes\n");

        let deleted = call(&mut ctx, "delete", json!({"id": id})).unwrap();
        assert_eq!(deleted, json!({"deleted": true}));
        assert!(call(&mut ctx, "read", json!({"id": id})).is_err());
    }

    #[test]
    #[serial]
    fn a_binary_file_written_as_base64_reads_back_as_base64() {
        let _guard = TestConfigDirGuard::new("artifact-tools-base64");
        let mut ctx = create_test_ctx();
        let png: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0xff];
        let encoded = STANDARD.encode(png);

        let created = call(
            &mut ctx,
            "create",
            json!({
                "title": "Page",
                "kind": "html",
                "entry": "index.html",
                "files": [
                    {"name": "index.html", "content": "<img src=\"logo.png\">"},
                    {"name": "logo.png", "content": encoded, "encoding": "base64"},
                ],
            }),
        )
        .unwrap();
        assert_eq!(created["files"], json!(["index.html", "logo.png"]));
        let id = created["id"].as_str().unwrap();

        let read = call(&mut ctx, "read", json!({"id": id, "name": "logo.png"})).unwrap();
        assert_eq!(read["encoding"], "base64");
        assert_eq!(read["content"], encoded.as_str());
        let (_, stored) = Store::new(Store::default_root())
            .read(&ArtifactId::parse(id).unwrap(), None, Some("logo.png"))
            .unwrap();
        assert_eq!(stored, png);
    }

    #[test]
    #[serial]
    fn refusals_name_the_manifest_rule_broken() {
        let _guard = TestConfigDirGuard::new("artifact-tools-refusals");
        let mut ctx = create_test_ctx();

        let bad_name = call(
            &mut ctx,
            "create",
            json!({"title": "Style", "kind": "code", "files": [{"name": "a/b.css", "content": "a{}"}]}),
        )
        .unwrap_err();
        assert_eq!(bad_name.to_string(), local_refusal(ManifestRule::FileName));

        let bad_kind = call(
            &mut ctx,
            "create",
            json!({"title": "Chart", "kind": "mermaid", "files": [{"name": "c.mmd", "content": "x"}]}),
        )
        .unwrap_err();
        assert_eq!(
            bad_kind.to_string(),
            local_refusal(ManifestRule::UnknownKind)
        );

        for action in ["read", "delete"] {
            let bad_id = call(&mut ctx, action, json!({"id": "../etc"})).unwrap_err();
            assert_eq!(
                bad_id.to_string(),
                local_refusal(ManifestRule::Id),
                "{action}"
            );
        }

        let call_create = |ctx: &mut RequestContext, files: Value| {
            call(
                ctx,
                "create",
                json!({"title": "Page", "kind": "html", "files": files}),
            )
            .unwrap_err()
            .to_string()
        };
        let no_entry = call_create(
            &mut ctx,
            json!([{"name": "a.html", "content": ""}, {"name": "b.css", "content": ""}]),
        );
        assert!(no_entry.contains("`entry` is required"), "{no_entry}");
        let bad_encoding = call_create(
            &mut ctx,
            json!([{"name": "a.html", "content": "", "encoding": "hex"}]),
        );
        assert!(
            bad_encoding.contains("must be utf8 or base64"),
            "{bad_encoding}"
        );
        let bad_base64 = call_create(
            &mut ctx,
            json!([{"name": "a.html", "content": "not base64!", "encoding": "base64"}]),
        );
        assert!(bad_base64.contains("not valid base64"), "{bad_base64}");
    }

    #[test]
    #[serial]
    fn the_tools_refuse_when_disabled_or_inside_an_agent() {
        let _guard = TestConfigDirGuard::new("artifact-tools-gate");
        let mut ctx = create_test_ctx();
        ctx.update_app_config(|app| app.artifacts.enabled = false);
        let disabled = call(&mut ctx, "list", json!({})).unwrap_err().to_string();
        assert!(disabled.contains("artifacts.enabled: true"), "{disabled}");
    }

    #[test]
    #[serial]
    fn an_update_replaces_the_file_set_and_a_read_refuses_a_bad_version() {
        let _guard = TestConfigDirGuard::new("artifact-tools-update");
        let mut ctx = create_test_ctx();
        let created = call(
            &mut ctx,
            "create",
            json!({
                "title": "Page",
                "kind": "html",
                "entry": "index.html",
                "files": [
                    {"name": "index.html", "content": "<p>one</p>"},
                    {"name": "style.css", "content": "p{}"},
                ],
            }),
        )
        .unwrap();
        let id = created["id"].as_str().unwrap().to_string();

        call(
            &mut ctx,
            "update",
            json!({"id": id, "files": [{"name": "index.html", "content": "<p>two</p>"}]}),
        )
        .unwrap();
        let dropped = call(&mut ctx, "read", json!({"id": id, "name": "style.css"}));
        assert!(dropped.is_err(), "{dropped:?}");
        let kept = call(
            &mut ctx,
            "read",
            json!({"id": id, "version": 1, "name": "style.css"}),
        )
        .unwrap();
        assert_eq!(kept["content"], "p{}");
        let (manifest, _) = Store::new(Store::default_root())
            .own(&ArtifactId::parse(&id).unwrap())
            .unwrap();
        assert_eq!(manifest.kind(), Kind::Html);

        for version in [json!("x"), json!(-1), json!(1.5)] {
            let refused = call(&mut ctx, "read", json!({"id": id, "version": version}))
                .unwrap_err()
                .to_string();
            assert!(refused.contains("whole number"), "{version}: {refused}");
        }
        assert!(call(&mut ctx, "read", json!({"id": id, "version": 0})).is_err());
        assert!(call(&mut ctx, "read", json!({"id": id, "version": 9})).is_err());
    }

    #[test]
    #[serial]
    fn the_tools_refuse_without_function_calling_in_a_graph_node_or_an_agent() {
        let _guard = TestConfigDirGuard::new("artifact-tools-gate");
        let mut ctx = create_test_ctx();
        ctx.update_app_config(|app| app.function_calling_support = false);
        let no_calling = call(&mut ctx, "list", json!({})).unwrap_err().to_string();
        assert!(no_calling.contains("function calling"), "{no_calling}");

        let mut ctx = create_test_ctx();
        ctx.in_graph_llm_node = true;
        let in_node = call(&mut ctx, "list", json!({})).unwrap_err().to_string();
        assert!(in_node.contains("top-level session"), "{in_node}");

        let mut ctx = create_test_ctx();
        ctx.agent = Some(Agent::test_new(AgentConfig {
            name: "plain".into(),
            ..Default::default()
        }));
        let in_agent = call(&mut ctx, "list", json!({})).unwrap_err().to_string();
        assert!(in_agent.contains("top-level session"), "{in_agent}");
    }
}
