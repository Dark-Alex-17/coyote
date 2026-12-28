//! One token-aware reader of the crate's own source for the fitness tests that scan it:
//! production code with comments and test modules removed, code with its test modules
//! kept, the comment and prose lines of a file, the planning-vocabulary and ASCII
//! matchers, a Rust file walker and a function finder.
//!
//! A test module is found syntactically: an in-line `mod x { .. }` whose attributes gate it
//! on `test`, and a whole file whose declaring parent gates its `mod x;` on `test`, which
//! makes every module below it test code as well.
//!
//! The strings the scanners look for live in `needles`, and the vocabulary matchers spell
//! theirs as plain literals. No needle scan reads them back: this file sits outside
//! `src/mesh` and `rust_files` skips it by path. The comment scans do read this file, so
//! a needle stays inside a string literal and never appears in a comment.

use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};

/// The file holding the needles, skipped by `rust_files` wherever a walk starts.
const SCANNER_FILE: &str = "src/source_scan.rs";

/// What the source scans search for, spelled once here so the scanning tests themselves
/// never contain them.
pub(crate) mod needles {
    /// The REPL request context type, its module and its path: the mesh module names none.
    pub(crate) const REQUEST_CTX: [&str; 3] = [
        "RequestContext",
        "request_context",
        "crate::config::request_context",
    ];
    /// The transport config constructor, which only the stamp-pinning helper calls.
    pub(crate) const TRANSPORT_CONFIG_NEW: &str = "TransportConfig::new(";
    /// The announce magic from before the SCOPE rename.
    pub(crate) const PRE_SCOPE_MAGIC: &str = "COYM";
    /// The program name as a quoted string, as the old destination application spelled it.
    pub(crate) const PRE_SCOPE_APP_NAME: &str = "\"coyote\"";
    /// The old destination aspect and LXMF type tag prefixes.
    pub(crate) const PRE_SCOPE_NAMES: [&str; 3] = ["coyote.mesh", "coyote.peer/", "coyote.knock/"];
    /// Code-side coinages a user-facing mesh string must not carry.
    pub(crate) const BANNED_WORDS: [&str; 3] = ["DefaultClosed", "record-less", "told apart"];
    /// The prefix of a hex byte in a user-facing string.
    pub(crate) const HEX_PREFIX: &str = "0x";
    /// The request errors' refusal code format: a hex byte in parentheses after its name.
    pub(crate) const CODE_IN_PARENS: &str = "{name} (0x{:02x})";
    /// The access refusal code.
    pub(crate) const NO_ACCESS: &str = "RefusalCode::NoAccess";
    /// A refused request carrying the access refusal code.
    pub(crate) const NO_ACCESS_REFUSED: &str = "RequestError::Refused(RefusalCode::NoAccess)";
    /// Platform gates and skipped tests, none of which the fuzz harness may use.
    pub(crate) const PLATFORM_GATES: [&str; 5] = [
        "cfg(unix)",
        "cfg(windows)",
        "target_os",
        "std::os::",
        "#[ignore",
    ];
}

/// A function definition the function finders return: its file, the 1-based line of its
/// `fn`, and its text from the start of that line through the closing brace.
#[derive(Debug)]
pub(crate) struct Function {
    pub(crate) path: PathBuf,
    pub(crate) line: usize,
    pub(crate) text: String,
}

/// The production code of the file at `path`, line for line: `production_lines` of its
/// source, or every line empty when the file is itself a test module (`is_test_file`).
pub(crate) fn production_code(path: &Path) -> Vec<String> {
    let source = read(path);
    if is_test_file(path) {
        return vec![String::new(); source.lines().count()];
    }
    production_from(&source, Comments::Drop).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

/// `source` line for line, so line numbers hold, with comments removed, raw strings read
/// as plain ones (`plain_strings`) and every test module blanked, from the line of its
/// gating attribute through the line of its closing brace or `;`. A test module whose
/// closing brace is missing is a scanner fault, so it panics rather than scanning a guess.
pub(crate) fn production_lines(source: &str) -> Vec<String> {
    production_from(source, Comments::Drop).unwrap_or_else(|e| panic!("{e}"))
}

/// `production_lines` with the doc comments (`///`, `//!`, `/** */`, `/*! */`) kept in
/// place, for a scan that holds rendered text to a rule: rustdoc and `clap` help are
/// read by a user, a plain comment is not.
/// A kept doc comment is copied verbatim, its quotes and raw strings not tokenized, so the
/// output is for line scans only, never for `braced_body`, `attributes_start` or the
/// function finders.
pub(crate) fn production_lines_with_docs(source: &str) -> Vec<String> {
    production_from(source, Comments::KeepDocs).unwrap_or_else(|e| panic!("{e}"))
}

fn production_from(source: &str, comments: Comments) -> Result<Vec<String>, String> {
    let code = rewrite(source, Comments::Drop);
    let modules = test_modules(&code)?;
    let text = match comments {
        Comments::Drop => code,
        kept => rewrite(source, kept),
    };
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();
    for module in modules {
        for line in &mut lines[module.lines] {
            line.clear();
        }
    }
    Ok(lines)
}

/// The code of the file at `path`, line for line, with comments removed and raw strings
/// read as plain ones as in `production_lines`, but with its in-line test modules kept,
/// for a scan that pins test code. A file that is test code as a whole keeps every line
/// too, since `is_test_file` is never consulted. It panics on the needle file, which no
/// scan reads.
pub(crate) fn code(path: &Path) -> Vec<String> {
    assert!(
        !path.ends_with(SCANNER_FILE),
        "{} is the needle file, which no scan reads",
        path.display()
    );
    rewrite(&read(path), Comments::Drop)
        .lines()
        .map(str::to_string)
        .collect()
}

/// `source` with every raw string literal (`r"..."`, `r#"..."#`, `br"..."`) rewritten as a
/// plain literal of the same length: the `r` and the `#`s become spaces, and inside the
/// body a `"` becomes `'` and a `\` becomes `/`, so a quote-and-escape scanner reads it as
/// one string. Comments and line breaks are kept.
pub(crate) fn plain_strings(source: &str) -> String {
    rewrite(source, Comments::Keep)
}

/// The body of every string literal in comment-free `code`, as `production_code` returns
/// it, each beside the 1-based line of its opening quote, escapes left as written. Char
/// literals, byte strings and the literals inside an invocation of one of
/// `skipped_macros` (`name!(..)`) are left out. A skipped invocation that never closes is
/// a scanner fault and panics with its line.
pub(crate) fn string_literals(code: &str, skipped_macros: &[&str]) -> Vec<(usize, String)> {
    let bytes = code.as_bytes();
    let literal = literal_mask(code);
    let mut skipped = vec![false; bytes.len()];
    for name in skipped_macros {
        let call = format!("{name}!(");
        for (at, _) in code.match_indices(&call) {
            if literal[at] || !is_word_boundary(at.checked_sub(1).and_then(|b| bytes.get(b))) {
                continue;
            }
            let open = at + call.len() - 1;
            let end = closing(bytes, &literal, open, (b'(', b')')).unwrap_or_else(|| {
                panic!(
                    "line {}: no closing parenthesis for `{name}!`",
                    code[..at].matches('\n').count() + 1
                )
            });
            skipped[open..=end].fill(true);
        }
    }
    let mut literals = Vec::new();
    let (mut at, mut line) = (0, 1);
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                let start = at;
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                let end = at.min(bytes.len());
                let byte_string = start.checked_sub(1).is_some_and(|b| {
                    bytes[b] == b'b'
                        && is_word_boundary(b.checked_sub(1).and_then(|p| bytes.get(p)))
                });
                if !byte_string && !skipped[start] {
                    literals.push((line, code[start + 1..end].to_string()));
                }
                line += code[start..end].matches('\n').count();
                at = end + 1;
            }
            b'\'' => at += char_or_lifetime_len(code, at),
            b'\n' => {
                line += 1;
                at += 1;
            }
            _ => at += 1,
        }
    }
    literals
}

/// Whether the file at `path` is a test module as a whole: its declaring parent (the
/// sibling `mod.rs`, the directory's `<dir>.rs`, or `main.rs`/`lib.rs`) gates its `mod`
/// declaration on `test`, or the parent is itself a test file. `#[path]` is not followed.
pub(crate) fn is_test_file(path: &Path) -> bool {
    let Some((parent, name)) = declaring_file(path) else {
        return false;
    };
    let code = rewrite(&read(&parent), Comments::Drop);
    let modules = test_modules(&code).unwrap_or_else(|e| panic!("{}: {e}", parent.display()));
    modules
        .iter()
        .any(|module| module.out_of_line && module.name == name)
        || is_test_file(&parent)
}

