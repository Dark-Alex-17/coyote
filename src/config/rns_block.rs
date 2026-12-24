//! Finds the config file rnsd reads, checks that it serves the shared instance `mesh.rnsd`
//! names, and reads its lines so a writer can edit only the `[[...]]` blocks Coyote added
//! and single `[reticulum]` keys. The search order is rnsd's default one: an rnsd started
//! with `--config <dir>` reads another file, and the interface check after a restart is
//! what catches that.

use super::mesh_config::{DEFAULT_LOCAL_RNSD_INSTANCE, DEFAULT_LOCAL_RNSD_PORT, MeshRnsd};
use crate::mesh::{LocalEndpoint, RnsdLocator};

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::net::{Ipv4Addr, SocketAddr};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// The comment line above every block Coyote adds; it, not the block's name, marks the
/// block as Coyote's to change.
const MARKER: &str = "# Added by Coyote (managed entry)";
/// The name prefix of every block Coyote adds: `[[Coyote: <name>]]`.
const NAME_PREFIX: &str = "Coyote: ";
const RETICULUM: &str = "reticulum";
const INTERFACES: &str = "interfaces";

/// rnsd's config file, read whole: every line classified, the `[reticulum]` and
/// `[interfaces]` sections and the blocks under `[interfaces]` found.
#[derive(Debug)]
pub(crate) struct RnsConfig {
    /// `<dir>/config`, the name rnsd reads, even when it is a link to another file.
    path: PathBuf,
    text: String,
    /// Concatenating every line's span gives `text` back.
    lines: Vec<Line>,
    /// Line indices from the section's header to the next section's.
    reticulum: Option<Range<usize>>,
    interfaces: Option<Range<usize>>,
    blocks: Vec<Block>,
    writable: Writability,
}

impl RnsConfig {
    /// The config file rnsd reads.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Whether Coyote can change the file, or why not.
    pub(crate) fn writable(&self) -> &Writability {
        &self.writable
    }

    /// The names of the blocks Coyote added, without their `Coyote: ` prefix.
    pub(crate) fn added(&self) -> impl Iterator<Item = &str> {
        self.blocks
            .iter()
            .filter(|block| block.marked)
            .filter_map(|block| block.name.strip_prefix(NAME_PREFIX))
    }
}

/// Whether Coyote can change rnsd's config. Not an error: a caller that cannot write
/// still shows the block and where it goes. A writer must also refuse a file whose owner
/// is not the current user (unix), which this does not check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Writability {
    Writable,
    NotWritable { reason: String },
}

#[derive(Debug)]
struct Line {
    /// The line's bytes in the text, its line ending included.
    span: Range<usize>,
    kind: LineKind,
}

#[derive(Debug)]
enum LineKind {
    Blank,
    Comment,
    Header {
        depth: usize,
        name: String,
    },
    /// `value` is the byte range of the value as written, quotes included.
    Key {
        key: String,
        value: Range<usize>,
    },
}

/// A `[[...]]` block under `[interfaces]`: its header up to the next header of depth 1
/// or 2, its sub-blocks included.
#[derive(Debug)]
struct Block {
    name: String,
    lines: Range<usize>,
    marked: bool,
}

/// What [`parse`] reads from a config's text.
struct Layout {
    lines: Vec<Line>,
    reticulum: Option<Range<usize>>,
    interfaces: Option<Range<usize>>,
    blocks: Vec<Block>,
    /// The keys at the top level of `[reticulum]`, unquoted, with their line indices.
    reticulum_keys: BTreeMap<String, (usize, String)>,
}

/// Reads the config file of the rnsd `locator` finds and checks that it serves the
/// endpoint `rnsd` dials. Refuses a file Coyote cannot read whole.
pub(crate) fn locate(locator: &RnsdLocator, rnsd: &MeshRnsd) -> Result<RnsConfig> {
    let dir = locator.config_dir().ok_or_else(|| {
        anyhow!("Coyote cannot tell where your mesh service config is: no home directory is set")
    })?;
    read(
        &dir,
        &rnsd.endpoint(),
        cfg!(any(target_os = "linux", target_os = "android")),
    )
}

