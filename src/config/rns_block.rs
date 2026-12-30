//! Finds the config file rnsd reads, checks that it serves the shared instance `mesh.rnsd`
//! names, and reads its lines so a writer can edit only the `[[...]]` blocks Coyote added
//! and single `[reticulum]` keys. The search order is rnsd's default one: an rnsd started
//! with `--config <dir>` reads another file, and the interface check after a restart is
//! what catches that.

use super::mesh_config::{DEFAULT_LOCAL_RNSD_INSTANCE, DEFAULT_LOCAL_RNSD_PORT, MeshRnsd};
use crate::function::write_file_atomic;
use crate::mesh::{LocalEndpoint, RnsdLocator};

use anyhow::{Context, Result, anyhow, bail};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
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
/// The top-level `[reticulum]` keys rnsd reads as one value each; a comma would make
/// ConfigObj hand rnsd a list.
const SINGLE_VALUE_KEYS: [&str; 6] = [
    "share_instance",
    "shared_instance_type",
    "shared_instance_port",
    "instance_name",
    "discover_interfaces",
    "autoconnect_discovered_interfaces",
];

/// rnsd's config file, read whole: every line classified and the blocks under
/// `[interfaces]` found.
#[derive(Debug)]
pub(crate) struct RnsConfig {
    /// `<dir>/config`, the name rnsd reads, even when it is a link to another file.
    path: PathBuf,
    /// The file `path` resolves to, which a write replaces so a link survives it.
    target: PathBuf,
    text: String,
    /// Concatenating every line's span gives `text` back.
    lines: Vec<Line>,
    blocks: Vec<Block>,
    writable: Writability,
    /// The endpoint the file serves, which no edit may change.
    served: LocalEndpoint,
    abstract_sockets: bool,
}

impl RnsConfig {
    /// The config file rnsd reads.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The file a write replaces: `path`, or the file it links to.
    pub(crate) fn target(&self) -> &Path {
        &self.target
    }

    /// The names of the blocks Coyote added, without their `Coyote: ` prefix.
    pub(crate) fn added(&self) -> impl Iterator<Item = &str> {
        added_names(&self.blocks)
    }

    /// Each block Coyote added, by its name without the `Coyote: ` prefix, with its
    /// `(key, value)` lines above its first sub-block, in order and unquoted.
    pub(crate) fn added_blocks(&self) -> Vec<(String, Vec<(String, String)>)> {
        let Ok(layout) = parse(&self.path, &self.text) else {
            return Vec::new();
        };
        added_names(&layout.blocks)
            .filter_map(|name| {
                let settings = block_settings(&self.text, &layout, name)?;
                Some((
                    name.to_string(),
                    settings
                        .into_iter()
                        .map(|(key, value)| (key.to_string(), value.to_string()))
                        .collect(),
                ))
            })
            .collect()
    }

    /// The value `[reticulum]` gives the key `setting` sets, unquoted, `None` when unset.
    pub(crate) fn setting_now(&self, setting: Setting) -> Option<String> {
        let layout = parse(&self.path, &self.text).ok()?;
        layout
            .reticulum_keys
            .get(setting.key())
            .map(|(_, value)| value.clone())
    }

    /// Whether `[reticulum]` already holds `setting`'s value as rnsd reads it, so `Yes`
    /// and `true` both count for a boolean.
    pub(crate) fn has_setting(&self, setting: Setting) -> bool {
        let Some(now) = self.setting_now(setting) else {
            return false;
        };
        match setting {
            Setting::DiscoverInterfaces(wanted) => config_bool(&now) == Some(wanted),
            Setting::AutoconnectDiscoveredInterfaces(wanted) => now.parse::<u8>() == Ok(wanted),
        }
    }

    /// The text after `changes`, applied in order and read back; nothing is written.
    pub(crate) fn edited(&self, changes: &[Change]) -> Result<String> {
        let mut text = self.text.clone();
        for change in changes {
            let layout = parse(&self.path, &text).map_err(|_| self.not_read_back())?;
            text = match change {
                Change::Add { name, settings } => {
                    add_block(&self.path, &text, &layout, &clean_name(name)?, settings)?
                }
                Change::Remove { name } => remove_block(&self.path, &text, &layout, name)?,
                Change::Set(setting) => set_key(&text, &layout, *setting),
                Change::Unset(setting) => unset_key(&text, &layout, setting.key()),
            };
        }
        self.check_read_back(changes, &text)?;
        Ok(text)
    }

    /// Refuses `text` unless parsing it gives what `changes` should leave: the added
    /// blocks, each with exactly its settings in order, the set keys, no unset key, and
    /// the served endpoint unchanged.
    fn check_read_back(&self, changes: &[Change], text: &str) -> Result<()> {
        let after = parse(&self.path, text).map_err(|_| self.not_read_back())?;
        let mut expected: BTreeSet<String> = self.added().map(str::to_string).collect();
        let mut blocks = BTreeMap::new();
        let mut keys = BTreeMap::new();
        let mut unset = BTreeSet::new();
        for change in changes {
            match change {
                Change::Add { name, settings } => {
                    let name = clean_name(name)?;
                    expected.insert(name.clone());
                    blocks.insert(name, settings);
                }
                Change::Remove { name } => {
                    expected.remove(name);
                    blocks.remove(name);
                }
                Change::Set(setting) => {
                    keys.insert(setting.key(), setting.value());
                    unset.remove(setting.key());
                }
                Change::Unset(setting) => {
                    keys.remove(setting.key());
                    unset.insert(setting.key());
                }
            }
        }
        let added: BTreeSet<String> = added_names(&after.blocks).map(str::to_string).collect();
        let blocks_read_back = blocks.iter().all(|(name, settings)| {
            block_settings(text, &after, name).is_some_and(|read| {
                read.iter().copied().eq(settings
                    .iter()
                    .map(|(key, value)| (key.as_str(), value.as_str())))
            })
        });
        let keys_read_back = keys.iter().all(|(key, value)| {
            after
                .reticulum_keys
                .get(*key)
                .is_some_and(|(_, read)| read == value)
        });
        let unset_read_back = unset
            .iter()
            .all(|key| !after.reticulum_keys.contains_key(*key));
        let served = served_endpoint(&self.path, &after.reticulum_keys, self.abstract_sockets)
            .ok()
            .flatten();
        if added != expected
            || !blocks_read_back
            || !keys_read_back
            || !unset_read_back
            || served.as_ref() != Some(&self.served)
        {
            return Err(self.not_read_back());
        }
        Ok(())
    }

    fn not_read_back(&self) -> anyhow::Error {
        anyhow!(
            "Coyote's change to your mesh service config at {} did not read back as written; \
             nothing was written",
            self.path.display()
        )
    }