/// Every `.rs` file under `roots`, each a file or a directory, in path order, without the
/// needle file.
pub(crate) fn rust_files(roots: &[&Path]) -> Vec<PathBuf> {
    fn walk(path: &Path, out: &mut Vec<PathBuf>) {
        if path.is_dir() {
            let mut entries: Vec<PathBuf> = std::fs::read_dir(path)
                .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
                .map(|entry| entry.expect("dir entry").path())
                .collect();
            entries.sort();
            for entry in entries {
                walk(&entry, out);
            }
        } else if path.extension().is_some_and(|ext| ext == "rs") && !path.ends_with(SCANNER_FILE) {
            out.push(path.to_path_buf());
        }
    }
    let mut out = Vec::new();
    for root in roots {
        assert!(root.exists(), "{} does not exist", root.display());
        walk(root, &mut out);
    }
    out
}

/// The files of the module `name` declared in `dir`: `<dir>/<name>.rs` and every `.rs`
/// file under `<dir>/<name>/`, without the needle file as in `rust_files`, so a scan keyed
/// by the module still reads code moved into a child file. A module with neither is a
/// wrong key, so it panics, as do a missing `dir` and a module that is only the needle
/// file.
pub(crate) fn module_files(dir: &Path, name: &str) -> Vec<PathBuf> {
    assert!(dir.is_dir(), "{} does not exist", dir.display());
    let file = dir.join(format!("{name}.rs"));
    let children = dir.join(name);
    let mut files = Vec::new();
    if file.is_file() && !file.ends_with(SCANNER_FILE) {
        files.push(file.clone());
    }
    if children.is_dir() {
        files.extend(rust_files(&[&children]));
    }
    assert!(
        !(files.is_empty() && file.is_file()),
        "module `{name}` in {} is the needle file, which no scan reads",
        dir.display()
    );
    assert!(!files.is_empty(), "no module `{name}` in {}", dir.display());
    files
}

/// The production code of every file of the module `name` declared in `dir`, in
/// `module_files` order, each beside its path for a failure message.
pub(crate) fn module_code(dir: &Path, name: &str) -> Vec<(PathBuf, Vec<String>)> {
    module_files(dir, name)
        .into_iter()
        .map(|path| {
            let lines = production_code(&path);
            (path, lines)
        })
        .collect()
}

/// `module_code` as one text, its files joined in order, for a scan that finds or counts
/// a needle anywhere in the module.
pub(crate) fn module_text(dir: &Path, name: &str) -> String {
    module_code(dir, name)
        .into_iter()
        .flat_map(|(_, lines)| lines)
        .collect::<Vec<_>>()
        .join("\n")
}

/// The one `fn name` with a body in the production code under `roots`. A name defined in
/// several places is an error listing every candidate as `path:line`, so the caller
/// narrows `roots` rather than scanning the wrong definition. The error prints each path
/// as `crate_relative` does.
pub(crate) fn functions_named(name: &str, roots: &[&Path]) -> Result<Function, String> {
    let mut found = function_definitions_named(name, roots);
    let shown_roots = || {
        roots
            .iter()
            .map(|root| crate_relative(root))
            .collect::<Vec<_>>()
            .join(", ")
    };
    match found.len() {
        0 => Err(format!(
            "no `fn {name}` in the production code under {}",
            shown_roots()
        )),
        1 => Ok(found.remove(0)),
        count => Err(format!(
            "`fn {name}` is defined {count} times under {}: {}",
            shown_roots(),
            found
                .iter()
                .map(|function| format!("{}:{}", crate_relative(&function.path), function.line))
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

/// `path` relative to this crate's root, `/`-joined, as a failure message prints it. A
/// path outside the crate is printed whole.
pub(crate) fn crate_relative(path: &Path) -> String {
    relative_to(Path::new(env!("CARGO_MANIFEST_DIR")), path)
}

/// `path` relative to `root`, `/`-joined. A path outside `root` is printed whole.
pub(crate) fn relative_to(root: &Path, path: &Path) -> String {
    match path.strip_prefix(root) {
        Ok(relative) => relative
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/"),
        Err(_) => path.display().to_string(),
    }
}

/// Every `fn name` with a body in the production code under `roots`, in the order
/// `rust_files` walks `roots`, for a name with several definitions that the caller tells
/// apart by their text.
pub(crate) fn function_definitions_named(name: &str, roots: &[&Path]) -> Vec<Function> {
    let mut found = Vec::new();
    for path in rust_files(roots) {
        let code = production_code(&path).join("\n");
        for (line, text) in function_definitions(&code, name) {
            found.push(Function {
                path: path.clone(),
                line,
                text,
            });
        }
    }
    found
}

/// Where the attributes of the item at `item_at` in comment-free `code` begin: every
/// `#[..]` and `#![..]` between the previous item and `item_at`, across blank lines and
/// the lines a dropped doc comment leaves empty. An item without attributes begins at
/// `item_at`.
pub(crate) fn attributes_start(code: &str, item_at: usize) -> usize {
    let bytes = code.as_bytes();
    let literal = literal_mask(code);
    let mut start = item_at;
    loop {
        let end = code[..start].trim_end().len();
        if end == 0 || bytes[end - 1] != b']' || literal[end - 1] {
            return start;
        }
        let Some(open) = opening(bytes, &literal, end - 1, (b'[', b']')) else {
            return start;
        };
        start = match (open.checked_sub(2), open.checked_sub(1)) {
            (Some(hash), Some(bang)) if bytes[bang] == b'!' && bytes[hash] == b'#' => hash,
            (_, Some(hash)) if bytes[hash] == b'#' => hash,
            _ => return start,
        };
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
}

/// The text of comment-free `code` from the `{` at `open` through its closing `}`,
/// skipping braces inside string and char literals. Raw strings must already be plain, as
/// the `code` reader and `production_lines` leave them. `None` when `open` is not a `{` or
/// is one inside a literal, or the brace never closes.
pub(crate) fn braced_body(code: &str, open: usize) -> Option<&str> {
    let literal = literal_mask(code);
    if code.as_bytes().get(open) != Some(&b'{') || literal[open] {
        return None;
    }
    let close = closing(code.as_bytes(), &literal, open, (b'{', b'}'))?;
    Some(&code[open..=close])
}

/// The file declaring the module `path` holds, and that module's name. A crate root
/// declares nothing above it.
fn declaring_file(path: &Path) -> Option<(PathBuf, String)> {
    let file = path.file_name()?.to_str()?;
    let dir = path.parent()?;
    let (module_dir, name) = match file {
        "main.rs" | "lib.rs" => return None,
        "mod.rs" => (dir.parent()?, dir.file_name()?.to_str()?),
        _ => (dir, file.strip_suffix(".rs")?),
    };
    [
        module_dir.join("mod.rs"),
        module_dir.with_extension("rs"),
        module_dir.join("main.rs"),
        module_dir.join("lib.rs"),
    ]
    .into_iter()
    .find(|candidate| candidate.as_path() != path && candidate.is_file())
    .map(|parent| (parent, name.to_string()))
}

#[derive(Clone, Copy, PartialEq)]
enum Comments {
    Keep,
    KeepDocs,
    Drop,
}

/// `source` with raw strings made plain (see `plain_strings`) and, under `Comments::Drop`,
/// every comment removed but its line breaks, or under `Comments::KeepDocs` every comment
/// but a doc comment. String and char literals are tracked across lines so a `//` or `/*`
/// inside one is not a comment.
fn rewrite(source: &str, comments: Comments) -> String {
    enum State {
        Code,
        Str,
        RawStr(usize),
        Block(usize, bool),
    }
    let keeps = |doc: bool| comments == Comments::Keep || (doc && comments == Comments::KeepDocs);
    let bytes = source.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut state = State::Code;
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        match state {
            State::Code => {
                let rest = &bytes[at..];
                if rest.starts_with(b"//") {
                    let end = at + rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
                    let doc = rest.starts_with(b"//!")
                        || (rest.starts_with(b"///") && !rest.starts_with(b"////"));
                    if keeps(doc) {
                        out.extend_from_slice(&bytes[at..end]);
                    }
                    at = end;
                } else if rest.starts_with(b"/*") {
                    let doc = rest.starts_with(b"/*!")
                        || (rest.starts_with(b"/**") && !matches!(rest.get(3), Some(b'*' | b'/')));
                    let keep = keeps(doc);
                    if keep {
                        out.extend_from_slice(b"/*");
                    }
                    state = State::Block(1, keep);
                    at += 2;
                } else if byte == b'"' {
                    out.push(byte);
                    state = State::Str;
                    at += 1;
                } else if let Some((opener, hashes)) = raw_string_opener(bytes, at) {
                    let prefix = opener - hashes - 2;
                    out.extend_from_slice(&bytes[at..at + prefix]);
                    out.extend(std::iter::repeat_n(b' ', 1 + hashes));
                    out.push(b'"');
                    state = State::RawStr(hashes);
                    at += opener;
                } else if byte == b'\'' {
                    let len = char_or_lifetime_len(source, at);
                    out.extend_from_slice(&bytes[at..at + len]);
                    at += len;
                } else {
                    out.push(byte);
                    at += 1;
                }
            }
            State::Str => {
                let len = if byte == b'\\' && at + 1 < bytes.len() {
                    2
                } else {
                    1
                };
                out.extend_from_slice(&bytes[at..at + len]);
                if byte == b'"' {
                    state = State::Code;
                }
                at += len;
            }
            State::RawStr(hashes) => {
                if byte == b'"'
                    && bytes[at + 1..].iter().take_while(|b| **b == b'#').count() >= hashes
                {
                    out.push(b'"');
                    out.extend(std::iter::repeat_n(b' ', hashes));
                    state = State::Code;
                    at += 1 + hashes;
                } else {
                    out.push(match byte {
                        b'"' => b'\'',
                        b'\\' => b'/',
                        other => other,
                    });
                    at += 1;
                }
            }
            State::Block(depth, keep) => {
                let rest = &bytes[at..];
                let step = if rest.starts_with(b"/*") {
                    state = State::Block(depth + 1, keep);
                    2
                } else if rest.starts_with(b"*/") {
                    state = if depth == 1 {
                        State::Code
                    } else {
                        State::Block(depth - 1, keep)
                    };
                    2
                } else {
                    1
                };
                if keep {
                    out.extend_from_slice(&bytes[at..at + step]);
                } else if byte == b'\n' {
                    out.push(byte);
                }
                at += step;
            }
        }
    }
    String::from_utf8(out).expect("only ASCII bytes are rewritten or dropped whole")
}

/// Where `bytes[at]` opens a raw string (`r"`, `r#"`, `br"`, `cr##"`), the length of the
/// opener and its hash count. A preceding identifier byte means `r` is part of a name.
fn raw_string_opener(bytes: &[u8], at: usize) -> Option<(usize, usize)> {
    let identifier_before = at
        .checked_sub(1)
        .and_then(|before| bytes.get(before))
        .is_some_and(|b| b.is_ascii_alphanumeric() || *b == b'_');
    if identifier_before {
        return None;
    }
    let mut end = at;
    if matches!(bytes[end], b'b' | b'c') {
        end += 1;
    }
    if bytes.get(end) != Some(&b'r') {
        return None;
    }
    end += 1;
    let hashes = bytes[end..].iter().take_while(|b| **b == b'#').count();
    end += hashes;
    (bytes.get(end) == Some(&b'"')).then_some((end + 1 - at, hashes))
}

/// The length of the char literal or lifetime opened by the `'` at `at`: an escape runs
/// to the next `'`, a single char closed by `'` is a literal, anything else is a lifetime.
fn char_or_lifetime_len(source: &str, at: usize) -> usize {
    let rest = &source[at + 1..];
    let mut chars = rest.chars();
    match chars.next() {
        Some('\\') => {
            chars.next();
            let consumed = rest.len() - chars.as_str().len();
            match chars.as_str().find('\'') {
                Some(close) => 1 + consumed + close + 1,
                None => 1,
            }
        }
        Some(c) if c != '\'' && chars.next() == Some('\'') => 1 + c.len_utf8() + 1,
        _ => 1,
    }
}

/// Which bytes of comment-free `code` belong to a string or char literal, quotes included.
/// Raw strings must already be plain.
fn literal_mask(code: &str) -> Vec<bool> {
    let bytes = code.as_bytes();
    let mut mask = vec![false; bytes.len()];
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'"' => {
                let start = at;
                at += 1;
                while at < bytes.len() && bytes[at] != b'"' {
                    at += if bytes[at] == b'\\' { 2 } else { 1 };
                }
                at = (at + 1).min(bytes.len());
                mask[start..at].fill(true);
            }
            b'\'' => {
                let len = char_or_lifetime_len(code, at);
                if len > 1 {
                    mask[at..at + len].fill(true);
                }
                at += len;
            }
            _ => at += 1,
        }
    }
    mask
}

/// The index of the `pair.1` closing the `pair.0` at `open`, outside literals. `None` when
/// it never closes, or a `pair.1` comes before any `pair.0`.
fn closing(bytes: &[u8], literal: &[bool], open: usize, pair: (u8, u8)) -> Option<usize> {
    let mut depth = 0usize;
    for at in open..bytes.len() {
        if literal[at] {
            continue;
        }
        if bytes[at] == pair.0 {
            depth += 1;
        } else if bytes[at] == pair.1 {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(at);
            }
        }
    }
    None
}

/// The index of the `pair.0` opening the `pair.1` at `close`, outside literals. `None`
/// when it never opens, or the walk back meets a `pair.0` before any `pair.1`.
fn opening(bytes: &[u8], literal: &[bool], close: usize, pair: (u8, u8)) -> Option<usize> {
    let mut depth = 0usize;
    for at in (0..=close).rev() {
        if literal[at] {
            continue;
        }
        if bytes[at] == pair.1 {
            depth += 1;
        } else if bytes[at] == pair.0 {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                return Some(at);
            }
        }
    }
    None
}