fn read(dir: &Path, wanted: &LocalEndpoint, abstract_sockets: bool) -> Result<RnsConfig> {
    let path = dir.join("config");
    let shown = path.display();
    let cannot_read = || format!("Your mesh service config at {shown} cannot be read");
    let target = match fs::metadata(&path) {
        Ok(metadata) if metadata.is_file() => {
            if fs::symlink_metadata(&path)
                .with_context(cannot_read)?
                .file_type()
                .is_symlink()
            {
                crate::mesh::canonicalize(&path).with_context(cannot_read)?
            } else {
                path.clone()
            }
        }
        Ok(_) => bail!(
            "Your mesh service config at {shown} is not a regular file; move it aside and \
             start the mesh service once so it writes its config, then try again"
        ),
        Err(err) if err.kind() == ErrorKind::NotFound => bail!(
            "Your mesh service config at {shown} does not exist; start the mesh service once \
             so it writes its config, then try again"
        ),
        Err(err) => return Err(err).with_context(cannot_read),
    };
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == ErrorKind::InvalidData => bail!(
            "Your mesh service config at {shown} is not UTF-8 text; fix it by hand and try again"
        ),
        Err(err) => return Err(err).with_context(cannot_read),
    };
    let layout = parse(&path, &text)?;
    let Some(served) = served_endpoint(&path, &layout.reticulum_keys, abstract_sockets)? else {
        bail!(
            "Your mesh service config at {shown} has `share_instance` turned off, so Coyote \
             cannot connect to the mesh service; set it to Yes, restart the mesh service and \
             try again"
        );
    };
    if served != *wanted {
        bail!(
            "Your mesh service config at {shown} has the mesh service listen at {served}, but \
             Coyote connects to {wanted} (`mesh.rnsd`); change one of them to match and try \
             again"
        );
    }
    let writable = writability(target.parent().unwrap_or(dir), &target);
    Ok(RnsConfig {
        path,
        text,
        lines: layout.lines,
        reticulum: layout.reticulum,
        interfaces: layout.interfaces,
        blocks: layout.blocks,
        writable,
    })
}

/// A refusal of the config at `path` for what its 1-based `line` holds.
fn doubt(path: &Path, line: usize, what: &str) -> anyhow::Error {
    anyhow!(
        "Your mesh service config at {} {what} (line {line}); fix it by hand and try again",
        path.display()
    )
}

