//! Masks secret-looking values in a tool call's arguments where the
//! transcript and the thread views draw them. Only what is drawn is
//! masked: the arguments a tool runs with, what the model sees and what
//! a session saves keep every value.

use fancy_regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::LazyLock;

const MASK: &str = "***";

/// What a JSON key holding a secret contains once lowercased with its
/// `_` and `-` dropped, so `github_token`, `X-Api-Key` and `apiKey` all
/// match.
const SECRET_KEYS: [&str; 10] = [
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "accesskey",
    "privatekey",
    "authorization",
    "credential",
    "cookie",
];

/// What the name of a shell assignment holding a secret contains once
/// uppercased.
const SECRET_NAMES: [&str; 5] = ["PASSWORD", "SECRET", "TOKEN", "API_KEY", "PRIVATE_KEY"];

/// A `NAME=value` assignment, the value double-quoted, single-quoted or
/// running to the next blank or shell operator.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\b([A-Za-z_][A-Za-z0-9_]*)=("(?:[^"\\]|\\.)*"|'[^']*'|[^\s;&|)]+)"#).unwrap()
});

/// `args` as a row shows it: every JSON object in it with the value of a
/// secret-looking key masked at any depth, and every `NAME=literal`
/// assignment of a secret-looking name masked, in the text around the
/// objects and in their string values. A value read from `$VAR`,
/// `$(...)` or a backtick expression is not the secret itself, so it
/// stays.
pub(super) fn redact_args(args: &str) -> Cow<'_, str> {
    let mut redacted = String::with_capacity(args.len());
    let mut last = 0;
    let mut from = 0;
    while let Some(offset) = args[from..].find('{') {
        let start = from + offset;
        let mut values = serde_json::Deserializer::from_str(&args[start..]).into_iter::<Value>();
        let Some(Ok(mut value)) = values.next() else {
            from = start + 1;
            continue;
        };
        let end = start + values.byte_offset();
        redacted.push_str(&mask_assignments(&args[last..start]));
        if mask_value(&mut value) {
            redacted.push_str(&value.to_string());
        } else {
            redacted.push_str(&args[start..end]);
        }
        last = end;
        from = end;
    }
    redacted.push_str(&mask_assignments(&args[last..]));
    if redacted == args {
        Cow::Borrowed(args)
    } else {
        Cow::Owned(redacted)
    }
}

/// Masks `value` in place; whether anything in it was masked. A null or
/// a boolean under a secret key says nothing about the secret, so it
/// stays.
fn mask_value(value: &mut Value) -> bool {
    match value {
        Value::Object(map) => {
            let mut masked = false;
            for (key, item) in map.iter_mut() {
                if secret_key(key) && !matches!(item, Value::Null | Value::Bool(_)) {
                    *item = Value::String(MASK.to_string());
                    masked = true;
                } else {
                    masked |= mask_value(item);
                }
            }
            masked
        }
        Value::Array(items) => items
            .iter_mut()
            .fold(false, |masked, item| mask_value(item) | masked),
        Value::String(text) => match mask_assignments(text) {
            Cow::Owned(masked) => {
                *text = masked;
                true
            }
            Cow::Borrowed(_) => false,
        },
        _ => false,
    }
}

fn secret_key(key: &str) -> bool {
    let key = key
        .chars()
        .filter(|c| !matches!(c, '_' | '-'))
        .collect::<String>()
        .to_lowercase();
    SECRET_KEYS.iter().any(|secret| key.contains(secret))
}

fn mask_assignments(text: &str) -> Cow<'_, str> {
    let mut masked = String::new();
    let mut last = 0;
    for captures in ASSIGNMENT.captures_iter(text).flatten() {
        let (Some(name), Some(value)) = (captures.get(1), captures.get(2)) else {
            continue;
        };
        let name = name.as_str().to_ascii_uppercase();
        if !SECRET_NAMES.iter().any(|secret| name.contains(secret)) || !literal(value.as_str()) {
            continue;
        }
        masked.push_str(&text[last..value.start()]);
        masked.push_str(MASK);
        last = value.end();
    }
    if last == 0 {
        return Cow::Borrowed(text);
    }
    masked.push_str(&text[last..]);
    Cow::Owned(masked)
}