fn skip_whitespace(code: &str, at: usize) -> usize {
    code.len() - code[at..].trim_start().len()
}

fn is_identifier_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

/// Whether `code[at..]` starts with the keyword `word`, not a longer identifier.
fn keyword_at(code: &str, at: usize, word: &str) -> bool {
    code[at..].starts_with(word)
        && !code
            .as_bytes()
            .get(at + word.len())
            .copied()
            .is_some_and(is_identifier_byte)
}

/// An attribute body (between `#[` and `]`) that gates on `test`: `cfg(test)`, or an
/// `all(..)` with `test` among its top-level predicates.
fn is_test_cfg(attribute: &str) -> bool {
    let compact: String = attribute.chars().filter(|c| !c.is_whitespace()).collect();
    let Some(predicate) = compact
        .strip_prefix("cfg(")
        .and_then(|rest| rest.strip_suffix(')'))
    else {
        return false;
    };
    predicate == "test"
        || predicate
            .strip_prefix("all(")
            .and_then(|rest| rest.strip_suffix(')'))
            .is_some_and(|list| list.split(',').any(|part| part == "test"))
}

/// A module gated on `test`: its name, whether it is a `mod x;` declaration, and the
/// 0-based lines from its gating attribute through its closing brace or `;`.
struct TestModule {
    name: String,
    out_of_line: bool,
    lines: RangeInclusive<usize>,
}

/// Every module in comment-free `code` whose attributes gate it on `test`, at any
/// indentation, with other attributes, a visibility and blank lines allowed between the
/// gate and `mod`. A gate on any other item is not a test module.
fn test_modules(code: &str) -> Result<Vec<TestModule>, String> {
    let bytes = code.as_bytes();
    let literal = literal_mask(code);
    let line_of = |at: usize| bytes[..at].iter().filter(|b| **b == b'\n').count();
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(offset) = code[from..].find("#[") {
        let start = from + offset;
        if literal[start] {
            from = start + 1;
            continue;
        }
        let Some(close) = closing(bytes, &literal, start + 1, (b'[', b']')) else {
            break;
        };
        from = close + 1;
        if !is_test_cfg(&code[start + 2..close]) {
            continue;
        }
        let mut at = skip_whitespace(code, close + 1);
        while code[at..].starts_with("#[") {
            let Some(end) = closing(bytes, &literal, at + 1, (b'[', b']')) else {
                break;
            };
            at = skip_whitespace(code, end + 1);
        }
        if keyword_at(code, at, "pub") {
            at = skip_whitespace(code, at + "pub".len());
            if bytes.get(at) == Some(&b'(') {
                let Some(end) = closing(bytes, &literal, at, (b'(', b')')) else {
                    continue;
                };
                at = skip_whitespace(code, end + 1);
            }
        }
        if !keyword_at(code, at, "mod") {
            continue;
        }
        let name_at = skip_whitespace(code, at + "mod".len());
        let name_len = bytes[name_at..]
            .iter()
            .take_while(|b| is_identifier_byte(**b))
            .count();
        let after_name = skip_whitespace(code, name_at + name_len);
        let end = match bytes.get(after_name) {
            Some(b';') => after_name,
            Some(b'{') => closing(bytes, &literal, after_name, (b'{', b'}')).ok_or_else(|| {
                format!(
                    "line {}: no closing brace for the test module",
                    line_of(after_name) + 1
                )
            })?,
            _ => continue,
        };
        found.push(TestModule {
            name: code[name_at..name_at + name_len].to_string(),
            out_of_line: bytes[end] == b';',
            lines: line_of(start)..=line_of(end),
        });
        from = end + 1;
    }
    Ok(found)
}