    /// Writes [`Self::edited`] over the file after backing it up to `<file>.bak`, or
    /// returns what to do by hand when the file is not writable; writes nothing when the
    /// edit leaves the text as it is. The backup holds the text
    /// from before the last apply only, and the rewritten file keeps its mode bits but not
    /// its group, ACLs or extended attributes.
    pub(crate) fn apply(&self, changes: &[Change]) -> Result<Applied> {
        let edited = self.edited(changes)?;
        if edited == self.text {
            return Ok(Applied::Unchanged);
        }
        if let Writability::NotWritable { reason } = &self.writable {
            return Ok(Applied::Manual {
                path: self.path.clone(),
                reason: reason.clone(),
                steps: changes
                    .iter()
                    .map(|change| self.manual_step(change))
                    .collect::<Result<_>>()?,
            });
        }

        let shown = self.path.display();
        let cannot_read = || format!("Your mesh service config at {shown} cannot be read");
        // A second open of the target `read` resolved, not a new resolution of `path`: the
        // bytes on disk must still be the ones parsed before anything replaces them.
        let mut file = File::open(&self.target).with_context(cannot_read)?;
        let metadata = file.metadata().with_context(cannot_read)?;
        let mut on_disk = Vec::new();
        file.read_to_end(&mut on_disk).with_context(cannot_read)?;
        if on_disk != self.text.as_bytes() {
            bail!(
                "Your mesh service config at {shown} changed after Coyote read it; nothing was \
                 written, try again"
            );
        }
        let file_name = self
            .target
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| {
                anyhow!(
                    "Unable to extract file name from path: {}",
                    self.target.display()
                )
            })?;
        let backup = self.target.with_file_name(format!("{file_name}.bak"));
        if fs::symlink_metadata(&backup).is_ok_and(|metadata| metadata.file_type().is_symlink()) {
            bail!(
                "Your mesh service config backup at {} is a symlink; Coyote does not write \
                 through it. Replace it with a regular file or delete it, then try again",
                backup.display()
            );
        }
        write_private_copy(&backup, &format!("{file_name}.bak"), &self.text)
            .with_context(|| format!("Failed to write '{}'", backup.display()))?;
        write_file_atomic(&self.target, &edited, file_mode(&metadata))
            .with_context(|| format!("Failed to write '{}'", self.target.display()))?;
        Ok(Applied::Written { backup })
    }

    fn manual_step(&self, change: &Change) -> Result<ManualStep> {
        Ok(match change {
            Change::Add { name, settings } => {
                let name = clean_name(name)?;
                let lines = block_lines(&self.text, &self.lines, &self.blocks, &name, settings);
                ManualStep::AddBlock {
                    text: lines.iter().map(|line| format!("{line}\n")).collect(),
                }
            }
            Change::Remove { name } => ManualStep::RemoveBlock {
                name: format!("{NAME_PREFIX}{name}"),
            },
            Change::Set(setting) => ManualStep::SetKey {
                line: setting.line(),
            },
            Change::Unset(setting) => ManualStep::UnsetKey {
                line: setting.line(),
            },
        })
    }
}

/// A `[reticulum]` key Coyote sets, and only these: discovery on or off, and how many
/// discovered interfaces rnsd connects to on its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Setting {
    DiscoverInterfaces(bool),
    AutoconnectDiscoveredInterfaces(u8),
}

impl Setting {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::DiscoverInterfaces(_) => "discover_interfaces",
            Self::AutoconnectDiscoveredInterfaces(_) => "autoconnect_discovered_interfaces",
        }
    }

    /// The value as Coyote writes it.
    pub(crate) fn value(self) -> String {
        match self {
            Self::DiscoverInterfaces(true) => "Yes".to_string(),
            Self::DiscoverInterfaces(false) => "No".to_string(),
            Self::AutoconnectDiscoveredInterfaces(count) => count.to_string(),
        }
    }

    fn line(self) -> String {
        format!("{} = {}", self.key(), self.value())
    }
}

/// One edit [`RnsConfig::edited`] makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Change {
    /// Adds `[[Coyote: <name>]]` under `[interfaces]` with `settings`, in order. `[` and
    /// `]` are dropped from the name.
    Add {
        name: String,
        settings: Vec<(String, String)>,
    },
    /// Removes the block Coyote added as `[[Coyote: <name>]]`, its marker line with it.
    Remove {
        name: String,
    },
    Set(Setting),
    /// Deletes the `[reticulum]` line of the key `setting` sets; `setting` is the line
    /// Coyote wrote, which the steps by hand spell. A key that is not there is left so.
    Unset(Setting),
}

/// What to do by hand when Coyote cannot write the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ManualStep {
    /// Lines to put under `[interfaces]`.
    AddBlock { text: String },
    /// The full name, `Coyote: <name>`, of the block to delete with its marker line.
    RemoveBlock { name: String },
    /// A `key = value` line for `[reticulum]`, replacing the key's line if it has one.
    SetKey { line: String },
    /// A `key = value` line to delete from `[reticulum]`.
    UnsetKey { line: String },
}

/// What [`RnsConfig::apply`] did.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Applied {
    /// The file holds the edited text, with its old mode bits but not its group, ACLs or
    /// extended attributes; `backup` holds the text from before this apply, replacing any
    /// earlier backup.
    Written { backup: PathBuf },
    /// The changes leave the text as it is, so neither the file nor its backup was written.
    Unchanged,
    /// Nothing was written: `reason` says why, `steps` what to change in `path` by hand.
    Manual {
        path: PathBuf,
        reason: String,
        steps: Vec<ManualStep>,
    },
}