/// Whether a shell assignment's value is written out rather than read
/// from a variable or a command; inside single quotes it always is.
fn literal(value: &str) -> bool {
    let unquoted = value.strip_prefix('"').unwrap_or(value);
    !unquoted.starts_with(['$', '`'])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_secret_keys_value_is_masked_at_any_depth() {
        assert_eq!(
            redact_args(r#"{"user":"al","password":"hunter2"}"#),
            r#"{"user":"al","password":"***"}"#
        );
        assert_eq!(
            redact_args(r#"{"url":"u","headers":{"X-Api-Key":"k1","Accept":"json"}}"#),
            r#"{"url":"u","headers":{"X-Api-Key":"***","Accept":"json"}}"#
        );
        assert_eq!(
            redact_args(r#"{"items":[{"github_token":"ghp_1"},{"apiKey":"k2"}]}"#),
            r#"{"items":[{"github_token":"***"},{"apiKey":"***"}]}"#
        );
        assert_eq!(
            redact_args(r#"{"Authorization":"Bearer x","credentials":{"user":"u"}}"#),
            r#"{"Authorization":"***","credentials":"***"}"#
        );
    }

    #[test]
    fn every_listed_key_is_a_secret_key() {
        for key in [
            "PASSWORD",
            "db_passwd",
            "client_secret",
            "access_token",
            "openai_api_key",
            "apikey",
            "aws_access_key_id",
            "ssh_private_key",
            "proxy-authorization",
            "credential",
            "Set-Cookie",
        ] {
            let args = serde_json::json!({ key: "s3cr3t" }).to_string();
            assert!(!redact_args(&args).contains("s3cr3t"), "{key}");
        }
    }

    #[test]
    fn other_keys_and_unparsed_text_are_left_as_they_are() {
        for args in [
            r#"{"path":"src/main.rs","content":"fn main() {}"}"#,
            r#"{"keyboard": "us", "passage": 3}"#,
            r#"{"password":null,"token":false}"#,
            "--fast {\"path\":\"a\"}",
            "{not json password: x}",
            "",
        ] {
            assert!(matches!(redact_args(args), Cow::Borrowed(_)), "{args}");
        }
    }

    #[test]
    fn json_around_other_text_is_masked_in_place() {
        assert_eq!(
            redact_args(r#"Call http --fast {"token": "t1", "url": "u"}"#),
            r#"Call http --fast {"token":"***","url":"u"}"#
        );
    }

    #[test]
    fn a_literal_secret_assignment_in_a_command_is_masked() {
        let masked = |command: &str| redact_args(command).into_owned();
        assert_eq!(
            masked("API_TOKEN=abc123 curl https://x"),
            "API_TOKEN=*** curl https://x"
        );
        assert_eq!(
            masked(r#"DB_PASSWORD="two words" psql"#),
            "DB_PASSWORD=*** psql"
        );
        assert_eq!(masked("MY_SECRET='a b' run"), "MY_SECRET=*** run");
        assert_eq!(
            masked("export OPENAI_API_KEY=sk-1; make"),
            "export OPENAI_API_KEY=***; make"
        );
        assert_eq!(
            masked("GH_TOKEN=a SSH_PRIVATE_KEY=b MODE=fast ./go"),
            "GH_TOKEN=*** SSH_PRIVATE_KEY=*** MODE=fast ./go"
        );
    }

    #[test]
    fn a_secret_assignment_read_from_elsewhere_stays_visible() {
        for command in [
            "GH_TOKEN=$(gh auth token) gh pr list",
            "API_TOKEN=$TOKEN curl x",
            "API_TOKEN=\"$TOKEN\" curl x",
            "API_TOKEN=`cat t` curl x",
            "PATH=/bin:/usr/bin ls",
        ] {
            assert!(
                matches!(redact_args(command), Cow::Borrowed(_)),
                "{command}"
            );
        }
    }

    #[test]
    fn a_command_in_a_json_argument_is_masked() {
        assert_eq!(
            redact_args(r#"{"command":"API_TOKEN=abc123 curl -H \"X: y\" u"}"#),
            r#"{"command":"API_TOKEN=*** curl -H \"X: y\" u"}"#
        );
        assert_eq!(
            redact_args(r#"{"command":"PW_TOKEN=\"q w\" run"}"#),
            r#"{"command":"PW_TOKEN=*** run"}"#
        );
    }
}