/// (1-based line, text) of each `fn name` with a body in `code`, the text running from the
/// start of the `fn` line through the closing brace. A bodiless declaration ends in `;`
/// outside the signature's parentheses and brackets and is skipped.
fn function_definitions(code: &str, name: &str) -> Vec<(usize, String)> {
    let bytes = code.as_bytes();
    let literal = literal_mask(code);
    let mut out = Vec::new();
    for (at, _) in code.match_indices("fn ") {
        let word_start = at
            .checked_sub(1)
            .is_none_or(|before| !is_identifier_byte(bytes[before]));
        if literal[at] || !word_start {
            continue;
        }
        let name_at = skip_whitespace(code, at + 2);
        if !code[name_at..].starts_with(name) {
            continue;
        }
        let after_name = skip_whitespace(code, name_at + name.len());
        if !matches!(bytes.get(after_name), Some(b'(' | b'<')) {
            continue;
        }
        let mut depth = 0usize;
        let body = (after_name..bytes.len()).find(|&index| {
            if literal[index] {
                return false;
            }
            match bytes[index] {
                b'(' | b'[' => depth += 1,
                b')' | b']' => depth = depth.saturating_sub(1),
                b'{' | b';' => return depth == 0,
                _ => {}
            }
            false
        });
        let Some(open) = body.filter(|open| bytes[*open] == b'{') else {
            continue;
        };
        let Some(close) = closing(bytes, &literal, open, (b'{', b'}')) else {
            continue;
        };
        let line_start = code[..at].rfind('\n').map_or(0, |newline| newline + 1);
        let line = code[..at].matches('\n').count() + 1;
        out.push((line, code[line_start..=close].to_string()));
    }
    out
}

#[derive(Clone, Copy, PartialEq)]
enum Flavour {
    Plain,
    Python,
    PowerShell,
}

enum Class {
    Rust,
    Hash(Flavour),
    Markdown,
    Opaque,
}

fn class_of(path: &str) -> Class {
    let name = path.rsplit('/').next().unwrap_or(path);
    if name == "Dockerfile" {
        return Class::Hash(Flavour::Plain);
    }
    match name.rsplit_once('.').map(|(_, extension)| extension) {
        Some("rs") => Class::Rust,
        Some("py") => Class::Hash(Flavour::Python),
        Some("ps1") => Class::Hash(Flavour::PowerShell),
        Some("sh" | "yaml" | "yml" | "toml" | "tmpl" | "config") => Class::Hash(Flavour::Plain),
        Some("md") => Class::Markdown,
        _ => Class::Opaque,
    }
}

/// The comment text of `source`, keyed by 1-based line, for the file class `path` names:
/// Rust line and block comments, `#` comments of shell, YAML, TOML, Python and PowerShell
/// files, and the prose of a markdown file. Other files have none.
pub(crate) fn comment_lines(path: &str, source: &str) -> Vec<(usize, String)> {
    match class_of(path) {
        Class::Rust => rust_comment_lines(source),
        Class::Hash(flavour) => hash_comment_lines(source, flavour),
        Class::Markdown => prose_lines(source),
        Class::Opaque => Vec::new(),
    }
}

fn push_text(out: &mut Vec<(usize, String)>, line: usize, text: &str) {
    let text = text.trim();
    if !text.is_empty() {
        out.push((line, text.to_string()));
    }
}

/// Comments come without the `//`, `///`, `//!`, `/*`, `*/` markers. String, raw string
/// and char literals are tracked across lines so a `//` or `/*` inside one is not a
/// comment; `#[doc = "..."]` is a string.
fn rust_comment_lines(source: &str) -> Vec<(usize, String)> {
    enum State {
        Code,
        Str,
        RawStr(usize),
        Block(usize),
    }
    let bytes = source.as_bytes();
    let mut out = Vec::new();
    let mut state = State::Code;
    let mut line = 1;
    let mut block_start = 0;
    let mut at = 0;
    while at < bytes.len() {
        let byte = bytes[at];
        if byte == b'\n' {
            if let State::Block(_) = state {
                push_text(&mut out, line, &source[block_start..at]);
                block_start = at + 1;
            }
            line += 1;
            at += 1;
            continue;
        }
        match state {
            State::Code => {
                let rest = &bytes[at..];
                if rest.starts_with(b"//") {
                    let end = at + rest.iter().position(|b| *b == b'\n').unwrap_or(rest.len());
                    let text = source[at + 2..end].trim_start_matches('/');
                    push_text(&mut out, line, text.strip_prefix('!').unwrap_or(text));
                    at = end;
                } else if rest.starts_with(b"/*") {
                    state = State::Block(1);
                    at += 2;
                    block_start = at;
                } else if byte == b'"' {
                    state = State::Str;
                    at += 1;
                } else if let Some((opener, hashes)) = raw_string_opener(bytes, at) {
                    state = State::RawStr(hashes);
                    at += opener;
                } else if byte == b'\'' {
                    at += char_or_lifetime_len(source, at);
                } else {
                    at += 1;
                }
            }
            State::Str => match byte {
                b'\\' if bytes.get(at + 1) != Some(&b'\n') => at += 2,
                b'"' => {
                    state = State::Code;
                    at += 1;
                }
                _ => at += 1,
            },
            State::RawStr(hashes) => {
                if byte == b'"'
                    && bytes[at + 1..].iter().take_while(|b| **b == b'#').count() >= hashes
                {
                    state = State::Code;
                    at += 1 + hashes;
                } else {
                    at += 1;
                }
            }
            State::Block(depth) => {
                let rest = &bytes[at..];
                if rest.starts_with(b"/*") {
                    state = State::Block(depth + 1);
                    at += 2;
                } else if rest.starts_with(b"*/") {
                    if depth == 1 {
                        push_text(&mut out, line, &source[block_start..at]);
                        state = State::Code;
                    } else {
                        state = State::Block(depth - 1);
                    }
                    at += 2;
                } else {
                    at += 1;
                }
            }
        }
    }
    out
}

/// Bytes consumed by a quoted string after its opening `quote`, closing quote included;
/// an unclosed string runs to the end of the line.
fn quoted_len(rest: &[u8], quote: u8, escape: Option<u8>) -> usize {
    let mut at = 0;
    while at < rest.len() {
        if Some(rest[at]) == escape {
            at += 2;
        } else if rest[at] == quote {
            return at + 1;
        } else {
            at += 1;
        }
    }
    rest.len()
}