/// Whether Coyote can change rnsd's config. Not an error: a caller that cannot write
/// still shows the block and where it goes. On unix a file owned by another user is not
/// writable either.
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
    /// Line indices from the section's header to the next section's.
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
    let not_a_file = || {
        anyhow!(
            "Your mesh service config at {shown} is not a regular file; move it aside and \
             start the mesh service once so it writes its config, then try again"
        )
    };
    let refuse = |err: std::io::Error| {
        if err.kind() == ErrorKind::NotFound {
            anyhow!(
                "Your mesh service config at {shown} does not exist; start the mesh service \
                 once so it writes its config, then try again"
            )
        } else {
            anyhow::Error::new(err).context(cannot_read())
        }
    };
    // One lstat decides whether to resolve: a plain file keeps its path as given, since
    // canonicalize would also resolve links in the dir. Everything else about the file
    // comes from the one open handle below; a directory is refused before opening it,
    // which Windows does not allow.
    let entry = fs::symlink_metadata(&path).map_err(refuse)?;
    let target = if entry.file_type().is_symlink() {
        crate::mesh::canonicalize(&path).map_err(refuse)?
    } else if entry.is_dir() {
        return Err(not_a_file());
    } else {
        path.clone()
    };
    let mut file = File::open(&target).map_err(refuse)?;
    let metadata = file.metadata().with_context(cannot_read)?;
    if !metadata.is_file() {
        return Err(not_a_file());
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).with_context(cannot_read)?;
    let Ok(text) = String::from_utf8(bytes) else {
        bail!(
            "Your mesh service config at {shown} is not UTF-8 text; fix it by hand and try again"
        );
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
    let writable = writability(target.parent().unwrap_or(dir), &target, &metadata);
    Ok(RnsConfig {
        path,
        target,
        text,
        lines: layout.lines,
        blocks: layout.blocks,
        writable,
        served,
        abstract_sockets,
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
                    let raw = &text[value.clone()];
                    if SINGLE_VALUE_KEYS.contains(&key.as_str())
                        && !raw.starts_with(['\'', '"'])
                        && raw.contains(',')
                    {
                        return Err(doubt(
                            path,
                            index + 1,
                            &format!("sets `{key}` to more than one value, separated by a comma"),
                        ));
                    }
                    let value = unquoted(raw).to_string();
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
    // ConfigObj splits lines on `\n` alone, so it reads one line where an editor may show two.
    if content.contains('\r') {
        return Err("has a carriage return in the middle of a line".to_string());
    }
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

/// A ConfigObj boolean, as rnsd reads `share_instance` with `as_bool` (RNS 1.6.2,
/// RNS/Reticulum.py:593-595, in `__apply_config`).
pub(crate) fn config_bool(value: &str) -> Option<bool> {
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
///
/// Read from RNS 1.6.2, RNS/Reticulum.py (`__init__` and `__apply_config`):
/// `share_instance` defaults on (:330); `shared_instance_type` is lowercased and only
/// `tcp` or `unix` counts (:602-606), unix unless tcp on Linux and Android and tcp
/// elsewhere (:874-879, `use_af_unix` in RNS/vendor/platformutils.py:59-61);
/// `instance_name` is read on Linux and Android only (:597-600) and defaults to
/// `default` (:884-885); `shared_instance_port` is `int()`'d whenever set (:608-610) and
/// defaults to 37428 (:327).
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

/// Whether the file at `path`, whose `metadata` this is, can be changed and a new file
/// made in `dir`, the directory it sits in. The last check creates a dot-file in `dir` and
/// deletes it at once.
fn writability(dir: &Path, path: &Path, metadata: &fs::Metadata) -> Writability {
    if metadata.permissions().readonly() {
        return Writability::NotWritable {
            reason: format!("{} is read-only", path.display()),
        };
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no preconditions and cannot fail.
        let me = unsafe { libc::geteuid() };
        if let foreign @ Writability::NotWritable { .. } =
            owner_writability(metadata.uid(), me, path)
        {
            return foreign;
        }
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

/// A file owned by `file_uid` is not Coyote's to change when it runs as another user.
#[cfg(unix)]
fn owner_writability(file_uid: u32, my_uid: u32, path: &Path) -> Writability {
    if file_uid == my_uid {
        Writability::Writable
    } else {
        Writability::NotWritable {
            reason: format!("{} belongs to another user", path.display()),
        }
    }
}

#[cfg(unix)]
fn file_mode(metadata: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(metadata.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn file_mode(_metadata: &fs::Metadata) -> Option<u32> {
    None
}

/// Writes `text` to a new sibling file readable only by its owner, then renames it over
/// `path`, which replaces a link at `path` instead of writing through it.
fn write_private_copy(path: &Path, file_name: &str, text: &str) -> std::io::Result<()> {
    use std::io::Write;
    #[cfg(unix)]
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let staging = path.with_file_name(format!(".{file_name}.tmp.{}.{nanos}", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o600);
    let file = options.open(&staging)?;
    let write_synced = |mut file: File| -> std::io::Result<()> {
        file.write_all(text.as_bytes())?;
        // The umask can strip bits from the creation mode, so set it exactly.
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
        file.sync_all()
    };
    let written = write_synced(file).and_then(|()| fs::rename(&staging, path));
    if written.is_err() {
        let _ = fs::remove_file(&staging);
    }
    written
}

fn added_names(blocks: &[Block]) -> impl Iterator<Item = &str> {
    blocks
        .iter()
        .filter(|block| block.marked)
        .filter_map(|block| block.name.strip_prefix(NAME_PREFIX))
}

/// The name of the block Coyote adds for `name`, `Coyote: <name>`, which rnsd reports as
/// the interface's `short_name`.
pub(crate) fn block_name(name: &str) -> Result<String> {
    Ok(format!("{NAME_PREFIX}{}", clean_name(name)?))
}

/// `name` without `[` and `]` and trimmed, refused when nothing is left or it holds text
/// Coyote cannot write.
fn clean_name(name: &str) -> Result<String> {
    let cleaned: String = name.chars().filter(|c| !matches!(c, '[' | ']')).collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() {
        bail!("Coyote cannot add a block with an empty name to your mesh service config");
    }
    check_writable_text(cleaned)?;
    Ok(cleaned.to_string())
}

/// Refuses text that would end a line, start a comment, make a list, open a quote, split
/// a setting or read as a header.
fn check_writable_text(text: &str) -> Result<()> {
    if text.contains(['\n', '\r', '#', ',', '\'', '"', '=']) || text.trim().starts_with('[') {
        bail!(
            "Coyote cannot write `{text}` into your mesh service config: it holds a line \
             break, a `#`, a comma, a quote or an `=`, or starts with `[`"
        );
    }
    Ok(())
}

fn check_setting_name(key: &str) -> Result<()> {
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!(
            "Coyote cannot write the setting `{key}` into your mesh service config: a setting \
             name may hold only letters, digits and `_`"
        );
    }
    Ok(())
}

/// `text` with `[[Coyote: <name>]]` and its marker line added after the last block under
/// `[interfaces]`, so comments between that block and what follows stay below it.
fn add_block(
    path: &Path,
    text: &str,
    layout: &Layout,
    name: &str,
    settings: &[(String, String)],
) -> Result<String> {
    for (key, value) in settings {
        check_setting_name(key)?;
        check_writable_text(value)?;
    }
    let full = format!("{NAME_PREFIX}{name}");
    if layout.blocks.iter().any(|block| block.name == full) {
        bail!(
            "Your mesh service config at {} already has the block `[[{full}]]`; remove it \
             first or pick another name",
            path.display()
        );
    }
    let mut lines = block_lines(text, &layout.lines, &layout.blocks, name, settings);
    let at = match (&layout.interfaces, layout.blocks.last()) {
        (_, Some(block)) => {
            layout.lines[last_content_line(&layout.lines, block)]
                .span
                .end
        }
        (Some(section), None) => layout.lines[section.start].span.end,
        (None, None) => {
            lines.insert(0, format!("[{INTERFACES}]"));
            text.len()
        }
    };
    Ok(insert_lines(text, at, &lines))
}

/// The `(key, value)` lines of the marked block `Coyote: <name>` above its first
/// sub-block, in order and unquoted, or `None` when there is no such block.
fn block_settings<'a>(
    text: &'a str,
    layout: &'a Layout,
    name: &str,
) -> Option<Vec<(&'a str, &'a str)>> {
    let full = format!("{NAME_PREFIX}{name}");
    let block = layout
        .blocks
        .iter()
        .find(|block| block.marked && block.name == full)?;
    Some(
        layout.lines[block.lines.start + 1..block.lines.end]
            .iter()
            .take_while(|line| !matches!(line.kind, LineKind::Header { .. }))
            .filter_map(|line| match &line.kind {
                LineKind::Key { key, value } => {
                    Some((key.as_str(), unquoted(&text[value.clone()])))
                }
                _ => None,
            })
            .collect(),
    )
}

/// The marker line, header and settings of the block `Coyote: <name>`, indented like the
/// last block in `lines` or, with none, like rnsd's own template.
fn block_lines(
    text: &str,
    lines: &[Line],
    blocks: &[Block],
    name: &str,
    settings: &[(String, String)],
) -> Vec<String> {
    let (header, key) = match blocks.last() {
        Some(block) => {
            let header = indent(text, &lines[block.lines.start]);
            let key = lines[block.lines.start + 1..block.lines.end]
                .iter()
                .take_while(|line| !matches!(line.kind, LineKind::Header { .. }))
                .find(|line| matches!(line.kind, LineKind::Key { .. }))
                .map_or_else(
                    || format!("{header}  "),
                    |line| indent(text, line).to_string(),
                );
            (header.to_string(), key)
        }
        None => ("  ".to_string(), "    ".to_string()),
    };
    let mut block = vec![
        format!("{header}{MARKER}"),
        format!("{header}[[{NAME_PREFIX}{name}]]"),
    ];
    block.extend(
        settings
            .iter()
            .map(|(setting, value)| format!("{key}{setting} = {value}")),
    );
    block
}

/// `text` without the marked block `Coyote: <name>`: its marker line through its last line
/// that is neither blank nor a comment.
fn remove_block(path: &Path, text: &str, layout: &Layout, name: &str) -> Result<String> {
    let full = format!("{NAME_PREFIX}{name}");
    let Some(block) = layout
        .blocks
        .iter()
        .find(|block| block.marked && block.name == full)
    else {
        bail!(
            "Your mesh service config at {} has no block `[[{full}]]` that Coyote added",
            path.display()
        );
    };
    let start = layout.lines[block.lines.start - 1].span.start;
    let end = layout.lines[last_content_line(&layout.lines, block)]
        .span
        .end;
    Ok(format!("{}{}", &text[..start], &text[end..]))
}

/// `text` with `setting` as a top-level `[reticulum]` key: an existing value replaced in
/// place, else a new line after the section's last top-level key.
fn set_key(text: &str, layout: &Layout, setting: Setting) -> String {
    let value = setting.value();
    if let Some((index, current)) = layout.reticulum_keys.get(setting.key())
        && let LineKind::Key { value: range, .. } = &layout.lines[*index].kind
    {
        if *current == value {
            return text.to_string();
        }
        return format!("{}{value}{}", &text[..range.start], &text[range.end..]);
    }
    let Some(section) = &layout.reticulum else {
        // ConfigObj files keys above the first section under no section, so the new
        // section goes right above it rather than at the very start.
        let at = layout
            .lines
            .iter()
            .find(|line| matches!(line.kind, LineKind::Header { .. }))
            .map_or(text.len(), |line| {
                if line.span.start == 0 && text.starts_with('\u{feff}') {
                    '\u{feff}'.len_utf8()
                } else {
                    line.span.start
                }
            });
        return insert_lines(text, at, &[format!("[{RETICULUM}]"), setting.line()]);
    };
    match layout
        .reticulum_keys
        .values()
        .map(|(index, _)| *index)
        .max()
    {
        Some(last) => {
            let line = &layout.lines[last];
            let indented = format!("{}{}", indent(text, line), setting.line());
            insert_lines(text, line.span.end, &[indented])
        }
        None => insert_lines(
            text,
            layout.lines[section.start].span.end,
            &[setting.line()],
        ),
    }
}

/// `text` without the top-level `[reticulum]` line of `key`, its line ending included.
fn unset_key(text: &str, layout: &Layout, key: &str) -> String {
    let Some((index, _)) = layout.reticulum_keys.get(key) else {
        return text.to_string();
    };
    let span = &layout.lines[*index].span;
    format!("{}{}", &text[..span.start], &text[span.end..])
}

/// `text` with `lines` inserted at byte `at`, each ended the way `text` ends its lines.
/// `at` is the start of a line or the end of `text`.
fn insert_lines(text: &str, at: usize, lines: &[String]) -> String {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::from(&text[..at]);
    if at == text.len() && !text.is_empty() && !text.ends_with('\n') {
        out.push_str(eol);
    }
    for line in lines {
        out.push_str(line);
        out.push_str(eol);
    }
    out.push_str(&text[at..]);
    out
}

fn indent<'a>(text: &'a str, line: &Line) -> &'a str {
    let raw = &text[line.span.clone()];
    &raw[..raw.len() - raw.trim_start().len()]
}

/// The index of the last line of `block` that is neither blank nor a comment; comments
/// after it more likely belong to what follows.
fn last_content_line(lines: &[Line], block: &Block) -> usize {
    block
        .lines
        .clone()
        .rev()
        .find(|&index| !matches!(lines[index].kind, LineKind::Blank | LineKind::Comment))
        .unwrap_or(block.lines.start)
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

    /// The block `add("Lan")` writes, indented like the template's blocks.
    const LAN: &str = "  # Added by Coyote (managed entry)\n  [[Coyote: Lan]]\n    \
                       type = AutoInterface\n    enabled = Yes\n";

    fn relay_template() -> String {
        TEMPLATE
            .replace("@RELAY_HOST@", "relay.example")
            .replace("@RELAY_PORT@", "4242")
    }

    fn add(name: &str) -> Change {
        Change::Add {
            name: name.to_string(),
            settings: vec![
                ("type".to_string(), "AutoInterface".to_string()),
                ("enabled".to_string(), "Yes".to_string()),
            ],
        }
    }

    fn add_with(key: &str, value: &str) -> Change {
        Change::Add {
            name: "Lan".to_string(),
            settings: vec![(key.to_string(), value.to_string())],
        }
    }

    fn remove(name: &str) -> Change {
        Change::Remove {
            name: name.to_string(),
        }
    }

    fn edited(text: &str, changes: &[Change]) -> String {
        read_text(text, &tcp(DEFAULT_LOCAL_RNSD_PORT), false)
            .unwrap()
            .edited(changes)
            .unwrap_or_else(|err| panic!("{text:?}: {err:#}"))
    }

    /// The refusal of `changes` to the config holding `text`, with its path shown as `<path>`.
    fn edit_refusal(text: &str, changes: &[Change]) -> String {
        let dir = config_dir(text);
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let err = config.edited(changes).unwrap_err();
        format!("{err:#}").replace(&config.path().display().to_string(), "<path>")
    }

    /// The refusal to apply a change to a config edited after Coyote read it.
    fn lost_update_refusal() -> String {
        let dir = config_dir(TEMPLATE);
        let path = dir.path.join("config");
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        fs::write(&path, format!("{TEMPLATE}# edited\n")).unwrap();
        let err = config.apply(&[add("Lan")]).unwrap_err();
        format!("{err:#}").replace(&path.display().to_string(), "<path>")
    }

    /// `(removed, inserted)`: the bytes of `original` that `edited` replaces and what it
    /// puts in their place, every byte before and after them being identical.
    fn difference(original: &str, edited: &str) -> (String, String) {
        let (old, new) = (original.as_bytes(), edited.as_bytes());
        let prefix = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        let room = old.len().min(new.len()) - prefix;
        let suffix = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take(room)
            .take_while(|(a, b)| a == b)
            .count();
        (
            String::from_utf8(old[prefix..old.len() - suffix].to_vec()).unwrap(),
            String::from_utf8(new[prefix..new.len() - suffix].to_vec()).unwrap(),
        )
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
        (
            "[reticulum]\nshare_instance = Yes\rinstance_name = x\n",
            "has a carriage return in the middle of a line (line 2)",
        ),
        (
            "[interfaces]\n  [[a]]\n    type = x\r    enabled = Yes\r\n",
            "has a carriage return in the middle of a line (line 3)",
        ),
        (
            "[reticulum]\ninstance_name = a, b\n",
            "sets `instance_name` to more than one value, separated by a comma (line 2)",
        ),
        (
            "[reticulum]\nshare_instance = Yes,\n",
            "sets `share_instance` to more than one value, separated by a comma (line 2)",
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
            "[reticulum]\ninterface_discovery_sources = a, b\n".to_string(),
            "[interfaces]\n  [[a]]\n    type = AutoInterface\n    devices = wlan0, eth0\n"
                .to_string(),
            "[reticulum]\ninstance_name = default # a, b\n".to_string(),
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
        let layout = parse(Path::new("config"), text).unwrap();
        assert_eq!(layout.reticulum, Some(0..2));
        assert_eq!(layout.interfaces, Some(2..7));
        let blocks: Vec<(&str, Range<usize>)> = layout
            .blocks
            .iter()
            .map(|block| (block.name.as_str(), block.lines.clone()))
            .collect();
        assert_eq!(blocks, [("a", 3..6), ("b", 6..7)]);

        let none = parse(Path::new("config"), "").unwrap();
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
    fn a_marked_block_is_read_back_with_its_settings_and_without_its_sub_blocks() {
        let text = "[interfaces]\n  # Added by Coyote (managed entry)\n  [[Coyote: Foo]]\n    \
                    type = TCPClientInterface\n    target_host = 'a.example'\n    \
                    [[[sub]]]\n      port = 1\n  [[Coyote: Bar]]\n    type = AutoInterface\n";
        let config = read_text(text, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(
            config.added_blocks(),
            [(
                "Foo".to_string(),
                vec![
                    ("type".to_string(), "TCPClientInterface".to_string()),
                    ("target_host".to_string(), "a.example".to_string()),
                ]
            )]
        );

        let template = read_text(TEMPLATE, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert!(template.added_blocks().is_empty());
    }

    #[test]
    fn a_setting_is_read_as_written_and_counts_as_held_as_rnsd_reads_it() {
        let discover = Setting::DiscoverInterfaces(true);
        let autoconnect = Setting::AutoconnectDiscoveredInterfaces(3);
        let template = read_text(TEMPLATE, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(template.setting_now(discover), None);
        assert!(!template.has_setting(discover));
        assert!(!template.has_setting(autoconnect));

        for (discover_value, discover_held, autoconnect_value, autoconnect_held) in [
            ("Yes", true, "3", true),
            ("true", true, "'3'", true),
            ("No", false, "03", true),
            ("maybe", false, "2", false),
            ("on", true, "three", false),
        ] {
            let text = format!(
                "[reticulum]\ndiscover_interfaces = {discover_value}\n\
                 autoconnect_discovered_interfaces = {autoconnect_value}\n"
            );
            let config = read_text(&text, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
            assert_eq!(
                config.setting_now(discover).as_deref(),
                Some(discover_value)
            );
            assert_eq!(config.has_setting(discover), discover_held, "{text}");
            assert_eq!(
                config.has_setting(Setting::DiscoverInterfaces(false)),
                discover_value == "No",
                "{text}"
            );
            assert_eq!(config.has_setting(autoconnect), autoconnect_held, "{text}");
        }
    }

    #[test]
    fn a_normal_dir_is_writable_and_the_probe_leaves_nothing() {
        let dir = config_dir("");
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(config.writable, Writability::Writable);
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
            config.writable,
            Writability::NotWritable {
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
            config.writable,
            Writability::NotWritable {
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
        assert_eq!(config.writable, Writability::Writable);

        let _restore = crate::testing::RestoreMode::read_only(&real.path);
        if crate::testing::mode_bits_are_ignored_in(&real.path) {
            return;
        }
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(
            config.writable,
            Writability::NotWritable {
                reason: format!("you cannot change files in {}", real.path.display())
            }
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_owned_by_another_user_is_not_writable() {
        let path = Path::new("/etc/reticulum/config");
        assert_eq!(owner_writability(1000, 1000, path), Writability::Writable);
        assert_eq!(
            owner_writability(0, 1000, path),
            Writability::NotWritable {
                reason: "/etc/reticulum/config belongs to another user".to_string()
            }
        );
    }

    #[test]
    fn an_added_block_follows_the_last_block_and_removing_it_restores_the_text() {
        let empty = "[reticulum]\nshare_instance = Yes\n[interfaces]\n\n[logging]\nloglevel = 4\n";
        for (text, before) in [
            (TEMPLATE.to_string(), "    target_port = @RELAY_PORT@\n"),
            (relay_template(), "    target_port = 4242\n"),
            (empty.to_string(), "[interfaces]\n"),
        ] {
            let added = edited(&text, &[add("Lan")]);
            assert_eq!(difference(&text, &added), (String::new(), LAN.to_string()));
            assert!(added.contains(&format!("{before}{LAN}")), "{added}");

            let config = read_text(&added, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
            assert_eq!(config.added().collect::<Vec<_>>(), ["Lan"]);
            assert_eq!(config.edited(&[remove("Lan")]).unwrap(), text);
            assert_eq!(edited(&text, &[add("Lan"), remove("Lan")]), text);
        }
    }

    #[test]
    fn an_added_block_keeps_crlf_line_endings() {
        let text = "[reticulum]\r\nshare_instance = Yes\r\n[interfaces]\r\n  [[a]]\r\n    \
                    type = x\r\n\r\n[logging]\r\n";
        let added = edited(text, &[add("Lan")]);
        assert_eq!(
            difference(text, &added),
            (String::new(), LAN.replace('\n', "\r\n"))
        );
        assert_eq!(edited(&added, &[remove("Lan")]), text);
    }

    #[test]
    fn an_added_block_lands_at_the_end_when_nothing_follows_it() {
        let unended = "[interfaces]\n  [[a]]\n    type = x";
        assert_eq!(edited(unended, &[add("Lan")]), format!("{unended}\n{LAN}"));

        let no_interfaces = "[reticulum]\nshare_instance = Yes\n";
        assert_eq!(
            edited(no_interfaces, &[add("Lan")]),
            format!("{no_interfaces}[interfaces]\n{LAN}")
        );
        assert_eq!(edited("", &[add("Lan")]), format!("[interfaces]\n{LAN}"));
        assert_eq!(
            edited("[reticulum]\nshare_instance = Yes", &[add("Lan")]),
            format!("[reticulum]\nshare_instance = Yes\n[interfaces]\n{LAN}")
        );
    }

    #[test]
    fn an_added_block_copies_the_indentation_of_the_last_block() {
        let text = "[interfaces]\n\t[[a]]\n\t\ttype = x\n";
        assert_eq!(
            edited(text, &[add("Lan")]),
            format!(
                "{text}\t# Added by Coyote (managed entry)\n\t[[Coyote: Lan]]\n\t\t\
                 type = AutoInterface\n\t\tenabled = Yes\n"
            )
        );
    }

    #[test]
    fn brackets_and_outer_spaces_are_cleaned_from_a_name() {
        for name in ["[Lan]", " Lan ", "[[Lan]]"] {
            assert_eq!(edited("", &[add(name)]), format!("[interfaces]\n{LAN}"));
        }
    }

    #[test]
    fn the_block_name_is_the_prefixed_cleaned_name_and_refuses_what_a_block_cannot_hold() {
        for name in ["[Lan]", " Lan ", "[[Lan]]"] {
            assert_eq!(block_name(name).unwrap(), "Coyote: Lan");
        }
        assert_eq!(block_name("a/b").unwrap(), "Coyote: a/b");
        assert!(block_name("[]").is_err());
        assert!(block_name("a#b").is_err());
    }

    #[test]
    fn a_set_key_replaces_only_its_value_or_follows_the_last_key() {
        let on = Setting::DiscoverInterfaces(true);
        let set = |text: &str, setting: Setting| edited(text, &[Change::Set(setting)]);

        let added = set(TEMPLATE, on);
        assert_eq!(
            difference(TEMPLATE, &added),
            (String::new(), "discover_interfaces = Yes\n".to_string())
        );
        assert!(added.contains("instance_name = default\ndiscover_interfaces = Yes\n"));
        let keys = parse(Path::new("config"), &added).unwrap().reticulum_keys;
        assert_eq!(keys["discover_interfaces"].1, "Yes");

        let relay = relay_template();
        let count = set(&relay, Setting::AutoconnectDiscoveredInterfaces(3));
        assert_eq!(
            difference(&relay, &count),
            (
                String::new(),
                "autoconnect_discovered_interfaces = 3\n".to_string()
            )
        );

        let quoted = "[reticulum]\ndiscover_interfaces = \"No\"  # off\n";
        assert_eq!(
            difference(quoted, &set(quoted, on)),
            ("\"No\"".to_string(), "Yes".to_string())
        );
        assert_eq!(set(quoted, Setting::DiscoverInterfaces(false)), quoted);

        for (text, expected) in [
            (
                "[reticulum]\n  share_instance = Yes\n[interfaces]\n",
                "[reticulum]\n  share_instance = Yes\n  discover_interfaces = Yes\n[interfaces]\n",
            ),
            (
                "[reticulum]\n\n[interfaces]\n",
                "[reticulum]\ndiscover_interfaces = Yes\n\n[interfaces]\n",
            ),
            (
                "[reticulum]\r\nshare_instance = Yes\r\n",
                "[reticulum]\r\nshare_instance = Yes\r\ndiscover_interfaces = Yes\r\n",
            ),
            (
                "[reticulum]\nshare_instance = Yes",
                "[reticulum]\nshare_instance = Yes\ndiscover_interfaces = Yes\n",
            ),
            (
                "[interfaces]\n  [[a]]\n",
                "[reticulum]\ndiscover_interfaces = Yes\n[interfaces]\n  [[a]]\n",
            ),
            (
                "\u{feff}[interfaces]\n",
                "\u{feff}[reticulum]\ndiscover_interfaces = Yes\n[interfaces]\n",
            ),
            (
                "loglevel = 4\n[logging]\n",
                "loglevel = 4\n[reticulum]\ndiscover_interfaces = Yes\n[logging]\n",
            ),
            ("", "[reticulum]\ndiscover_interfaces = Yes\n"),
        ] {
            assert_eq!(set(text, on), expected, "{text:?}");
        }
    }

    #[test]
    fn edits_coyote_cannot_make_are_refused() {
        let unmarked = "[interfaces]\n  [[Coyote: Lan]]\n    type = AutoInterface\n";
        let marked = "[interfaces]\n  # Added by Coyote (managed entry)\n  [[Coyote: Lan]]\n";
        for text in [unmarked, marked] {
            assert_eq!(
                edit_refusal(text, &[add("Lan")]),
                "Your mesh service config at <path> already has the block `[[Coyote: Lan]]`; \
                 remove it first or pick another name"
            );
        }
        for (text, name) in [(unmarked, "Lan"), (marked, "Other"), ("", "Lan")] {
            assert_eq!(
                edit_refusal(text, &[remove(name)]),
                format!(
                    "Your mesh service config at <path> has no block `[[Coyote: {name}]]` that \
                     Coyote added"
                )
            );
        }

        let cannot_write = |text: &str| {
            format!(
                "Coyote cannot write `{text}` into your mesh service config: it holds a line \
                 break, a `#`, a comma, a quote or an `=`, or starts with `[`"
            )
        };
        for name in ["a#b", "a,b", "a'b", "a\"b", "a\nb", "a\rb", "a=b"] {
            assert_eq!(edit_refusal("", &[add(name)]), cannot_write(name));
        }
        for value in ["'x'", "a=b", "[x", " [[x]]"] {
            assert_eq!(
                edit_refusal("", &[add_with("type", value)]),
                cannot_write(value)
            );
        }
        for key in [
            "", "type, x", "type = x", "[type", "ty pe", "type#", "t\u{e9}",
        ] {
            assert_eq!(
                edit_refusal("", &[add_with(key, "y")]),
                format!(
                    "Coyote cannot write the setting `{key}` into your mesh service config: a \
                     setting name may hold only letters, digits and `_`"
                )
            );
        }
        for name in ["", " [ ] ", "[[]]"] {
            assert_eq!(
                edit_refusal("", &[add(name)]),
                "Coyote cannot add a block with an empty name to your mesh service config"
            );
        }
    }

    /// The read-back refusal for `text` claimed as the result of adding `add("Lan")` to
    /// the template, with the config path shown as `<path>`.
    fn read_back_refusal(text: &str) -> String {
        let dir = config_dir(TEMPLATE);
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let err = config.check_read_back(&[add("Lan")], text).unwrap_err();
        format!("{err:#}").replace(&config.path().display().to_string(), "<path>")
    }

    #[test]
    fn an_added_block_must_read_back_with_its_settings_in_order() {
        let dir = config_dir(TEMPLATE);
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let added = config.edited(&[add("Lan")]).unwrap();
        config.check_read_back(&[add("Lan")], &added).unwrap();

        let not_read_back = "Coyote's change to your mesh service config at <path> did not \
                             read back as written; nothing was written";
        let changed = added.replace("enabled = Yes", "enabled = No");
        let swapped = added.replace(
            "type = AutoInterface\n    enabled = Yes",
            "enabled = Yes\n    type = AutoInterface",
        );
        let extra = added.replace("enabled = Yes\n", "enabled = Yes\n    devices = eth0\n");
        let short = added.replace("    enabled = Yes\n", "");
        for text in [changed, swapped, extra, short, TEMPLATE.to_string()] {
            assert_ne!(text, added);
            assert_eq!(read_back_refusal(&text), not_read_back, "{text:?}");
        }
    }

    #[test]
    fn an_unset_key_loses_only_its_line() {
        let on = Setting::DiscoverInterfaces(true);
        let unset = |text: &str| edited(text, &[Change::Unset(on)]);
        let text = "[reticulum]\r\n  share_instance = Yes\r\n  # discovery\r\n  \
                    discover_interfaces = Yes  # on\r\n  autoconnect_discovered_interfaces = 3\r\n\
                    [interfaces]\r\n";
        assert_eq!(
            unset(text),
            "[reticulum]\r\n  share_instance = Yes\r\n  # discovery\r\n  \
             autoconnect_discovered_interfaces = 3\r\n[interfaces]\r\n"
        );
        let last = "[reticulum]\nshare_instance = Yes\ndiscover_interfaces = Yes";
        assert_eq!(unset(last), "[reticulum]\nshare_instance = Yes\n");
        for absent in [
            TEMPLATE,
            "",
            "[interfaces]\n  [[a]]\n    discover_interfaces = Yes\n",
        ] {
            assert_eq!(unset(absent), absent, "{absent:?}");
        }
    }

    #[test]
    fn an_unset_key_must_read_back_gone() {
        let text = "[reticulum]\ndiscover_interfaces = Yes\n";
        let dir = config_dir(text);
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let changes = [Change::Unset(Setting::DiscoverInterfaces(true))];
        config.check_read_back(&changes, "[reticulum]\n").unwrap();
        for still in [text, "[reticulum]\ndiscover_interfaces = No\n"] {
            let err = config.check_read_back(&changes, still).unwrap_err();
            assert_eq!(
                format!("{err:#}").replace(&config.path().display().to_string(), "<path>"),
                "Coyote's change to your mesh service config at <path> did not read back as \
                 written; nothing was written",
                "{still:?}"
            );
        }
    }

    #[test]
    fn the_instance_type_is_read_as_rnsd_reads_it() {
        for kind in ["unix", "UNIX", "foo"] {
            let text = format!(
                "[reticulum]\nshared_instance_type = {kind}\nshared_instance_port = 4243\n"
            );
            read_text(&text, &abstract_instance("default"), true).unwrap();
            read_text(&text, &tcp(4243), false).unwrap();
        }
    }

    #[cfg(unix)]
    fn backup_link_refusal(held: &str) -> String {
        let dir = config_dir(TEMPLATE);
        let elsewhere = TempDir::new("rns-block-bak");
        let aimed = elsewhere.path.join("kept");
        fs::write(&aimed, held).unwrap();
        let backup = dir.path.join("config.bak");
        std::os::unix::fs::symlink(&aimed, &backup).unwrap();

        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let err = config.apply(&[add("Lan")]).unwrap_err();
        assert_eq!(
            fs::read_link(&backup).unwrap(),
            aimed,
            "the backup link was replaced"
        );
        assert_eq!(fs::read_to_string(&aimed).unwrap(), held);
        assert_eq!(
            fs::read_to_string(dir.path.join("config")).unwrap(),
            TEMPLATE
        );
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 2);
        format!("{err:#}").replace(&backup.display().to_string(), "<bak path>")
    }

    #[cfg(unix)]
    #[test]
    fn apply_refuses_a_backup_that_is_a_link_and_writes_nothing() {
        for held in ["something else\n", TEMPLATE] {
            assert_eq!(
                backup_link_refusal(held),
                "Your mesh service config backup at <bak path> is a symlink; Coyote does not \
                 write through it. Replace it with a regular file or delete it, then try again"
            );
        }
    }

    #[test]
    fn apply_backs_up_the_file_and_writes_the_edit() {
        let dir = config_dir(TEMPLATE);
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let changes = [add("Lan"), Change::Set(Setting::DiscoverInterfaces(true))];
        let expected = config.edited(&changes).unwrap();
        assert_eq!(
            config.apply(&changes).unwrap(),
            Applied::Written {
                backup: dir.path.join("config.bak")
            }
        );
        assert_eq!(
            fs::read_to_string(dir.path.join("config")).unwrap(),
            expected
        );
        assert_eq!(
            fs::read_to_string(dir.path.join("config.bak")).unwrap(),
            TEMPLATE
        );
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 2);

        let written = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(written.added().collect::<Vec<_>>(), ["Lan"]);
    }

    #[cfg(unix)]
    #[test]
    fn apply_keeps_the_file_mode_and_writes_a_private_backup() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o7777;
        for original in [0o640, 0o600] {
            let dir = config_dir(TEMPLATE);
            let path = dir.path.join("config");
            fs::set_permissions(&path, fs::Permissions::from_mode(original)).unwrap();
            let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
            config.apply(&[add("Lan")]).unwrap();
            assert_eq!(mode(&path), original);
            assert_eq!(mode(&dir.path.join("config.bak")), 0o600);
            assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn apply_replaces_the_file_by_rename() {
        use std::os::unix::fs::MetadataExt;
        let dir = config_dir(TEMPLATE);
        let path = dir.path.join("config");
        let before = fs::metadata(&path).unwrap().ino();
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        config.apply(&[add("Lan")]).unwrap();
        assert_ne!(fs::metadata(&path).unwrap().ino(), before);

        let real = config_dir(TEMPLATE);
        let aimed = real.path.join("config");
        let linked = TempDir::new("rns-block-link");
        let link = linked.path.join("config");
        std::os::unix::fs::symlink(&aimed, &link).unwrap();
        let target_before = fs::metadata(&aimed).unwrap().ino();
        let link_before = fs::symlink_metadata(&link).unwrap().ino();
        let config = read(&linked.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        config.apply(&[add("Lan")]).unwrap();
        assert_ne!(fs::metadata(&aimed).unwrap().ino(), target_before);
        let link_after = fs::symlink_metadata(&link).unwrap();
        assert!(link_after.file_type().is_symlink());
        assert_eq!(link_after.ino(), link_before);
        assert_eq!(fs::read_link(&link).unwrap(), aimed);
    }

    #[test]
    fn apply_of_a_change_that_keeps_the_text_writes_nothing() {
        let text = "[reticulum]\ndiscover_interfaces = Yes\n";
        let dir = config_dir(text);
        let path = dir.path.join("config");
        let backup = dir.path.join("config.bak");
        fs::write(&backup, "older\n").unwrap();
        #[cfg(unix)]
        let inode = |path: &Path| std::os::unix::fs::MetadataExt::ino(&fs::metadata(path).unwrap());
        #[cfg(unix)]
        let before = (inode(&path), inode(&backup));

        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        assert_eq!(
            config
                .apply(&[Change::Set(Setting::DiscoverInterfaces(true))])
                .unwrap(),
            Applied::Unchanged
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert_eq!(fs::read_to_string(&backup).unwrap(), "older\n");
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 2);
        #[cfg(unix)]
        assert_eq!((inode(&path), inode(&backup)), before);
    }

    #[test]
    fn a_backup_that_cannot_be_replaced_leaves_the_file_and_no_staging_copy() {
        let dir = config_dir(TEMPLATE);
        let backup = dir.path.join("config.bak");
        fs::create_dir(&backup).unwrap();
        fs::write(backup.join("kept"), "kept\n").unwrap();

        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        config.apply(&[add("Lan")]).unwrap_err();
        assert_eq!(
            fs::read_to_string(dir.path.join("config")).unwrap(),
            TEMPLATE
        );
        assert_eq!(fs::read_to_string(backup.join("kept")).unwrap(), "kept\n");
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn apply_to_a_read_only_file_returns_the_steps_and_writes_nothing() {
        let text = "[interfaces]\n  # Added by Coyote (managed entry)\n  [[Coyote: Old]]\n    \
                    type = AutoInterface\n";
        let dir = config_dir(text);
        let path = dir.path.join("config");
        let _restore = crate::testing::RestoreMode::read_only(&path);
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let changes = [
            add("Lan"),
            remove("Old"),
            Change::Set(Setting::AutoconnectDiscoveredInterfaces(2)),
        ];
        assert_eq!(
            config.apply(&changes).unwrap(),
            Applied::Manual {
                path: path.clone(),
                reason: format!("{} is read-only", path.display()),
                steps: vec![
                    ManualStep::AddBlock {
                        text: LAN.to_string()
                    },
                    ManualStep::RemoveBlock {
                        name: "Coyote: Old".to_string()
                    },
                    ManualStep::SetKey {
                        line: "autoconnect_discovered_interfaces = 2".to_string()
                    },
                ],
            }
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn the_step_by_hand_for_an_unset_key_is_the_line_to_delete() {
        let text =
            "[reticulum]\ndiscover_interfaces = Yes\nautoconnect_discovered_interfaces = 3\n";
        let dir = config_dir(text);
        let path = dir.path.join("config");
        let _restore = crate::testing::RestoreMode::read_only(&path);
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let changes = [
            Change::Unset(Setting::DiscoverInterfaces(true)),
            Change::Unset(Setting::AutoconnectDiscoveredInterfaces(3)),
        ];
        let Applied::Manual { steps, .. } = config.apply(&changes).unwrap() else {
            panic!("a read-only file is changed by hand");
        };
        assert_eq!(
            steps,
            [
                ManualStep::UnsetKey {
                    line: "discover_interfaces = Yes".to_string()
                },
                ManualStep::UnsetKey {
                    line: "autoconnect_discovered_interfaces = 3".to_string()
                },
            ]
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn apply_refuses_a_file_changed_after_it_was_read() {
        assert_eq!(
            lost_update_refusal(),
            "Your mesh service config at <path> changed after Coyote read it; nothing was \
             written, try again"
        );

        let dir = config_dir(TEMPLATE);
        let path = dir.path.join("config");
        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        fs::write(&path, "").unwrap();
        config.apply(&[add("Lan")]).unwrap_err();
        assert_eq!(fs::read_to_string(&path).unwrap(), "");
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn apply_through_a_link_writes_the_file_it_points_to() {
        let real = config_dir(TEMPLATE);
        let dir = TempDir::new("rns-block-link");
        let link = dir.path.join("config");
        std::os::unix::fs::symlink(real.path.join("config"), &link).unwrap();

        let config = read(&dir.path, &tcp(DEFAULT_LOCAL_RNSD_PORT), false).unwrap();
        let expected = config.edited(&[add("Lan")]).unwrap();
        assert_eq!(
            config.apply(&[add("Lan")]).unwrap(),
            Applied::Written {
                backup: real.path.join("config.bak")
            }
        );
        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(real.path.join("config")).unwrap(),
            expected
        );
        assert_eq!(
            fs::read_to_string(real.path.join("config.bak")).unwrap(),
            TEMPLATE
        );
        assert_eq!(fs::read_dir(&dir.path).unwrap().count(), 1);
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
        refused.extend([
            edit_refusal("[interfaces]\n  [[Coyote: Lan]]\n", &[add("Lan")]),
            edit_refusal("", &[remove("Lan")]),
            edit_refusal("", &[add("a#b")]),
            edit_refusal("", &[add("[]")]),
            edit_refusal("", &[add_with("type", "[x")]),
            edit_refusal("", &[add_with("type = x", "y")]),
            read_back_refusal(TEMPLATE),
            lost_update_refusal(),
        ]);
        #[cfg(unix)]
        {
            if let Writability::NotWritable { reason } =
                owner_writability(0, 1, Path::new("config"))
            {
                refused.push(reason);
            }
            refused.push(backup_link_refusal("x\n"));
        }
        for text in refused {
            assert!(
                crate::mesh::vocabulary::retired_terms(&text).is_empty(),
                "{text}"
            );
        }
    }
}
