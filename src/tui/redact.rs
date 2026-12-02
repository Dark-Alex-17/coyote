//! Masks secret-looking values in a tool call's arguments where the
//! transcript and the thread views draw them. Only what is drawn is
//! masked: the arguments a tool runs with, what the model sees and what
//! a session saves keep every value.
//!
//! This is on-screen protection against a glance, not a scrubber: a
//! secret in a header such as `-H "Authorization: Bearer ..."`, a flag
//! such as `--password x` or a `user:pass@` URL still shows.

use fancy_regex::Regex;
use serde_json::Value;
use std::borrow::Cow;
use std::sync::LazyLock;

const MASK: &str = "***";

/// The words a key or a shell name holding a secret ends in, so
/// `github_token` and `client_secret` match while `max_tokens`,
/// `token_count` and `keyboard` do not.
const SECRET_WORDS: [&str; 11] = [
    "password",
    "passwd",
    "secret",
    "token",
    "apikey",
    "accesskey",
    "privatekey",
    "authorization",
    "credential",
    "credentials",
    "cookie",
];

/// Two words a key or a shell name holding a secret ends in, as in
/// `X-Api-Key`.
const SECRET_PAIRS: [(&str, &str); 4] = [
    ("api", "key"),
    ("access", "key"),
    ("private", "key"),
    ("secret", "key"),
];

/// A `NAME=value` assignment, the value double-quoted, single-quoted or
/// running to the next blank, shell operator or quote; the quote stops
/// it because a quote can wrap the whole assignment, as in
/// `-e "API_TOKEN=abc"`.
static ASSIGNMENT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\b([A-Za-z_][A-Za-z0-9_]*)=("(?:[^"\\]|\\.)*"|'[^']*'|[^\s;&|)'"]+)"#).unwrap()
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

/// Whether `key` ends in a secret word or pair, a trailing `id` aside so
/// `aws_access_key_id` counts.
fn secret_key(key: &str) -> bool {
    let mut words = words(key);
    if words.len() > 1 && words.last().is_some_and(|word| word == "id") {
        words.pop();
    }
    match words.as_slice() {
        [.., first, last] if SECRET_PAIRS.contains(&(first.as_str(), last.as_str())) => true,
        [.., last] => SECRET_WORDS.contains(&last.as_str()),
        [] => false,
    }
}

/// `key` lowercased and split into words at `_`, `-`, `.`, blanks and
/// camel-case humps, so `apiKey`, `API_KEY` and `HTTPApiKey` all end in
/// `api`, `key`.
fn words(key: &str) -> Vec<String> {
    let chars: Vec<char> = key.chars().collect();
    let mut words = Vec::new();
    let mut word = String::new();
    for (index, &c) in chars.iter().enumerate() {
        if matches!(c, '_' | '-' | '.') || c.is_whitespace() {
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
            continue;
        }
        if c.is_uppercase() && index > 0 {
            let before = chars[index - 1];
            let after = chars.get(index + 1).copied();
            let hump = before.is_lowercase()
                || before.is_ascii_digit()
                || (before.is_uppercase() && after.is_some_and(char::is_lowercase));
            if hump && !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        }
        word.extend(c.to_lowercase());
    }
    if !word.is_empty() {
        words.push(word);
    }
    words
}

fn mask_assignments(text: &str) -> Cow<'_, str> {
    let mut masked = String::new();
    let mut last = 0;
    for captures in ASSIGNMENT.captures_iter(text).flatten() {
        let (Some(name), Some(value)) = (captures.get(1), captures.get(2)) else {
            continue;
        };
        if !secret_key(name.as_str()) || !literal(value.as_str()) {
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
            "github_token",
            "X-Api-Key",
            "apiKey",
            "HTTPApiKey",
            "Authorization",
            "password",
            "client_secret",
            "db.password",
            "session cookie",
            "secret_key",
            "secretKey",
            "STRIPE_SECRET_KEY",
        ] {
            let args = serde_json::json!({ key: "s3cr3t" }).to_string();
            assert!(!redact_args(&args).contains("s3cr3t"), "{key}");
        }
    }

    #[test]
    fn a_key_that_only_contains_a_secret_word_is_left_alone() {
        for args in [
            r#"{"max_tokens": 500, "tokens": 3, "token_count": 2}"#,
            r#"{"cookies_path": "p", "keyboard": "us", "keys": ["a"]}"#,
            r#"{"maxTokens": 500, "tokenizer": "bpe", "secretary": "x"}"#,
            "MAX_TOKENS=4096 TOKENIZER=bpe ./run",
        ] {
            assert!(matches!(redact_args(args), Cow::Borrowed(_)), "{args}");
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
        assert_eq!(
            redact_args(r#"API_TOKEN=abc run {"path": "a"}"#),
            r#"API_TOKEN=*** run {"path": "a"}"#
        );
        assert_eq!(
            redact_args(r#"{"token": "a"} then {"path": "p"} then {"password": "b"}"#),
            r#"{"token":"***"} then {"path": "p"} then {"password":"***"}"#
        );
    }

    #[test]
    fn masking_masked_arguments_again_changes_nothing() {
        for args in [
            r#"{"user":"al","password":"hunter2","headers":{"X-Api-Key":"k"}}"#,
            r#"Call http {"token": "t1"} API_TOKEN="a b" MODE=x"#,
            r#"{"command":"docker run -e \"API_TOKEN=abc\" img"}"#,
            "export GH_TOKEN='x'; SECRET=y make",
        ] {
            let once = redact_args(args).into_owned();
            assert_eq!(redact_args(&once), once, "{args}");
        }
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
        assert_eq!(
            masked("APIKEY=a PASSWD=b CREDENTIAL=c COOKIE=d AUTHORIZATION=e ./go"),
            "APIKEY=*** PASSWD=*** CREDENTIAL=*** COOKIE=*** AUTHORIZATION=*** ./go"
        );
        assert_eq!(
            masked("SECRET_KEY=a STRIPE_SECRET_KEY=b ./go"),
            "SECRET_KEY=*** STRIPE_SECRET_KEY=*** ./go"
        );
    }

    #[test]
    fn a_quote_around_the_whole_assignment_stays_after_the_mask() {
        let masked = |command: &str| redact_args(command).into_owned();
        assert_eq!(
            masked(r#"docker run -e "API_TOKEN=abc" img"#),
            r#"docker run -e "API_TOKEN=***" img"#
        );
        assert_eq!(
            masked("docker run -e 'API_TOKEN=abc' img"),
            "docker run -e 'API_TOKEN=***' img"
        );
        assert_eq!(
            masked(r#"{"command":"docker run -e \"API_TOKEN=abc\" img"}"#),
            r#"{"command":"docker run -e \"API_TOKEN=***\" img"}"#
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