fn parse(path: &Path, text: &str) -> Result<Layout> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, raw) in text.split_inclusive('\n').enumerate() {
        let span = start..start + raw.len();
        let kind = classify(text, span.clone(), index == 0)
            .map_err(|what| doubt(path, index + 1, &what))?;
        lines.push(Line { span, kind });
        start += raw.len();
    }

    let mut layout = Layout {
        lines: Vec::new(),
        reticulum: None,
        interfaces: None,
        blocks: Vec::new(),
        reticulum_keys: BTreeMap::new(),
    };
    let mut sections = BTreeSet::new();
    let mut section: Option<(String, usize)> = None;
    let mut block_names = BTreeSet::new();
    let mut block: Option<Block> = None;
    let mut sub_names = BTreeSet::new();
    let mut keys = BTreeSet::new();
    let mut container = "before any section".to_string();
    let mut marker: Option<usize> = None;
    let in_section = |section: &Option<(String, usize)>, name: &str| {
        section.as_ref().is_some_and(|(open, _)| open == name)
    };
    for (index, line) in lines.iter().enumerate() {
        let mut marked = false;
        if let Some(at) = marker.take() {
            if !matches!(line.kind, LineKind::Header { depth: 2, .. })
                || !in_section(&section, INTERFACES)
            {
                return Err(marker_doubt(path, at));
            }
            marked = true;
        }
        match &line.kind {
            LineKind::Blank => {}
            LineKind::Comment => {
                if text[line.span.clone()].trim() == MARKER {
                    marker = Some(index);
                }
            }
            LineKind::Header { depth: 1, name } => {
                close_block(&mut layout, &mut block, &section, index);
                close_section(&mut layout, section.take(), index);
                if !sections.insert(name.clone()) {
                    return Err(doubt(
                        path,
                        index + 1,
                        &format!("names the section `[{name}]` twice"),
                    ));
                }
                section = Some((name.clone(), index));
                block_names.clear();
                sub_names.clear();
                keys.clear();
                container = format!("in `[{name}]`");
            }
            LineKind::Header { depth: 2, name } => {
                let Some((section_name, _)) = &section else {
                    return Err(doubt(path, index + 1, "has a block before any section"));
                };
                if !block_names.insert(name.clone()) {
                    return Err(doubt(
                        path,
                        index + 1,
                        &format!("names the block `[[{name}]]` twice in `[{section_name}]`"),
                    ));
                }
                if marked && !name.starts_with(NAME_PREFIX) {
                    bail!(
                        "Your mesh service config at {} marks the block `[[{name}]]` (line {}) \
                         as added by Coyote, but its name lacks the `{NAME_PREFIX}` prefix; \
                         rename it to `[[{NAME_PREFIX}{name}]]` or delete the marker line \
                         above it",
                        path.display(),
                        index + 1
                    );
                }
                close_block(&mut layout, &mut block, &section, index);
                block = Some(Block {
                    name: name.clone(),
                    lines: index..index,
                    marked,
                });
                sub_names.clear();
                keys.clear();
                container = format!("in `[[{name}]]`");
            }
            LineKind::Header { name, .. } => {
                let Some(open) = &block else {
                    return Err(doubt(
                        path,
                        index + 1,
                        "has a sub-block with no block above it",
                    ));
                };
                if !sub_names.insert(name.clone()) {
                    return Err(doubt(
                        path,
                        index + 1,
                        &format!(
                            "names the sub-block `[[[{name}]]]` twice in `[[{}]]`",
                            open.name
                        ),
                    ));
                }
                keys.clear();
                container = format!("in `[[[{name}]]]`");
            }
            LineKind::Key { key, value } => {
                if !keys.insert(key.clone()) {
                    return Err(doubt(
                        path,
                        index + 1,
                        &format!("sets `{key}` twice {container}"),
                    ));
                }
                if block.is_none() && in_section(&section, RETICULUM) {
                    let value = unquoted(&text[value.clone()]).to_string();
                    layout.reticulum_keys.insert(key.clone(), (index, value));
                }
            }
        }
    }
    if let Some(at) = marker {
        return Err(marker_doubt(path, at));
    }
    close_block(&mut layout, &mut block, &section, lines.len());
    close_section(&mut layout, section, lines.len());
    layout.lines = lines;
    Ok(layout)
}

fn marker_doubt(path: &Path, at: usize) -> anyhow::Error {
    doubt(
        path,
        at + 1,
        &format!("has the line `{MARKER}` without a block in `[{INTERFACES}]` right below it"),
    )
}

/// Ends the open block at line `end`, keeping it when it sits under `[interfaces]`.
fn close_block(
    layout: &mut Layout,
    block: &mut Option<Block>,
    section: &Option<(String, usize)>,
    end: usize,
) {
    if let Some(mut open) = block.take()
        && section.as_ref().is_some_and(|(name, _)| name == INTERFACES)
    {
        open.lines.end = end;
        layout.blocks.push(open);
    }
}

fn close_section(layout: &mut Layout, section: Option<(String, usize)>, end: usize) {
    match section {
        Some((name, start)) if name == RETICULUM => layout.reticulum = Some(start..end),
        Some((name, start)) if name == INTERFACES => layout.interfaces = Some(start..end),
        _ => {}
    }
}

/// What the line at `span` of `text` is, or the refusal for it. The first line may
/// start with a byte order mark.
fn classify(text: &str, span: Range<usize>, first: bool) -> Result<LineKind, String> {
    let raw = &text[span.clone()];
    let mut offset = span.start;
    let mut content = raw.trim_end_matches(['\n', '\r']);
    if first && let Some(rest) = content.strip_prefix('\u{feff}') {
        offset += '\u{feff}'.len_utf8();
        content = rest;
    }
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Ok(LineKind::Blank);
    }
    if trimmed.starts_with('#') {
        return Ok(LineKind::Comment);
    }
    if trimmed.starts_with('[') {
        return header(trimmed);
    }
    let garbage = || "has a line that is neither a setting, a comment nor a section".to_string();
    let Some(eq) = content.find('=') else {
        return Err(garbage());
    };
    let key = content[..eq].trim();
    if key.is_empty() {
        return Err(garbage());
    }
    let rest = &content[eq + 1..];
    let value = rest.trim_start();
    if value.starts_with("'''") || value.starts_with("\"\"\"") {
        return Err("has a multi-line value".to_string());
    }
    let start = offset + eq + 1 + (rest.len() - value.len());
    // ConfigObj ends a quoted value at the first matching quote and allows only a
    // comment after it; an unquoted value ends at the first `#`.
    let len = match value.chars().next() {
        Some(quote @ ('\'' | '"')) => {
            let Some(close) = value[1..].find(quote) else {
                return Err("has a quoted value with no closing quote".to_string());
            };
            let after = value[close + 2..].trim_start();
            if !after.is_empty() && !after.starts_with('#') {
                return Err("has text after a quoted value".to_string());
            }
            close + 2
        }
        _ => value.split('#').next().unwrap_or_default().trim_end().len(),
    };
    Ok(LineKind::Key {
        key: key.to_string(),
        value: start..start + len,
    })
}

