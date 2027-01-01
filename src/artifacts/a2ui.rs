//! A2UI document validation.

use super::limits::{A2UI_MAX_BYTES, A2UI_MAX_COMPONENTS, A2UI_MAX_DEPTH};
use serde_json::{Map, Value};
use std::fmt;

/// The component types an A2UI document may use. This is the one list of their names.
pub(crate) const BASIC_CATALOG: &[&str] = &[
    "Row",
    "Column",
    "List",
    "Card",
    "Tabs",
    "Modal",
    "Divider",
    "Text",
    "Image",
    "Icon",
    "Video",
    "AudioPlayer",
    "Button",
    "TextField",
    "CheckBox",
    "ChoicePicker",
    "Slider",
    "DateTimeInput",
];

const VERSION: &str = "1.0";
const VERSION_KEY: &str = "version";
const MESSAGE_KEYS: [&str; 4] = [
    "createSurface",
    "updateComponents",
    "updateDataModel",
    "deleteSurface",
];
const COMPONENT_MESSAGES: [&str; 2] = ["createSurface", "updateComponents"];
const URL_KEYS: [&str; 4] = ["url", "href", "src", "source"];

/// The A2UI rule a refusal names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum A2uiRule {
    TooLarge,
    TooDeep,
    NotJson,
    NotArray,
    MessageShape,
    UnknownMessage,
    MultipleMessages,
    Version,
    TooManyComponents,
    ComponentId,
    UnknownComponent,
    Url,
}

impl fmt::Display for A2uiRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MIB: usize = 1024 * 1024;
        match self {
            Self::TooLarge => write!(
                f,
                "an a2ui document must be at most {} MiB",
                A2UI_MAX_BYTES / MIB
            ),
            Self::TooDeep => write!(
                f,
                "an a2ui document may nest at most {A2UI_MAX_DEPTH} levels deep"
            ),
            Self::NotJson => write!(f, "an a2ui document must be UTF-8 JSON"),
            Self::NotArray => write!(f, "an a2ui document must be a JSON array of messages"),
            Self::MessageShape => write!(
                f,
                "each message, its payload and each component must be a JSON object, and components must be an array"
            ),
            Self::UnknownMessage => write!(
                f,
                "each message must carry one of {} and no other key but {VERSION_KEY}",
                MESSAGE_KEYS.join(", ")
            ),
            Self::MultipleMessages => write!(
                f,
                "a message may carry only one of {}",
                MESSAGE_KEYS.join(", ")
            ),
            Self::Version => write!(f, "each message's {VERSION_KEY} must be \"{VERSION}\""),
            Self::TooManyComponents => write!(
                f,
                "an a2ui document may declare at most {A2UI_MAX_COMPONENTS} components"
            ),
            Self::ComponentId => write!(
                f,
                "a component id must be a letter or '_' followed by letters, digits or '_'"
            ),
            Self::UnknownComponent => write!(
                f,
                "a component type must be one of {}",
                BASIC_CATALOG.join(", ")
            ),
            Self::Url => write!(
                f,
                "each {} must be a data: URL or a relative path, and on a component it must be a plain string",
                URL_KEYS.join(", ")
            ),
        }
    }
}

impl std::error::Error for A2uiRule {}

/// Refuses with the first rule `bytes` breaks.
pub(crate) fn check(bytes: &[u8]) -> Result<(), A2uiRule> {
    if bytes.len() > A2UI_MAX_BYTES {
        return Err(A2uiRule::TooLarge);
    }
    if nests_too_deep(bytes) {
        return Err(A2uiRule::TooDeep);
    }
    let document: Value = serde_json::from_slice(bytes).map_err(|_| A2uiRule::NotJson)?;
    let messages = document.as_array().ok_or(A2uiRule::NotArray)?;
    let mut count = 0;
    for message in messages {
        let components = message_components(message)?;
        count += components.len();
        if count > A2UI_MAX_COMPONENTS {
            return Err(A2uiRule::TooManyComponents);
        }
        components.iter().try_for_each(check_component)?;
    }
    check_urls(&document, false)
}