/// Text after a `#` that stands at line start or after whitespace, outside quotes, so
/// `$#`, `${#x}` and `url#frag` are code. Python adds triple-quoted strings; PowerShell
/// adds `<# ... #>` block comments (every line inside is comment text) and here-strings.
fn hash_comment_lines(source: &str, flavour: Flavour) -> Vec<(usize, String)> {
    enum State {
        Code,
        Triple(&'static str),
        Block,
        HereString(u8),
    }
    let escape = |quote: u8| match (flavour, quote) {
        (Flavour::Python, _) | (Flavour::Plain, b'"') => Some(b'\\'),
        (Flavour::PowerShell, b'"') => Some(b'`'),
        _ => None,
    };
    let mut out = Vec::new();
    let mut state = State::Code;
    for (index, raw) in source.lines().enumerate() {
        let number = index + 1;
        let mut line = raw;
        loop {
            match state {
                State::Triple(delimiter) => match line.find(delimiter) {
                    Some(close) => {
                        line = &line[close + delimiter.len()..];
                        state = State::Code;
                    }
                    None => break,
                },
                State::HereString(quote) => {
                    if raw.as_bytes().first() == Some(&quote)
                        && raw.as_bytes().get(1) == Some(&b'@')
                    {
                        line = &raw[2..];
                        state = State::Code;
                    } else {
                        break;
                    }
                }
                State::Block => match line.find("#>") {
                    Some(close) => {
                        push_text(&mut out, number, &line[..close]);
                        line = &line[close + 2..];
                        state = State::Code;
                    }
                    None => {
                        push_text(&mut out, number, line);
                        break;
                    }
                },
                State::Code => {
                    let bytes = line.as_bytes();
                    let mut at = 0;
                    let mut next = None;
                    while at < bytes.len() && next.is_none() {
                        if !line.is_char_boundary(at) {
                            at += 1;
                            continue;
                        }
                        let byte = bytes[at];
                        let rest = &line[at..];
                        let triple = ["\"\"\"", "'''"].into_iter().find(|delimiter| {
                            flavour == Flavour::Python && rest.starts_with(delimiter)
                        });
                        if let Some(delimiter) = triple {
                            match rest[3..].find(delimiter) {
                                Some(close) => at += 3 + close + 3,
                                None => next = Some(State::Triple(delimiter)),
                            }
                        } else if flavour == Flavour::PowerShell && rest.starts_with("<#") {
                            match rest[2..].find("#>") {
                                Some(close) => {
                                    push_text(&mut out, number, &rest[2..2 + close]);
                                    at += 2 + close + 2;
                                }
                                None => {
                                    push_text(&mut out, number, &rest[2..]);
                                    next = Some(State::Block);
                                }
                            }
                        } else if flavour == Flavour::PowerShell
                            && (rest.starts_with("@\"") || rest.starts_with("@'"))
                            && rest[2..].trim().is_empty()
                        {
                            next = Some(State::HereString(bytes[at + 1]));
                        } else if byte == b'\'' || byte == b'"' {
                            at += 1 + quoted_len(&bytes[at + 1..], byte, escape(byte));
                        } else if byte == b'#' && (at == 0 || bytes[at - 1].is_ascii_whitespace()) {
                            push_text(&mut out, number, &rest[1..]);
                            at = bytes.len();
                        } else {
                            at += 1;
                        }
                    }
                    match next {
                        Some(entered) => {
                            state = entered;
                            line = "";
                        }
                        None => break,
                    }
                }
            }
        }
    }
    out
}

/// Markdown prose lines outside ``` and ~~~ fences, keyed by 1-based line, with inline
/// code spans replaced by a space.
pub(crate) fn prose_lines(source: &str) -> Vec<(usize, String)> {
    let mut fence: Option<&str> = None;
    let mut out = Vec::new();
    for (index, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        match fence {
            Some(marker) => {
                if trimmed.starts_with(marker) {
                    fence = None;
                }
            }
            None => match ["```", "~~~"]
                .into_iter()
                .find(|marker| trimmed.starts_with(marker))
            {
                Some(marker) => fence = Some(marker),
                None => push_text(&mut out, index + 1, &strip_spans(line)),
            },
        }
    }
    out
}

/// Splits `line` into (prose, code span) pairs; the last pair's span is empty.
fn split_spans(line: &str) -> Vec<(&str, &str)> {
    let mut parts = Vec::new();
    let mut rest = line;
    while let Some(open) = rest.find('`') {
        let Some(close) = rest[open + 1..].find('`') else {
            break;
        };
        parts.push((&rest[..open], &rest[open + 1..open + 1 + close]));
        rest = &rest[open + close + 2..];
    }
    parts.push((rest, ""));
    parts
}

fn strip_spans(line: &str) -> String {
    let parts = split_spans(line);
    let mut out = String::with_capacity(line.len());
    for (index, (prose, _)) in parts.iter().enumerate() {
        out.push_str(prose);
        if index + 1 < parts.len() {
            out.push(' ');
        }
    }
    out
}

/// `line` without its code spans and double-quoted segments: a label or character quoted
/// inside a comment is being named, not used.
fn without_quoted(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = strip_spans(line);
    while let Some(open) = rest.find('"') {
        let Some(close) = rest[open + 1..].find('"') else {
            break;
        };
        out.push_str(&rest[..open]);
        out.push(' ');
        rest = rest[open + close + 2..].to_string();
    }
    out.push_str(&rest);
    out
}

pub(crate) fn is_word_boundary(byte: Option<&u8>) -> bool {
    byte.is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
}

fn follows(line: &str, needle: &str, accept: impl Fn(&[u8]) -> bool) -> bool {
    line.match_indices(needle)
        .any(|(at, _)| accept(&line.as_bytes()[at + needle.len()..]))
}

/// `follows`, with the needle starting a word.
pub(crate) fn follows_word(line: &str, needle: &str, accept: impl Fn(&[u8]) -> bool) -> bool {
    let bytes = line.as_bytes();
    line.match_indices(needle).any(|(at, _)| {
        is_word_boundary(at.checked_sub(1).and_then(|before| bytes.get(before)))
            && accept(&bytes[at + needle.len()..])
    })
}

fn contains_word(line: &str, word: &str) -> bool {
    follows_word(line, word, |rest| is_word_boundary(rest.first()))
}

/// Whether an uppercase `letter` stands as a word with one to `max_digits` digits whose
/// value lies in `values`, so `RequestClient` and a hex run ending in a letter and a digit
/// are not citations.
fn letter_number(text: &str, letter: u8, max_digits: usize, values: RangeInclusive<u32>) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().any(|(at, byte)| {
        if *byte != letter
            || !is_word_boundary(at.checked_sub(1).and_then(|before| bytes.get(before)))
        {
            return false;
        }
        let digits = bytes[at + 1..]
            .iter()
            .take_while(|b| b.is_ascii_digit())
            .count();
        let end = at + 1 + digits;
        (1..=max_digits).contains(&digits)
            && is_word_boundary(bytes.get(end))
            && text[at + 1..end]
                .parse::<u32>()
                .is_ok_and(|value| values.contains(&value))
    })
}

/// A spec draft id, a wire-spec id or the plan docs directory: citations even when
/// quoted or inside a code span, so `text` is the raw comment line.
fn cites_spec_or_docs(text: &str) -> bool {
    let draft_id_tail = |rest: &[u8]| {
        let letters = rest.iter().take_while(|b| b.is_ascii_uppercase()).count();
        letters > 0 && rest.get(letters) == Some(&b'-') && {
            let digits = rest[letters + 1..]
                .iter()
                .take_while(|b| b.is_ascii_digit())
                .count();
            digits == 3 && is_word_boundary(rest.get(letters + 1 + digits))
        }
    };
    follows_word(text, "SCOPE-", |rest| {
        rest.first().is_some_and(u8::is_ascii_uppercase)
    }) || follows_word(text, "MESH-", draft_id_tail)
        || text.contains("docs/mesh/")
}

/// A comment that cites planning vocabulary instead of behaviour: the plan prefix, a task
/// id, a review decision or its number, a numbered phase, a letter-dash-number or
/// letter-number plan label, the planning write-up, the comparison exercise, a numbered
/// review pass, or a review-lane term: the lane's ordering rule, its table, its
/// help-reading pass, that pass's verdict, or an appeal to the spec. The spaced form of a
/// numbered pass is also how the propagation protocol counts its fetches, so it only
/// counts beside a word naming the review itself; the dashed form always counts. `text`
/// has already had its quoted segments removed.
fn cites_plan_vocabulary(text: &str) -> bool {
    let starts_with_digit = |rest: &[u8]| rest.first().is_some_and(u8::is_ascii_digit);
    let anything = |_: &[u8]| true;
    let lower = text.to_ascii_lowercase();
    let qualified_rulings = ["user ruling", "plan ruling"];
    let dashed = ["t-", "g-", "b-"];
    let bake_off = ["bake-off", "bake off"];
    let review_words = [
        "review",
        "reviewer",
        "probe",
        "gauntlet",
        "adversary",
        "finding",
        "findings",
    ];
    let review_lane = [
        "spec-first",
        "spec first",
        "plan table",
        "usage probe",
        "usage-probe",
        "probe verdict",
    ];
    let spec_appeals = ["the spec says", "per the spec"];
    follows_word(text, "PLAN-", |rest| {
        rest.first().is_some_and(u8::is_ascii_alphanumeric)
    }) || follows_word(text, "T-", |rest| {
        rest.first().is_some_and(|b| (b'a'..=b'k').contains(b)) && is_word_boundary(rest.get(1))
    }) || letter_number(text, b'T', 1, 1..=9)
        || letter_number(text, b'R', 2, 1..=99)
        || letter_number(text, b'G', 2, 1..=99)
        || letter_number(text, b'D', 2, 1..=20)
        || follows(&lower, "task-", starts_with_digit)
        || follows(&lower, "ruling ", starts_with_digit)
        || contains_word(&lower, "rulings")
        || qualified_rulings
            .iter()
            .any(|needle| contains_word(&lower, needle))
        || follows_word(&lower, "phase ", starts_with_digit)
        || dashed
            .iter()
            .any(|needle| follows_word(&lower, needle, starts_with_digit))
        || follows_word(&lower, "design doc", anything)
        || bake_off
            .iter()
            .any(|needle| follows_word(&lower, needle, anything))
        || follows_word(&lower, "round-", starts_with_digit)
        || (follows_word(&lower, "round ", starts_with_digit)
            && review_words.iter().any(|word| contains_word(&lower, word)))
        || review_lane
            .iter()
            .any(|needle| contains_word(&lower, needle))
        || spec_appeals
            .iter()
            .any(|needle| contains_word(&lower, needle))
}