/// A `[...]` header with any inline comment, as `parse_settings` reads one.
fn header(trimmed: &str) -> Result<LineKind, String> {
    let header = trimmed.split('#').next().unwrap_or_default().trim_end();
    let depth = header.len() - header.trim_start_matches('[').len();
    let closing = header.len() - header.trim_end_matches(']').len();
    if depth != closing {
        return Err("has a section header whose brackets do not match".to_string());
    }
    if depth > 3 {
        return Err("nests a section deeper than three levels".to_string());
    }
    let name = header[depth..header.len() - closing].trim();
    if name.is_empty() || name.contains(['[', ']']) {
        return Err("has a section header without a usable name".to_string());
    }
    Ok(LineKind::Header {
        depth,
        name: name.to_string(),
    })
}

/// `value` without one matching pair of outer quotes, as ConfigObj reads it.
fn unquoted(value: &str) -> &str {
    for quote in ['\'', '"'] {
        if value.len() >= 2
            && let Some(inner) = value
                .strip_prefix(quote)
                .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner;
        }
    }
    value
}

/// A ConfigObj boolean, as rnsd reads `share_instance`.
fn config_bool(value: &str) -> Option<bool> {
    match value.to_ascii_lowercase().as_str() {
        "yes" | "true" | "on" | "1" => Some(true),
        "no" | "false" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// Where the rnsd configured by `keys` serves its shared instance, `None` when it shares
/// none. rnsd binds the abstract socket `@rns/<instance_name>` on Linux and Android
/// unless `shared_instance_type` is tcp, and loopback TCP on `shared_instance_port`
/// everywhere else.
fn served_endpoint(
    path: &Path,
    keys: &BTreeMap<String, (usize, String)>,
    abstract_sockets: bool,
) -> Result<Option<LocalEndpoint>> {
    let port = match keys.get("shared_instance_port") {
        None => DEFAULT_LOCAL_RNSD_PORT,
        Some((line, value)) => value.parse().map_err(|_| {
            doubt(
                path,
                line + 1,
                &format!("sets `shared_instance_port` to {value}, which is not a port number"),
            )
        })?,
    };
    if let Some((line, value)) = keys.get("share_instance") {
        match config_bool(value) {
            Some(true) => {}
            Some(false) => return Ok(None),
            None => {
                return Err(doubt(
                    path,
                    line + 1,
                    &format!("sets `share_instance` to {value}, which is neither Yes nor No"),
                ));
            }
        }
    }
    let tcp_instance = keys
        .get("shared_instance_type")
        .is_some_and(|(_, kind)| kind.eq_ignore_ascii_case("tcp"));
    if abstract_sockets && !tcp_instance {
        let instance = keys
            .get("instance_name")
            .map_or(DEFAULT_LOCAL_RNSD_INSTANCE, |(_, name)| name.as_str());
        return Ok(Some(LocalEndpoint::Abstract(format!("@rns/{instance}"))));
    }
    Ok(Some(LocalEndpoint::Tcp(SocketAddr::from((
        Ipv4Addr::LOCALHOST,
        port,
    )))))
}

/// Whether the file at `path` can be changed and a new file made in `dir`, the directory
/// it sits in. The second check creates a dot-file in `dir` and deletes it at once.
fn writability(dir: &Path, path: &Path) -> Writability {
    if fs::metadata(path).is_ok_and(|metadata| metadata.permissions().readonly()) {
        return Writability::NotWritable {
            reason: format!("{} is read-only", path.display()),
        };
    }
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let probe = dir.join(format!(
        ".config.coyote-probe-{}-{nanos}",
        std::process::id()
    ));
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = fs::remove_file(&probe);
            Writability::Writable
        }
        Err(_) => Writability::NotWritable {
            reason: format!("you cannot change files in {}", dir.display()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;

    const TEMPLATE: &str = include_str!("../../scripts/reticulum.config.tmpl");

    fn tcp(port: u16) -> LocalEndpoint {
        LocalEndpoint::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
    }

    fn abstract_instance(name: &str) -> LocalEndpoint {
        LocalEndpoint::Abstract(format!("@rns/{name}"))
    }

    fn config_dir(text: &str) -> TempDir {
        let dir = TempDir::new("rns-block");
        fs::write(dir.path.join("config"), text).unwrap();
        dir
    }

    fn read_text(text: &str, wanted: &LocalEndpoint, abstract_sockets: bool) -> Result<RnsConfig> {
        let dir = config_dir(text);
        read(&dir.path, wanted, abstract_sockets)
    }

    /// The refusal for the config in `dir`, with its path shown as `<path>`.
    fn refusal_in(dir: &TempDir, wanted: &LocalEndpoint, abstract_sockets: bool) -> String {
        let err = read(&dir.path, wanted, abstract_sockets).unwrap_err();
        format!("{err:#}").replace(&dir.path.join("config").display().to_string(), "<path>")
    }

    fn refusal(text: &str) -> String {
        refusal_in(&config_dir(text), &tcp(DEFAULT_LOCAL_RNSD_PORT), false)
    }

    fn doubt_text(rest: &str) -> String {
        format!("Your mesh service config at <path> {rest}; fix it by hand and try again")
    }

    const DOUBTS: &[(&str, &str)] = &[
        (
            "[reticulum]\n[logging]\n[reticulum]\n",
            "names the section `[reticulum]` twice (line 3)",
        ),
        (
            "[interfaces]\n  [[x]]\n  [[x]]\n",
            "names the block `[[x]]` twice in `[interfaces]` (line 3)",
        ),
        (
            "[reticulum]\nshare_instance = Yes\nshare_instance = Yes\n",
            "sets `share_instance` twice in `[reticulum]` (line 3)",
        ),
        (
            "loglevel = 4\nloglevel = 4\n",
            "sets `loglevel` twice before any section (line 2)",
        ),
        (
            "[logging]\nloglevel = 4\nloglevel = 5\n",
            "sets `loglevel` twice in `[logging]` (line 3)",
        ),
        (
            "[interfaces]\n  [[x]]\n    type = a\n    type = b\n",
            "sets `type` twice in `[[x]]` (line 4)",
        ),
        (
            "[interfaces]\n  [[x]]\n    [[[a]]]\n      port = 1\n      port = 2\n",
            "sets `port` twice in `[[[a]]]` (line 5)",
        ),
        (
            "[interfaces]\n  [[x]]\n    [[[a]]]\n    [[[b]]]\n    [[[a]]]\n",
            "names the sub-block `[[[a]]]` twice in `[[x]]` (line 5)",
        ),
        (
            "[reticulum]\ninstance_name = \"team\n",
            "has a quoted value with no closing quote (line 2)",
        ),
        (
            "[reticulum]\nshare_instance = \"Yes\" junk\n",
            "has text after a quoted value (line 2)",
        ),
        (
            "[reticulum]\ninstance_name = 'a'b'\n",
            "has text after a quoted value (line 2)",
        ),
        (
            "[interfaces]\n[[x]\n",
            "has a section header whose brackets do not match (line 2)",
        ),
        (
            "[x]]\n",
            "has a section header whose brackets do not match (line 1)",
        ),
        (
            "[interfaces]\n[[[x]]]\n",
            "has a sub-block with no block above it (line 2)",
        ),
        ("[[x]]\n", "has a block before any section (line 1)"),
        (
            "[reticulum]\nnot a setting\n",
            "has a line that is neither a setting, a comment nor a section (line 2)",
        ),
        (
            "[reticulum]\n= 1\n",
            "has a line that is neither a setting, a comment nor a section (line 2)",
        ),
        (
            "[reticulum]\ninstance_name = '''x\n",
            "has a multi-line value (line 2)",
        ),
        (
            "[reticulum]\nshared_instance_port = x\n",
            "sets `shared_instance_port` to x, which is not a port number (line 2)",
        ),
        (
            "[reticulum]\nshare_instance = maybe\n",
            "sets `share_instance` to maybe, which is neither Yes nor No (line 2)",
        ),
        (
            "[interfaces]\n# Added by Coyote (managed entry)\nfoo = 1\n",
            "has the line `# Added by Coyote (managed entry)` without a block in \
             `[interfaces]` right below it (line 2)",
        ),
        (
            "[logging]\n# Added by Coyote (managed entry)\n[[Coyote: x]]\n",
            "has the line `# Added by Coyote (managed entry)` without a block in \
             `[interfaces]` right below it (line 2)",
        ),
        (
            "[interfaces]\n  [[a]]\n  # Added by Coyote (managed entry)\n",
            "has the line `# Added by Coyote (managed entry)` without a block in \
             `[interfaces]` right below it (line 3)",
        ),
        (
            "[interfaces]\n  [[a]]\n    [[[[x]]]]\n",
            "nests a section deeper than three levels (line 3)",
        ),
        (
            "[]\n",
            "has a section header without a usable name (line 1)",
        ),
        (
            "[a]b]\n",
            "has a section header without a usable name (line 1)",
        ),
    ];

    #[test]
    fn a_test_locator_without_a_dir_is_refused() {
        let err = locate(&RnsdLocator::default(), &MeshRnsd::default()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Coyote cannot tell where your mesh service config is: no home directory is set"
        );
    }

    #[test]
    fn a_dir_without_a_config_file_is_refused() {
        let dir = TempDir::new("rns-block");
        assert_eq!(
            refusal_in(&dir, &tcp(DEFAULT_LOCAL_RNSD_PORT), false),
            "Your mesh service config at <path> does not exist; start the mesh service once \
             so it writes its config, then try again"
        );

        fs::create_dir(dir.path.join("config")).unwrap();
        assert_eq!(
            refusal_in(&dir, &tcp(DEFAULT_LOCAL_RNSD_PORT), false),
            "Your mesh service config at <path> is not a regular file; move it aside and \
             start the mesh service once so it writes its config, then try again"
        );
    }

    #[test]
    fn the_default_config_serves_the_default_instance() {
        for text in ["", TEMPLATE] {
            read_text(text, &abstract_instance("default"), true).unwrap();
            read_text(text, &tcp(37428), false).unwrap();
        }
    }

    #[test]
    fn another_instance_name_is_refused() {
        let text = "[reticulum]\ninstance_name = other\n";
        assert_eq!(
            refusal_in(&config_dir(text), &abstract_instance("default"), true),
            "Your mesh service config at <path> has the mesh service listen at @rns/other, \
             but Coyote connects to @rns/default (`mesh.rnsd`); change one of them to match \
             and try again"
        );
        read_text(text, &abstract_instance("other"), true).unwrap();
        read_text(text, &tcp(37428), false).unwrap();
    }

    #[test]
    fn a_set_port_matches_only_a_tcp_instance_on_it() {
        let tcp_type = "[reticulum]\nshared_instance_type = TCP\nshared_instance_port = 4243\n";
        read_text(tcp_type, &tcp(4243), true).unwrap();

        let quoted_type =
            "[reticulum]\nshared_instance_type = \"tcp\"\nshared_instance_port = 4243\n";
        read_text(quoted_type, &tcp(4243), true).unwrap();

        let after_bom =
            "\u{feff}[reticulum]\nshared_instance_type = tcp\nshared_instance_port = 4243\n";
        read_text(after_bom, &tcp(4243), true).unwrap();

        let unix_type = "[reticulum]\nshared_instance_port = 4243\n";
        assert_eq!(
            refusal_in(&config_dir(unix_type), &tcp(4243), true),
            "Your mesh service config at <path> has the mesh service listen at @rns/default, \
             but Coyote connects to 127.0.0.1:4243 (`mesh.rnsd`); change one of them to \
             match and try again"
        );

        let other_port = "[reticulum]\nshared_instance_port = 4000\n";
        assert_eq!(
            refusal(other_port),
            "Your mesh service config at <path> has the mesh service listen at \
             127.0.0.1:4000, but Coyote connects to 127.0.0.1:37428 (`mesh.rnsd`); change \
             one of them to match and try again"
        );
    }

    #[test]
    fn share_instance_off_is_refused() {
        for value in ["No", "false", "0", "off"] {
            assert_eq!(
                refusal(&format!("[reticulum]\nshare_instance = {value}\n")),
                "Your mesh service config at <path> has `share_instance` turned off, so \
                 Coyote cannot connect to the mesh service; set it to Yes, restart the mesh \
                 service and try again",
                "{value}"
            );
        }
    }

    #[test]
    fn doubtful_shapes_are_refused() {
        for (text, rest) in DOUBTS {
            assert_eq!(refusal(text), doubt_text(rest), "{text:?}");
        }
    }

    #[test]
    fn a_marked_block_without_the_prefix_is_refused() {
        let text = "[interfaces]\n# Added by Coyote (managed entry)\n[[Foo]]\n";
        assert_eq!(
            refusal(text),
            "Your mesh service config at <path> marks the block `[[Foo]]` (line 3) as added \
             by Coyote, but its name lacks the `Coyote: ` prefix; rename it to \
             `[[Coyote: Foo]]` or delete the marker line above it"
        );
    }

    #[test]
    fn a_config_that_is_not_utf8_is_refused() {
        let dir = TempDir::new("rns-block");
        fs::write(dir.path.join("config"), b"[reticulum]\n\xff\n").unwrap();
        assert_eq!(
            refusal_in(&dir, &tcp(DEFAULT_LOCAL_RNSD_PORT), false),
            "Your mesh service config at <path> is not UTF-8 text; fix it by hand and try again"
        );
    }

    #[test]
    fn accepted_shapes_parse_and_cover_every_byte() {
        let relay = TEMPLATE
            .replace("@RELAY_HOST@", "relay.example")
            .replace("@RELAY_PORT@", "4242");
        let shapes = [
            TEMPLATE.to_string(),
            relay,
            "[reticulum]\r\nshare_instance = Yes\r\n[interfaces]\r\n  [[a]]\r\n".to_string(),
            "[reticulum]\nshare_instance = Yes\r\n\n[interfaces]\r\n".to_string(),
            "[reticulum]\n\tshare_instance\t=\tYes\n[interfaces]\n\t[[a]]\n\t\ttype = x\n"
                .to_string(),
            "[reticulum]\nshare_instance = Yes".to_string(),
            "[interfaces]\n  [[r]]\n    type = RNodeMultiInterface\n    [[[sub]]]\n      \
             port = 1\n"
                .to_string(),
            "[reticulum]\ninstance_name = \"default\"\nshare_instance = Yes # on\n".to_string(),
            "\u{feff}[reticulum]\nshare_instance = Yes\n".to_string(),
            "loglevel = 4\n[reticulum]\n".to_string(),
            "[logging]\n  [[x]]\n    a = 1\n".to_string(),
            "[interfaces]\n".to_string(),
            "[reticulum] # core\n[interfaces] # ports\n".to_string(),
            "[reticulum]\nshare_instance = \"Yes\"  # note\n".to_string(),
            "[reticulum]\nloglevel = 4\n[logging]\nloglevel = 4\n[interfaces]\n  [[a]]\n    \
             type = x\n    [[[s]]]\n      type = y\n  [[b]]\n    type = x\n    [[[s]]]\n      \
             type = y\n"
                .to_string(),
        ];
        for text in shapes {
            let config = read_text(&text, &tcp(DEFAULT_LOCAL_RNSD_PORT), false)
                .unwrap_or_else(|err| panic!("{text:?}: {err:#}"));
            let joined: String = config
                .lines
                .iter()
                .map(|line| &config.text[line.span.clone()])
                .collect();
            assert_eq!(joined, text);
            assert_eq!(config.text, text);
            assert_eq!(config.lines.len(), text.split_inclusive('\n').count());
        }
    }

    #[test]
    fn sections_and_blocks_span_their_lines() {
        let text = "[reticulum]\nshare_instance = Yes\n[interfaces]\n  [[a]]\n    type = x\n    \
                    [[[sub]]]\n  [[b]]\n[logging]\n";
        let config = read_text(text, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(config.reticulum, Some(0..2));
        assert_eq!(config.interfaces, Some(2..7));
        let blocks: Vec<(&str, Range<usize>)> = config
            .blocks
            .iter()
            .map(|block| (block.name.as_str(), block.lines.clone()))
            .collect();
        assert_eq!(blocks, [("a", 3..6), ("b", 6..7)]);

        let none = read_text("", &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!((none.reticulum, none.interfaces), (None, None));
    }

    #[test]
    fn quoted_values_are_read_unquoted() {
        for text in [
            "[reticulum]\ninstance_name = 'team'\n",
            "[reticulum]\ninstance_name = \"team\" # quoted\n",
        ] {
            read_text(text, &abstract_instance("team"), true).unwrap();
        }

        let text = "[reticulum]\nshare_instance = \"Yes\"  # note\n";
        let config = read_text(text, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let LineKind::Key { value, .. } = &config.lines[1].kind else {
            panic!("line 2 is not a setting");
        };
        assert_eq!(&text[value.clone()], "\"Yes\"");
        assert_eq!(unquoted(&text[value.clone()]), "Yes");
    }

    #[test]
    fn a_marked_block_is_listed_by_name() {
        let text = "[interfaces]\n      # Added by Coyote (managed entry)\n  [[Coyote: Foo]]\n    \
                    type = AutoInterface\n  [[Coyote: Bar]]\n    type = AutoInterface\n";
        let config = read_text(text, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(config.added().collect::<Vec<_>>(), ["Foo"]);

        let template = read_text(TEMPLATE, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(template.added().count(), 0);
    }

    #[test]
    fn a_normal_dir_is_writable_and_the_probe_leaves_nothing() {
        let dir = config_dir("");
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(config.writable(), &Writability::Writable);
        assert_eq!(config.path(), dir.path.join("config"));
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_file_is_not_writable() {
        let dir = config_dir("");
        let path = dir.path.join("config");
        let _restore = crate::testing::RestoreMode::read_only(&path);
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(
            config.writable(),
            &Writability::NotWritable {
                reason: format!("{} is read-only", path.display())
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn an_unwritable_dir_is_not_writable() {
        let dir = config_dir("");
        let _restore = crate::testing::RestoreMode::read_only(&dir.path);
        if crate::testing::mode_bits_are_ignored_in(&dir.path) {
            return;
        }
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(
            config.writable(),
            &Writability::NotWritable {
                reason: format!("you cannot change files in {}", dir.path.display())
            }
        );
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_config_is_read_through_and_probed_where_it_points() {
        let real = config_dir("[reticulum]\nshare_instance = Yes\n");
        let dir = TempDir::new("rns-block-link");
        std::os::unix::fs::symlink(real.path.join("config"), dir.path.join("config")).unwrap();

        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(config.path(), dir.path.join("config"));
        assert_eq!(config.text, "[reticulum]\nshare_instance = Yes\n");
        assert_eq!(config.writable(), &Writability::Writable);

        let _restore = crate::testing::RestoreMode::read_only(&real.path);
        if crate::testing::mode_bits_are_ignored_in(&real.path) {
            return;
        }
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(
            config.writable(),
            &Writability::NotWritable {
                reason: format!("you cannot change files in {}", real.path.display())
            }
        );
    }

    #[test]
    fn refusals_use_the_mesh_glossary() {
        let missing = TempDir::new("rns-block");
        let mut refused = vec![
            format!(
                "{:#}",
                locate(&RnsdLocator::default(), &MeshRnsd::default()).unwrap_err()
            ),
            refusal_in(&missing, &tcp(DEFAULT_LOCAL_RNSD_PORT), false),
            refusal("[reticulum]\nshare_instance = No\n"),
            refusal("[reticulum]\nshared_instance_port = 4000\n"),
            refusal("[interfaces]\n# Added by Coyote (managed entry)\n[[Foo]]\n"),
        ];
        fs::create_dir(missing.path.join("config")).unwrap();
        refused.push(refusal_in(&missing, &tcp(DEFAULT_LOCAL_RNSD_PORT), false));
        refused.extend(DOUBTS.iter().map(|(text, _)| refusal(text)));
        for text in refused {
            assert!(
                crate::mesh::vocabulary::retired_terms(&text).is_empty(),
                "{text}"
            );
        }
    }
}