// Measured on the raw bytes so the cap holds whatever recursion limit the parser has.
fn nests_too_deep(bytes: &[u8]) -> bool {
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for &byte in bytes {
        if in_string {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => in_string = false,
                _ => {}
            }
            continue;
        }
        match byte {
            b'"' => in_string = true,
            b'[' | b'{' => {
                depth += 1;
                if depth > A2UI_MAX_DEPTH {
                    return true;
                }
            }
            b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    false
}

fn message_components(message: &Value) -> Result<&[Value], A2uiRule> {
    let message = message.as_object().ok_or(A2uiRule::MessageShape)?;
    let (key, payload) = message_payload(message)?;
    if !COMPONENT_MESSAGES.contains(&key) {
        return Ok(&[]);
    }
    match payload.get("components") {
        None => Ok(&[]),
        Some(Value::Array(components)) => Ok(components),
        Some(_) => Err(A2uiRule::MessageShape),
    }
}

// Keys are checked before the version so a v0.8 message, which has no version, reads as
// an unknown message.
fn message_payload(message: &Map<String, Value>) -> Result<(&str, &Map<String, Value>), A2uiRule> {
    let unknown_key = message
        .keys()
        .any(|key| key != VERSION_KEY && !MESSAGE_KEYS.contains(&key.as_str()));
    if unknown_key {
        return Err(A2uiRule::UnknownMessage);
    }
    let mut present = MESSAGE_KEYS
        .into_iter()
        .filter_map(|key| message.get(key).map(|payload| (key, payload)));
    let (key, payload) = present.next().ok_or(A2uiRule::UnknownMessage)?;
    if present.next().is_some() {
        return Err(A2uiRule::MultipleMessages);
    }
    if message.get(VERSION_KEY).and_then(Value::as_str) != Some(VERSION) {
        return Err(A2uiRule::Version);
    }
    let payload = payload.as_object().ok_or(A2uiRule::MessageShape)?;
    Ok((key, payload))
}

fn check_component(component: &Value) -> Result<(), A2uiRule> {
    let fields = component.as_object().ok_or(A2uiRule::MessageShape)?;
    let id = fields.get("id").and_then(Value::as_str);
    if !id.is_some_and(is_component_id) {
        return Err(A2uiRule::ComponentId);
    }
    let kind = fields.get("type").and_then(Value::as_str);
    if !kind.is_some_and(|kind| BASIC_CATALOG.contains(&kind)) {
        return Err(A2uiRule::UnknownComponent);
    }
    check_urls(component, true)
}

fn is_component_id(id: &str) -> bool {
    let mut bytes = id.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// Inside a component a URL key must hold a plain string: a data binding there could
// resolve to a remote address when the surface renders.
fn check_urls(value: &Value, in_component: bool) -> Result<(), A2uiRule> {
    match value {
        Value::Object(fields) => fields.iter().try_for_each(|(key, value)| {
            if URL_KEYS.contains(&key.as_str()) {
                let allowed = match value {
                    Value::String(url) => is_local_url(url),
                    _ => !in_component,
                };
                if !allowed {
                    return Err(A2uiRule::Url);
                }
            }
            check_urls(value, in_component)
        }),
        Value::Array(items) => items
            .iter()
            .try_for_each(|item| check_urls(item, in_component)),
        _ => Ok(()),
    }
}

// Cleans the URL the way a browser's URL parser does before looking for a scheme or a
// network-path prefix, so tricks such as " java\nscript:" are seen as schemes.
fn is_local_url(url: &str) -> bool {
    let cleaned: String = url
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let cleaned = cleaned.trim_start_matches(|c: char| c <= ' ');
    if cleaned
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return true;
    }
    if ["//", "\\\\", "/\\", "\\/"]
        .iter()
        .any(|prefix| cleaned.starts_with(prefix))
    {
        return false;
    }
    let before_path = cleaned.find(['/', '?', '#']).unwrap_or(cleaned.len());
    !cleaned[..before_path].contains(':')
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const RULES: [A2uiRule; 12] = [
        A2uiRule::TooLarge,
        A2uiRule::TooDeep,
        A2uiRule::NotJson,
        A2uiRule::NotArray,
        A2uiRule::MessageShape,
        A2uiRule::UnknownMessage,
        A2uiRule::MultipleMessages,
        A2uiRule::Version,
        A2uiRule::TooManyComponents,
        A2uiRule::ComponentId,
        A2uiRule::UnknownComponent,
        A2uiRule::Url,
    ];

    fn message(key: &str, payload: Value) -> Value {
        json!({ "version": VERSION, key: payload })
    }

    fn document(messages: &[Value]) -> Vec<u8> {
        serde_json::to_vec(messages).unwrap()
    }

    fn component(id: &str, kind: &str) -> Value {
        json!({ "id": id, "type": kind })
    }

    fn surface(components: Vec<Value>) -> Vec<u8> {
        document(&[message(
            "createSurface",
            json!({ "surfaceId": "main", "components": components }),
        )])
    }

    fn image(url: Value) -> Vec<u8> {
        surface(vec![json!({ "id": "pic", "type": "Image", "url": url })])
    }

    fn numbered(count: usize) -> Vec<u8> {
        surface(
            (0..count)
                .map(|n| component(&format!("c{n}"), "Text"))
                .collect(),
        )
    }

    // The array is level 1, the message 2 and its payload 3; the rest is nested arrays.
    fn nested(depth: usize) -> Vec<u8> {
        let mut value = json!([]);
        for _ in 0..depth - 4 {
            value = json!([value]);
        }
        document(&[message(
            "updateDataModel",
            json!({ "surfaceId": "main", "path": "/", "value": value }),
        )])
    }

    fn acceptance_sample() -> Vec<u8> {
        document(&[message(
            "createSurface",
            json!({
                "surfaceId": "main",
                "components": [
                    { "id": "root", "type": "Column", "children": ["greeting"] },
                    { "id": "greeting", "type": "Text", "text": { "path": "/user/name" } },
                ],
                "dataModel": { "user": { "name": "Ada" } },
            }),
        )])
    }

    #[test]
    fn a_valid_sample_of_every_message_type_is_accepted() {
        let samples = [
            acceptance_sample(),
            document(&[message(
                "updateComponents",
                json!({
                    "surfaceId": "main",
                    "components": [{ "id": "greeting", "type": "Text", "text": "Hi" }],
                }),
            )]),
            document(&[message(
                "updateDataModel",
                json!({ "surfaceId": "main", "path": "/user", "value": { "name": "Ben" } }),
            )]),
            document(&[message("deleteSurface", json!({ "surfaceId": "main" }))]),
            document(&[]),
        ];
        for sample in samples {
            assert_eq!(
                check(&sample),
                Ok(()),
                "{}",
                String::from_utf8_lossy(&sample)
            );
        }
    }

    #[test]
    fn every_catalog_type_is_accepted() {
        let components = BASIC_CATALOG
            .iter()
            .enumerate()
            .map(|(n, kind)| component(&format!("c{n}"), kind))
            .collect();
        assert_eq!(check(&surface(components)), Ok(()));
    }

    #[test]
    fn documents_at_the_caps_are_accepted() {
        assert_eq!(check(&numbered(A2UI_MAX_COMPONENTS)), Ok(()));
        assert_eq!(check(&nested(A2UI_MAX_DEPTH)), Ok(()));
    }

    #[test]
    fn brackets_inside_strings_do_not_count_toward_the_depth() {
        let brackets = format!("\\\"{}", "[{".repeat(A2UI_MAX_DEPTH));
        let sample = document(&[message(
            "updateDataModel",
            json!({ "surfaceId": "main", "path": "/", "value": brackets }),
        )]);
        assert_eq!(check(&sample), Ok(()));
    }

    #[test]
    fn local_urls_are_accepted() {
        for url in [
            "data:image/png;base64,AA==",
            "DATA:image/png;base64,AA==",
            "img/a.png",
            "/a.png",
            "a.png?x=1:2",
            "#frag",
            "",
        ] {
            assert_eq!(check(&image(json!(url))), Ok(()), "{url}");
        }
    }

    #[test]
    fn a_binding_outside_a_component_is_accepted() {
        let sample = document(&[message(
            "updateDataModel",
            json!({ "surfaceId": "main", "path": "/", "value": { "src": { "path": "/x" } } }),
        )]);
        assert_eq!(check(&sample), Ok(()));
    }

    fn with_message(fields: Value) -> Vec<u8> {
        document(&[fields])
    }

    fn refusals() -> Vec<(&'static str, Vec<u8>, A2uiRule)> {
        let pad = "a".repeat(A2UI_MAX_BYTES);
        let large = message(
            "createSurface",
            json!({ "surfaceId": "main", "dataModel": { "pad": pad } }),
        );
        vec![
            ("over 1 MiB", document(&[large]), A2uiRule::TooLarge),
            ("depth 33", nested(A2UI_MAX_DEPTH + 1), A2uiRule::TooDeep),
            ("truncated", b"[{".to_vec(), A2uiRule::NotJson),
            ("not utf-8", b"[\"\xff\"]".to_vec(), A2uiRule::NotJson),
            (
                "object at the top",
                serde_json::to_vec(&message("deleteSurface", json!({ "surfaceId": "main" })))
                    .unwrap(),
                A2uiRule::NotArray,
            ),
            (
                "string at the top",
                b"\"main\"".to_vec(),
                A2uiRule::NotArray,
            ),
            ("number at the top", b"1".to_vec(), A2uiRule::NotArray),
            ("null at the top", b"null".to_vec(), A2uiRule::NotArray),
            (
                "message not an object",
                b"[1]".to_vec(),
                A2uiRule::MessageShape,
            ),
            (
                "payload not an object",
                with_message(message("deleteSurface", json!("main"))),
                A2uiRule::MessageShape,
            ),
            (
                "components not an array",
                with_message(message("updateComponents", json!({ "components": {} }))),
                A2uiRule::MessageShape,
            ),
            (
                "component not an object",
                surface(vec![json!("root")]),
                A2uiRule::MessageShape,
            ),
            (
                "v0.8 surfaceUpdate",
                with_message(json!({ "surfaceUpdate": { "surfaceId": "main", "components": [] } })),
                A2uiRule::UnknownMessage,
            ),
            (
                "v0.8 beginRendering",
                with_message(json!({ "beginRendering": { "surfaceId": "main", "root": "root" } })),
                A2uiRule::UnknownMessage,
            ),
            (
                "v0.8 dataModelUpdate",
                with_message(json!({ "dataModelUpdate": { "surfaceId": "main" } })),
                A2uiRule::UnknownMessage,
            ),
            (
                "no message key",
                with_message(json!({ "version": VERSION })),
                A2uiRule::UnknownMessage,
            ),
            (
                "two message keys",
                with_message(json!({
                    "version": VERSION,
                    "createSurface": { "surfaceId": "main" },
                    "deleteSurface": { "surfaceId": "main" },
                })),
                A2uiRule::MultipleMessages,
            ),
            (
                "version 0.9",
                with_message(json!({ "version": "0.9", "deleteSurface": { "surfaceId": "main" } })),
                A2uiRule::Version,
            ),
            (
                "version as a number",
                with_message(json!({ "version": 1.0, "deleteSurface": { "surfaceId": "main" } })),
                A2uiRule::Version,
            ),
            (
                "no version",
                with_message(json!({ "deleteSurface": { "surfaceId": "main" } })),
                A2uiRule::Version,
            ),
            (
                "2001 components",
                numbered(A2UI_MAX_COMPONENTS + 1),
                A2uiRule::TooManyComponents,
            ),
            (
                "id user-card",
                surface(vec![component("user-card", "Card")]),
                A2uiRule::ComponentId,
            ),
            (
                "id starting with a digit",
                surface(vec![component("1card", "Card")]),
                A2uiRule::ComponentId,
            ),
            (
                "empty id",
                surface(vec![component("", "Card")]),
                A2uiRule::ComponentId,
            ),
            (
                "no id",
                surface(vec![json!({ "type": "Card" })]),
                A2uiRule::ComponentId,
            ),
            (
                "numeric id",
                surface(vec![json!({ "id": 1, "type": "Card" })]),
                A2uiRule::ComponentId,
            ),
            (
                "type Script",
                surface(vec![component("root", "Script")]),
                A2uiRule::UnknownComponent,
            ),
            (
                "type Iframe",
                surface(vec![component("root", "Iframe")]),
                A2uiRule::UnknownComponent,
            ),
            (
                "type WebView",
                surface(vec![component("root", "WebView")]),
                A2uiRule::UnknownComponent,
            ),
            (
                "no type",
                surface(vec![json!({ "id": "root" })]),
                A2uiRule::UnknownComponent,
            ),
            (
                "https image",
                image(json!("https://x/y.png")),
                A2uiRule::Url,
            ),
            (
                "network-path image",
                image(json!("//x/y.png")),
                A2uiRule::Url,
            ),
            ("uppercase scheme", image(json!("HTTPS://x")), A2uiRule::Url),
            (
                "javascript scheme",
                image(json!("javascript:alert(1)")),
                A2uiRule::Url,
            ),
            (
                "scheme split by whitespace",
                image(json!(" \tjava\nscript:x")),
                A2uiRule::Url,
            ),
            (
                "backslash network path",
                image(json!("\\\\x/y")),
                A2uiRule::Url,
            ),
            (
                "binding on an image url",
                image(json!({ "path": "/x" })),
                A2uiRule::Url,
            ),
            (
                "video source",
                surface(vec![
                    json!({ "id": "clip", "type": "Video", "source": "https://x/v.mp4" }),
                ]),
                A2uiRule::Url,
            ),
            (
                "button href",
                surface(vec![
                    json!({ "id": "go", "type": "Button", "href": "https://x" }),
                ]),
                A2uiRule::Url,
            ),
            (
                "src in the data model",
                with_message(message(
                    "createSurface",
                    json!({ "surfaceId": "main", "dataModel": { "pic": { "src": "https://x" } } }),
                )),
                A2uiRule::Url,
            ),
        ]
    }

    #[test]
    fn each_broken_rule_is_refused_by_its_own_rule() {
        for (case, bytes, rule) in refusals() {
            assert_eq!(check(&bytes), Err(rule), "{case}");
        }
    }

    #[test]
    fn every_rule_is_hit_and_each_reads_differently() {
        let hit: Vec<A2uiRule> = refusals().into_iter().map(|(_, _, rule)| rule).collect();
        for rule in RULES {
            assert!(hit.contains(&rule), "{rule:?} has no refusal case");
        }
        let mut texts: Vec<String> = RULES.iter().map(ToString::to_string).collect();
        texts.sort();
        texts.dedup();
        assert_eq!(texts.len(), RULES.len());
    }

    #[test]
    fn rule_wording_is_drawn_from_the_catalog_and_limits() {
        let catalog = A2uiRule::UnknownComponent.to_string();
        for kind in BASIC_CATALOG {
            assert!(catalog.contains(kind), "{catalog}");
        }
        let count = A2uiRule::TooManyComponents.to_string();
        assert!(count.contains(&A2UI_MAX_COMPONENTS.to_string()), "{count}");
        let depth = A2uiRule::TooDeep.to_string();
        assert!(depth.contains(&A2UI_MAX_DEPTH.to_string()), "{depth}");
    }
}