/// Whether a comment line cites planning vocabulary or a spec id rather than behaviour.
pub(crate) fn vocabulary_hit(text: &str) -> bool {
    cites_spec_or_docs(text) || cites_plan_vocabulary(&without_quoted(text))
}

/// The first non-ASCII char outside a code span; a quoted character still counts.
pub(crate) fn ascii_hit(text: &str) -> Option<char> {
    strip_spans(text).chars().find(|c| !c.is_ascii())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;

    fn lines(fixture: &[&str]) -> String {
        fixture.join("\n")
    }

    fn crate_path(relative: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join(relative)
    }

    /// Writes each (path, contents) pair under `root`.
    fn tree(root: &Path, files: &[(&str, &str)]) {
        for (file, contents) in files {
            let path = root.join(file);
            std::fs::create_dir_all(path.parent().expect("fixture paths have a parent"))
                .expect("mkdir");
            std::fs::write(path, contents).expect("write");
        }
    }

    #[test]
    fn production_lines_drop_comments_but_not_comment_markers_inside_literals() {
        let source = lines(&[
            "// plain",
            "/// doc",
            "let s = \"not // a comment\"; // gone",
            "let t = \"spans",
            "  // two lines\"; // gone",
            "let q = '\"'; // after a char literal",
            "fn f<'a>(x: &'a str) -> char { '/' } // after a lifetime",
            "/* block */ let y = 1;",
            "/* multi",
            "   line */ let z = 2;",
            "/* outer /* nested */ still */ let w = 3;",
            "let e = '\\''; // after an escaped quote",
        ]);
        assert_eq!(
            production_lines(&source),
            [
                "",
                "",
                "let s = \"not // a comment\"; ",
                "let t = \"spans",
                "  // two lines\"; ",
                "let q = '\"'; ",
                "fn f<'a>(x: &'a str) -> char { '/' } ",
                " let y = 1;",
                "",
                " let z = 2;",
                " let w = 3;",
                "let e = '\\''; ",
            ]
        );
    }

    #[test]
    fn raw_strings_read_as_plain_ones_and_keep_their_length() {
        let source = lines(&[
            "let a = r\"c:\\dir\"; // kept",
            "let b = r#\"say \"hi\" // not a comment\"#;",
            "let c = br\"x\";",
            "let d = \"a plain r\\\" stays\";",
            "let letter = 'r'; let ptr = r\"\";",
        ]);
        let plain = plain_strings(&source);
        assert_eq!(plain.len(), source.len());
        assert_eq!(
            plain.lines().collect::<Vec<_>>(),
            [
                "let a =  \"c:/dir\"; // kept",
                "let b =   \"say 'hi' // not a comment\" ;",
                "let c = b \"x\";",
                "let d = \"a plain r\\\" stays\";",
                "let letter = 'r'; let ptr =  \"\";",
            ]
        );
        assert_eq!(production_lines(&source)[1], plain.lines().nth(1).unwrap());
    }

    #[test]
    fn an_indented_test_module_is_blanked_through_its_attributes_and_doc_comments() {
        let source = lines(&[
            "fn a() {}",
            "    #[cfg(test)]",
            "    /// Helpers.",
            "    #[doc(hidden)]",
            "",
            "    pub(crate) mod helpers {",
            "        fn b() { let _ = '}'; let _ = \"}\"; }",
            "    }",
            "fn c() {}",
            "#[cfg(test)] mod inline { fn d() {} } ",
            "fn e() {}",
        ]);
        let mut expected = vec![String::new(); 11];
        expected[0] = "fn a() {}".to_string();
        expected[8] = "fn c() {}".to_string();
        expected[10] = "fn e() {}".to_string();
        assert_eq!(production_lines(&source), expected);
    }

    #[test]
    fn only_a_module_gated_on_test_is_blanked() {
        let source = lines(&[
            "#[cfg(all(unix, test))]",
            "mod unix_tests {",
            "}",
            "#[cfg(not(test))]",
            "mod live {",
            "}",
            "#[cfg(unix)]",
            "mod unix {",
            "}",
            "#[cfg(test)]",
            "fn helper() {}",
            "#[cfg(all(test, unix))]",
            "mod declared;",
            "let s = \"#[cfg(test)] mod quoted { }\";",
        ]);
        let kept: Vec<String> = production_lines(&source)
            .into_iter()
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(
            kept,
            [
                "#[cfg(not(test))]",
                "mod live {",
                "}",
                "#[cfg(unix)]",
                "mod unix {",
                "}",
                "#[cfg(test)]",
                "fn helper() {}",
                "let s = \"#[cfg(test)] mod quoted { }\";",
            ]
        );
    }

    #[test]
    #[should_panic(expected = "line 3: no closing brace for the test module")]
    fn an_unclosed_test_module_is_a_scanner_fault() {
        production_lines("fn a() {}\n#[cfg(test)]\nmod helpers {\n    fn b() {}\n");
    }

    #[test]
    fn code_drops_comments_and_keeps_test_modules() {
        let tmp = TempDir::new("source-scan-code");
        tree(
            &tmp.path,
            &[(
                "m.rs",
                "fn a() {} // gone\n#[cfg(test)]\nmod tests {\n    /// gone\n    const R: &str = r#\"\"q\"\"#;\n}\n",
            )],
        );
        let path = tmp.path.join("m.rs");
        assert_eq!(
            code(&path),
            [
                "fn a() {} ",
                "#[cfg(test)]",
                "mod tests {",
                "    ",
                "    const R: &str =   \"'q'\" ;",
                "}",
            ]
        );
        assert!(production_code(&path).iter().skip(1).all(String::is_empty));
    }

    #[test]
    #[should_panic(expected = "needle file")]
    fn code_refuses_the_needle_file() {
        code(&crate_path(SCANNER_FILE));
    }

    #[test]
    fn braced_body_runs_to_the_matching_brace_past_braces_in_literals() {
        let source = "fn a() { if x { '}' } else { \"}{\" } }\nfn b() {}";
        let open = source.find('{').expect("the fixture has a brace");
        assert_eq!(
            braced_body(source, open),
            Some("{ if x { '}' } else { \"}{\" } }")
        );
        assert_eq!(braced_body(source, 0), None);
        assert_eq!(braced_body("fn c() {", 7), None);
    }

    #[test]
    fn braced_body_refuses_a_brace_inside_a_literal_and_never_underflows() {
        let in_string = "let s = \"{\"; }";
        assert_eq!(braced_body(in_string, in_string.find('{').unwrap()), None);
        let in_string_then_block = "let s = \"{\"; { }";
        assert_eq!(
            braced_body(
                in_string_then_block,
                in_string_then_block.find('{').unwrap()
            ),
            None
        );
        let in_char = "let c = '{'; }";
        assert_eq!(braced_body(in_char, in_char.find('{').unwrap()), None);
        assert_eq!(braced_body("} {", 0), None);
        let unbalanced = b"} {";
        let literal = [false; 3];
        assert_eq!(closing(unbalanced, &literal, 0, (b'{', b'}')), None);
        assert_eq!(opening(b"[ ]", &literal, 0, (b'[', b']')), None);
    }

    #[test]
    fn production_lines_with_docs_keep_doc_comments_outside_test_modules() {
        let source = lines(&[
            "/// outer doc",
            "//! inner doc",
            "// plain",
            "//// four slashes",
            "fn a() {} /// trailing doc",
            "/** block doc */ /*! inner block */ /* plain */ /**/ /*** stars */",
            "#[cfg(test)]",
            "mod tests {",
            "    /// doc in a test module",
            "}",
        ]);
        assert_eq!(
            production_lines_with_docs(&source),
            [
                "/// outer doc",
                "//! inner doc",
                "",
                "",
                "fn a() {} /// trailing doc",
                "/** block doc */ /*! inner block */   ",
                "",
                "",
                "",
                "",
            ]
        );
        assert_eq!(
            production_lines(&source)
                .iter()
                .filter(|line| !line.trim().is_empty())
                .collect::<Vec<_>>(),
            ["fn a() {} "]
        );
    }

    #[test]
    fn module_code_reads_every_file_of_the_module_as_production_code() {
        let tmp = TempDir::new("source-scan-module-code");
        let src = tmp.path.join("src");
        tree(
            &src,
            &[
                (
                    "m.rs",
                    "mod part;\nfn kept() {} // gone\n#[cfg(test)]\nmod tests {\n    fn hidden() {}\n}\n",
                ),
                ("m/part.rs", "fn moved() {}\n"),
                ("other.rs", "fn other() {}\n"),
            ],
        );
        assert_eq!(
            module_code(&src, "m"),
            [
                (
                    src.join("m.rs"),
                    ["mod part;", "fn kept() {} ", "", "", "", ""]
                        .map(String::from)
                        .to_vec()
                ),
                (
                    src.join("m").join("part.rs"),
                    vec!["fn moved() {}".to_string()]
                ),
            ]
        );
        assert_eq!(
            module_text(&src, "m"),
            "mod part;\nfn kept() {} \n\n\n\n\nfn moved() {}"
        );
    }

    #[test]
    fn a_file_declared_under_a_test_gate_is_test_code_with_everything_below_it() {
        let tmp = TempDir::new("source-scan-test-files");
        let root = tmp.path.as_path();
        tree(
            root,
            &[
                (
                    "src/main.rs",
                    "mod app;\n#[cfg(all(test, unix))]\nmod scans;\n",
                ),
                (
                    "src/app.rs",
                    "mod live;\n// #[cfg(test)]\nmod commented;\n#[cfg(test)]\n#[doc(hidden)]\npub(crate) mod checks;\nfn run() {}\n",
                ),
                ("src/app/live.rs", "fn live() {}\n"),
                ("src/app/commented.rs", "fn shown() {}\n"),
                ("src/app/checks.rs", "mod deep;\nfn check() {}\n"),
                ("src/app/checks/deep.rs", "fn deep() {}\n"),
                ("src/scans/mod.rs", "mod leaf;\n"),
                ("src/scans/leaf.rs", "fn leaf() {}\n// two\n"),
                ("src/scans/nested/mod.rs", "fn nested() {}\n"),
            ],
        );
        for (file, test) in [
            ("src/main.rs", false),
            ("src/app.rs", false),
            ("src/app/live.rs", false),
            ("src/app/commented.rs", false),
            ("src/app/checks.rs", true),
            ("src/app/checks/deep.rs", true),
            ("src/scans/mod.rs", true),
            ("src/scans/leaf.rs", true),
            ("src/scans/nested/mod.rs", true),
        ] {
            assert_eq!(is_test_file(&root.join(file)), test, "{file}");
        }
        assert_eq!(production_code(&root.join("src/scans/leaf.rs")), ["", ""]);
        assert_eq!(code(&root.join("src/scans/leaf.rs")), ["fn leaf() {}", ""]);
        assert_eq!(
            production_code(&root.join("src/app.rs")),
            ["mod live;", "", "mod commented;", "", "", "", "fn run() {}"]
        );
    }

    #[test]
    fn the_test_only_mesh_files_are_test_files_and_the_production_ones_are_not() {
        for file in [
            "src/mesh/wire_golden/mod.rs",
            "src/mesh/test_support/mod.rs",
            "src/mesh/fuzz/mod.rs",
            "src/mesh/fuzz/oracles.rs",
            "src/mesh/conformance/mod.rs",
            "src/mesh/conformance/interop.rs",
            "src/mesh/request/tests.rs",
            "src/mesh/pins.rs",
            "src/source_scan.rs",
            "src/hygiene_pins.rs",
        ] {
            assert!(is_test_file(&crate_path(file)), "{file}");
            assert!(
                production_code(&crate_path(file))
                    .iter()
                    .all(String::is_empty),
                "{file}"
            );
        }
        for file in [
            "src/main.rs",
            "src/mesh/mod.rs",
            "src/mesh/node.rs",
            "src/mesh/request/mod.rs",
            "src/mesh/request/dispatch.rs",
        ] {
            assert!(!is_test_file(&crate_path(file)), "{file}");
        }
    }

    #[test]
    fn rust_files_walks_roots_in_order_and_skips_the_needle_file() {
        let tmp = TempDir::new("source-scan-walk");
        let root = tmp.path.as_path();
        tree(
            root,
            &[
                ("src/source_scan.rs", ""),
                ("src/main.rs", ""),
                ("src/b/a.rs", ""),
                ("src/a.md", ""),
                ("tests/t.rs", ""),
            ],
        );
        let src = root.join("src");
        let t = root.join("tests/t.rs");
        assert_eq!(
            rust_files(&[&src, &t]),
            [src.join("b/a.rs"), src.join("main.rs"), t]
        );
        let real = rust_files(&[&crate_path("src")]);
        assert!(real.contains(&crate_path("src/main.rs")));
        assert!(!real.contains(&crate_path(SCANNER_FILE)));
    }

    #[test]
    fn functions_named_finds_one_definition_and_names_every_candidate_otherwise() {
        let tmp = TempDir::new("source-scan-functions");
        let root = tmp.path.as_path();
        tree(
            root,
            &[
                (
                    "src/main.rs",
                    "mod one;\nmod two;\ntrait T {\n    fn declared(&self) -> [u8; 2];\n}\n\npub(crate) fn unique<'a>(x: &'a str) -> [u8; 1] {\n    if x == \"}\" { [0] } else { [1] }\n}\nconst S: &str = \"fn hidden() {}\";\n#[cfg(test)]\nmod tests {\n    fn hidden() {}\n}\n",
                ),
                ("src/one.rs", "fn twice() {}\nfn twice_more() {}\n"),
                ("src/two.rs", "\nfn twice() {\n}\n"),
            ],
        );
        let src = root.join("src");
        let found = functions_named("unique", &[&src]).expect("one definition");
        assert_eq!(
            (found.path, found.line, found.text),
            (
                src.join("main.rs"),
                7,
                "pub(crate) fn unique<'a>(x: &'a str) -> [u8; 1] {\n    if x == \"}\" { [0] } else { [1] }\n}"
                    .to_string()
            )
        );
        let ambiguous = functions_named("twice", &[&src]).unwrap_err();
        assert!(ambiguous.contains("defined 2 times"), "{ambiguous}");
        for candidate in ["one.rs:1", "two.rs:2"] {
            assert!(ambiguous.contains(candidate), "{ambiguous}");
        }
        let narrowed = functions_named("twice", &[&src.join("two.rs")]).expect("narrowed");
        assert_eq!(
            (narrowed.line, narrowed.text.as_str()),
            (2, "fn twice() {\n}")
        );
        for missing in ["hidden", "declared", "absent"] {
            let error = functions_named(missing, &[&src]).unwrap_err();
            assert!(error.starts_with("no `fn "), "{error}");
        }
        let real = functions_named("without_verbatim_disk", &[&crate_path("src/mesh")])
            .expect("defined once under src/mesh");
        assert!(real.path.ends_with("src/mesh/fsio.rs"), "{real:?}");
    }

    #[test]
    fn crate_relative_paths_are_slash_joined_and_outside_paths_print_whole() {
        assert_eq!(
            crate_relative(&crate_path("src").join("mesh").join("node.rs")),
            "src/mesh/node.rs"
        );
        let outside = std::env::temp_dir().join("elsewhere.rs");
        assert_eq!(crate_relative(&outside), outside.display().to_string());
        assert_eq!(
            relative_to(&outside, &outside.join("a").join("b.rs")),
            "a/b.rs"
        );
        let error = functions_named("absent", &[&crate_path("src/mesh")]).unwrap_err();
        assert_eq!(
            error,
            "no `fn absent` in the production code under src/mesh"
        );
    }

    #[test]
    fn module_files_are_the_module_file_and_every_rust_file_below_its_directory() {
        let tmp = TempDir::new("source-scan-module-files");
        let src = tmp.path.join("src");
        tree(
            &src,
            &[
                ("m.rs", "mod a;\nmod sub;\n"),
                ("m/a.rs", ""),
                ("m/notes.md", ""),
                ("m/sub/mod.rs", ""),
                ("mother.rs", ""),
                ("d/mod.rs", ""),
                ("d/inner.rs", ""),
            ],
        );
        assert_eq!(
            module_files(&src, "m"),
            [
                src.join("m.rs"),
                src.join("m").join("a.rs"),
                src.join("m").join("sub").join("mod.rs"),
            ]
        );
        assert_eq!(
            module_files(&src, "d"),
            [src.join("d").join("inner.rs"), src.join("d").join("mod.rs")]
        );
        assert_eq!(module_files(&src, "mother"), [src.join("mother.rs")]);
        tree(
            &tmp.path,
            &[(SCANNER_FILE, ""), ("src/source_scan/inner.rs", "")],
        );
        assert_eq!(
            module_files(&src, "source_scan"),
            [src.join("source_scan").join("inner.rs")],
            "the needle file is skipped as the module file too"
        );
        let real = module_files(&crate_path("src").join("mesh"), "node");
        assert!(real.contains(&crate_path("src").join("mesh").join("node.rs")));
    }

    #[test]
    #[should_panic(expected = "no module `absent`")]
    fn a_module_with_no_files_is_a_wrong_key() {
        let tmp = TempDir::new("source-scan-module-absent");
        module_files(&tmp.path, "absent");
    }

    #[test]
    #[should_panic(expected = "does not exist")]
    fn a_missing_module_directory_is_a_wrong_key() {
        let tmp = TempDir::new("source-scan-module-dir-absent");
        module_files(&tmp.path.join("absent"), "m");
    }

    #[test]
    #[should_panic(expected = "is the needle file, which no scan reads")]
    fn a_module_that_is_only_the_needle_file_is_a_wrong_key() {
        let tmp = TempDir::new("source-scan-module-needle");
        tree(&tmp.path, &[(SCANNER_FILE, "")]);
        module_files(&tmp.path.join("src"), "source_scan");
    }

    /// The attributes of an item reach back past doc comments and blank lines to the end
    /// of the previous item, a multi-line attribute and a `]` inside a literal included.
    #[test]
    fn attributes_start_takes_every_attribute_back_to_the_previous_item() {
        let source = lines(&[
            "fn before() {",
            "    let _ = [0u8; 1];",
            "}",
            "const LIMIT: [u8; 1] = [1];",
            "#[serde(rename = \"]\")]",
            "",
            "/// The item.",
            "",
            "#[derive(",
            "    Default,",
            "    serde::Serialize,",
            ")]",
            "struct Item {",
            "    field: u8,",
            "}",
        ]);
        let code = production_lines(&source).join("\n");
        let item = code.find("struct Item {").expect("the item");
        assert_eq!(
            &code[attributes_start(&code, item)..item],
            "#[serde(rename = \"]\")]\n\n\n\n#[derive(\n    Default,\n    serde::Serialize,\n)]\n"
        );
        let constant = code.find("const LIMIT").expect("the constant");
        assert_eq!(attributes_start(&code, constant), constant);
        let inner = "#![no_std]\nstruct Bare;";
        assert_eq!(
            attributes_start(inner, inner.find("struct").expect("item")),
            0
        );
    }

    #[test]
    fn function_definitions_named_returns_every_production_definition_in_walk_order() {
        let tmp = TempDir::new("source-scan-definitions");
        let src = tmp.path.join("src");
        tree(
            &src,
            &[
                (
                    "main.rs",
                    "mod one;\nmod two;\nfn twice() { first() }\n#[cfg(test)]\nmod tests {\n    fn twice() {}\n}\n",
                ),
                ("one.rs", "\nfn twice() { second() }\n"),
                ("two.rs", "fn twice_more() {}\n"),
            ],
        );
        let found: Vec<(PathBuf, usize, String)> = function_definitions_named("twice", &[&src])
            .into_iter()
            .map(|function| (function.path, function.line, function.text))
            .collect();
        assert_eq!(
            found,
            [
                (src.join("main.rs"), 3, "fn twice() { first() }".to_string()),
                (src.join("one.rs"), 2, "fn twice() { second() }".to_string()),
            ]
        );
        assert!(function_definitions_named("absent", &[&src]).is_empty());
    }

    /// Dropped comments and a blanked in-line test module keep their lines, so a
    /// definition below them reports the line it has in the file.
    #[test]
    fn function_definitions_named_reports_the_file_line_below_comments_and_a_test_module() {
        let tmp = TempDir::new("source-scan-definition-line");
        let src = tmp.path.join("src");
        let source = "/* a block\n   comment over\n   three lines */\n// a line comment\n#[cfg(test)] mod tests { fn found() {} }\nfn found() { here() }\n";
        tree(&src, &[("main.rs", source)]);
        let found: Vec<(PathBuf, usize, String)> = function_definitions_named("found", &[&src])
            .into_iter()
            .map(|function| (function.path, function.line, function.text))
            .collect();
        assert_eq!(
            found,
            [(src.join("main.rs"), 6, "fn found() { here() }".to_string())]
        );
    }

    /// A scan keyed by module gives the same answer when a function moves from the module
    /// file into a child file under the module's directory.
    #[test]
    fn a_function_moved_into_a_child_file_of_its_module_is_still_found_and_counted() {
        let mover = "fn mover() {\n    tick(PERIOD);\n}\n";
        let scan = |dir: &Path| {
            let files = module_files(dir, "m");
            let roots: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
            let found = functions_named("mover", &roots).expect("one definition");
            let count = files
                .iter()
                .flat_map(|path| production_code(path))
                .filter(|line| line.contains("tick(PERIOD)"))
                .count();
            (found.text, count)
        };

        let tmp = TempDir::new("source-scan-move");
        let one_file = tmp.path.join("one_file");
        let whole = format!("fn stays() {{}}\n\n{mover}");
        tree(&one_file, &[("m.rs", whole.as_str())]);
        let split = tmp.path.join("split");
        tree(
            &split,
            &[("m.rs", "mod part;\nfn stays() {}\n"), ("m/part.rs", mover)],
        );

        let before = scan(&one_file);
        assert_eq!(before, (mover.trim_end().to_string(), 1));
        assert_eq!(scan(&split), before);
    }

    #[test]
    fn comment_lines_read_each_file_class() {
        let rust = lines(&[
            "// plain",
            "//! inner",
            "let s = \"not // a comment\"; // trailing",
            "let r = r#\"raw // text\"#;",
            "/* outer /* nested */ still */",
        ]);
        let pairs = |entries: &[(usize, &str)]| -> Vec<(usize, String)> {
            entries
                .iter()
                .map(|(line, text)| (*line, text.to_string()))
                .collect()
        };
        assert_eq!(
            comment_lines("src/f.rs", &rust),
            pairs(&[
                (1, "plain"),
                (2, "inner"),
                (3, "trailing"),
                (5, "outer /* nested */ still")
            ])
        );
        assert_eq!(
            comment_lines("scripts/f.sh", "echo \"#\" ${#x} # real\n  # indented"),
            pairs(&[(1, "real"), (2, "indented")])
        );
        assert_eq!(
            comment_lines("f.py", "\"\"\"doc # not\"\"\"\nx = 1  # yes"),
            pairs(&[(2, "yes")])
        );
        assert_eq!(
            comment_lines(
                "f.ps1",
                "<# block\n  inside #>\n$x = @\"\n# here\n\"@ # after"
            ),
            pairs(&[(1, "block"), (2, "inside"), (5, "after")])
        );
        let markdown = "Prose with `code # span` kept\n```\n# fenced\n```\nafter";
        assert_eq!(
            comment_lines("README.md", markdown),
            pairs(&[(1, "Prose with   kept"), (5, "after")])
        );
        assert_eq!(comment_lines("README.md", markdown), prose_lines(markdown));
        assert!(comment_lines("fixture.json", "// not").is_empty());
    }

    #[test]
    fn string_literals_skip_chars_byte_strings_and_the_named_macros() {
        let code = lines(&[
            "let a = \"one\"; let q = '\"'; let b = b\"wire\";",
            "debug!(\"logged {}\", f(\"inner\"));",
            "bail!(\"two \\\"quoted\\\"\");",
            "let c = \"three",
            "  lines\"; let d = \"after\";",
        ]);
        assert_eq!(
            string_literals(&code, &["debug"]),
            [
                (1, "one".to_string()),
                (3, "two \\\"quoted\\\"".to_string()),
                (4, "three\n  lines".to_string()),
                (5, "after".to_string()),
            ]
        );
    }

    #[test]
    #[should_panic(expected = "line 2: no closing parenthesis for `debug!`")]
    fn an_unclosed_skipped_macro_is_a_scanner_fault() {
        string_literals(
            "let a = \"one\";\ndebug!(\"open\", f(\n\"two\";\n",
            &["debug"],
        );
    }

    #[test]
    fn vocabulary_and_ascii_matchers_flag_citations_and_non_ascii_prose() {
        for hit in [
            "see TASK-118",
            "PLAN-mesh lands it",
            "phase 2 adds it",
            "fixed in review round 2",
            "SCOPE-MSG-041",
            "see `docs/mesh/spec.md`",
        ] {
            assert!(vocabulary_hit(hit), "{hit:?}");
        }
        for miss in [
            "the round 1 reply was not a list of ids",
            "see `TASK-12` quoted",
            "the probe writes a file under the root",
        ] {
            assert!(!vocabulary_hit(miss), "{miss:?}");
        }
        assert_eq!(ascii_hit("a \u{2014} dash"), Some('\u{2014}'));
        assert_eq!(ascii_hit("a `\u{2014}` span"), None);
        assert_eq!(ascii_hit("a \"\u{2014}\" quote"), Some('\u{2014}'));
        assert_eq!(ascii_hit("plain ascii"), None);
    }
}
