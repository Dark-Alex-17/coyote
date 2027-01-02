use std::fs;
use std::path::{Path, PathBuf};

pub fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

pub fn read(path: impl AsRef<Path>) -> String {
    let path = path.as_ref();
    // Line endings are normalised so the `\n`-anchored block and heading
    // searches the suites run hold on a CRLF checkout.
    fs::read_to_string(path)
        .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
        .replace("\r\n", "\n")
}

pub fn src(parts: &[&str]) -> String {
    let mut path = repo_root().join("src");
    for part in parts {
        path = path.join(part);
    }
    read(path)
}

/// Every `"..."` literal in `source`, in order, with `\"`, `\\` and `\n`
/// unescaped and a `\` line continuation (the backslash, the newline and the
/// next line's indentation) dropped the way rustc drops it.
pub fn string_literals(source: &str) -> Vec<String> {
    let mut literals = Vec::new();
    let mut chars = source.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        let mut literal = String::new();
        loop {
            match chars.next() {
                Some('"') => break,
                Some('\\') => match chars.next() {
                    Some(escaped @ ('"' | '\\')) => literal.push(escaped),
                    Some('n') => literal.push('\n'),
                    Some('\n') => {
                        while chars.peek().is_some_and(|c| c.is_whitespace()) {
                            chars.next();
                        }
                    }
                    other => panic!(
                        "unexpected escape {other:?} in {literal:?}; extend string_literals in tests/common/source_scan.rs"
                    ),
                },
                Some(c) => literal.push(c),
                None => panic!("unterminated string literal: {literal:?}"),
            }
        }
        literals.push(literal);
    }
    literals
}

/// Every `"..."` literal in `source`, in order, paired with the text that
/// follows its closing quote. `\"`, `\\` and `\n` are unescaped and a `\` line
/// continuation is dropped the way rustc drops it.
pub fn string_literals_with_rest(source: &str) -> Vec<(String, &str)> {
    let mut literals = Vec::new();
    let mut chars = source.char_indices().peekable();
    while let Some((_, c)) = chars.next() {
        if c != '"' {
            continue;
        }
        let mut literal = String::new();
        loop {
            match chars.next() {
                Some((at, '"')) => {
                    literals.push((literal, &source[at + 1..]));
                    break;
                }
                Some((_, '\\')) => match chars.next() {
                    Some((_, escaped @ ('"' | '\\'))) => literal.push(escaped),
                    Some((_, 'n')) => literal.push('\n'),
                    Some((_, '\n')) => {
                        while chars.peek().is_some_and(|(_, c)| c.is_whitespace()) {
                            chars.next();
                        }
                    }
                    other => panic!(
                        "unexpected escape {other:?} in {literal:?}; extend string_literals_with_rest in tests/common/source_scan.rs"
                    ),
                },
                Some((_, c)) => literal.push(c),
                None => panic!("unterminated string literal: {literal:?}"),
            }
        }
    }
    literals
}

/// The value of the string constant `name` in `source`, whatever its
/// visibility and whether it is typed `&str` or `&'static str`.
pub fn const_str(source: &str, name: &str) -> String {
    let head = format!("const {name}: &");
    let start = source
        .find(&head)
        .unwrap_or_else(|| panic!("the source declares {name}"));
    let rest = &source[start + head.len()..];
    let value = &rest[rest.find(" =").expect("a const has a value") + 2..];
    // Scanned quote by quote rather than for the first `";`, so a literal that
    // itself opens with `;` or holds `";` is read whole.
    let open = value
        .find('"')
        .unwrap_or_else(|| panic!("{name} is a string literal"));
    let mut close = None;
    let mut escaped = false;
    for (offset, c) in value[open + 1..].char_indices() {
        match (escaped, c) {
            (true, _) => escaped = false,
            (false, '\\') => escaped = true,
            (false, '"') => {
                close = Some(open + 1 + offset);
                break;
            }
            _ => {}
        }
    }
    let close = close.unwrap_or_else(|| panic!("{name} closes its string literal"));
    assert!(
        value[close + 1..].trim_start().starts_with(';'),
        "{name} ends with `;`"
    );
    let mut literals = string_literals(&value[..=close]);
    assert_eq!(literals.len(), 1, "{name} is one string literal");
    literals.remove(0)
}

/// The source of the function whose signature starts with `head` in
/// `source`, up to its closing brace: the first `}` standing alone on a line
/// at the function's own indentation.
pub fn fn_body(source: &str, head: &str) -> String {
    let start = source
        .find(head)
        .unwrap_or_else(|| panic!("the source defines {head}"));
    let indent: String = source[..start]
        .rsplit('\n')
        .next()
        .unwrap_or("")
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    let body = &source[start..];
    let close = format!("\n{indent}}}");
    let end = body
        .find(&close)
        .unwrap_or_else(|| panic!("{head} closes with `}}` on its own line"));
    body[..end].to_string()
}
