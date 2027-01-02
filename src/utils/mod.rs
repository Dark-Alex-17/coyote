mod abort_signal;
mod clipboard;
mod command;
mod crypto;
mod cursor_sync;
#[cfg(unix)]
pub(crate) mod dir_fd;
pub(crate) mod fs;
mod glob;
mod html_to_md;
mod image_prep;
mod input;
mod line_editor;
mod loader;
mod logs;
pub mod native;
mod path;
pub(crate) mod process;
mod render_prompt;
mod request;
pub(crate) mod spill;
mod spinner;
mod task_cancel_guard;
pub(crate) mod termination;
pub(crate) mod untrusted_content;
mod variables;
#[cfg(windows)]
pub(crate) mod windows_acl;

pub use self::abort_signal::*;
pub use self::clipboard::{
    ClipboardContent, osc52_payload_cap, osc52_sequence, read_for_paste, set_text, set_text_native,
};
pub use self::command::*;
pub use self::crypto::*;
pub use self::cursor_sync::*;
pub(crate) use self::glob::glob_matches;
pub use self::html_to_md::*;
pub use self::image_prep::*;
pub use self::input::*;
pub use self::line_editor::{LineEditorGuard, line_editor_reading};
pub use self::loader::*;
pub use self::logs::*;
pub use self::path::*;
pub use self::render_prompt::render_prompt;
pub use self::request::*;
pub use self::spinner::*;
pub use self::task_cancel_guard::TaskCancelGuard;
pub use self::variables::*;

use anyhow::{Context, Result};
use fancy_regex::Regex;
use fuzzy_matcher::{FuzzyMatcher, skim::SkimMatcherV2};
use is_terminal::IsTerminal;
use nu_ansi_term::Color;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::VecDeque;
use std::fmt::Display;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::{cmp, env, path::PathBuf};
use syntect::highlighting::{Highlighter, Theme};
use syntect::parsing::Scope;

pub static CODE_BLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?ms)```\w*(.*)```").unwrap());
pub static THINK_TAG_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?s)^\s*<think>.*?</think>(\s*|$)").unwrap());
pub static IS_STDOUT_TERMINAL: LazyLock<bool> = LazyLock::new(|| io::stdout().is_terminal());
pub static IS_STDERR_TERMINAL: LazyLock<bool> = LazyLock::new(|| io::stderr().is_terminal());
pub static SHOW_TOOL_CALLS: LazyLock<bool> = LazyLock::new(|| {
    env::var(get_env_name("show_tool_calls"))
        .ok()
        .and_then(|v| parse_bool(&v))
        .unwrap_or_default()
});
pub static HEADLESS: AtomicBool = AtomicBool::new(false);
pub static ACP_SERVER: AtomicBool = AtomicBool::new(false);
pub static JSON_OUTPUT: AtomicBool = AtomicBool::new(false);
/// Set for the in-box exec stage of a worker run: the process keeps off the mesh,
/// declares no memory, RAG or mesh tools, and no user can answer a question.
pub static WORKER_RUN_EXEC: AtomicBool = AtomicBool::new(false);

pub fn json_output() -> bool {
    JSON_OUTPUT.load(Ordering::SeqCst)
}

pub fn worker_run_exec() -> bool {
    WORKER_RUN_EXEC.load(Ordering::SeqCst)
}

/// Where a human-facing line goes. Under `--json` stdout carries only the
/// final report, so a line that would print there moves to stderr or is
/// dropped instead.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OutputSink {
    Stdout,
    Stderr,
    Suppressed,
}

impl OutputSink {
    fn pick(under_json: bool, when_json: OutputSink) -> Self {
        if under_json { when_json } else { Self::Stdout }
    }

    /// For warnings and progress the user should still see under `--json`.
    pub fn diagnostic() -> Self {
        Self::diagnostic_under(json_output())
    }

    /// For lines that only narrate a run and are dropped under `--json`.
    pub fn chatter() -> Self {
        Self::chatter_under(json_output())
    }

    fn diagnostic_under(under_json: bool) -> Self {
        Self::pick(under_json, Self::Stderr)
    }

    fn chatter_under(under_json: bool) -> Self {
        Self::pick(under_json, Self::Suppressed)
    }

    pub fn println(self, line: impl Display) {
        match self {
            Self::Stdout => println!("{line}"),
            Self::Stderr => eprintln!("{line}"),
            Self::Suppressed => {}
        }
    }

    pub fn writer(self) -> Box<dyn Write + Send> {
        match self {
            Self::Stdout => Box::new(io::stdout()),
            Self::Stderr => Box::new(io::stderr()),
            Self::Suppressed => Box::new(io::sink()),
        }
    }
}

static ACP_PERMISSION_QUEUE: Mutex<VecDeque<Value>> = Mutex::new(VecDeque::new());

pub fn queue_acp_permission(notification: Value) {
    if let Ok(mut q) = ACP_PERMISSION_QUEUE.lock() {
        q.push_back(notification);
    }
}

pub fn drain_acp_permissions() -> Vec<Value> {
    ACP_PERMISSION_QUEUE
        .lock()
        .map(|mut q| q.drain(..).collect())
        .unwrap_or_default()
}
pub static NO_COLOR: LazyLock<bool> = LazyLock::new(|| no_color_env_set() || !*IS_STDOUT_TERMINAL);

pub fn no_color_env_set() -> bool {
    env::var("NO_COLOR")
        .ok()
        .and_then(|v| parse_bool(&v))
        .unwrap_or_default()
}

static TOOL_DIM_COLOR: OnceLock<Color> = OnceLock::new();
static TOOL_FN_COLOR: OnceLock<Color> = OnceLock::new();
static TOOL_KEY_COLOR: OnceLock<Color> = OnceLock::new();
static TOOL_WARN_COLOR: OnceLock<Color> = OnceLock::new();
static REPLAY_LABEL_COLOR: OnceLock<Color> = OnceLock::new();

pub fn init_tool_colors(theme: &Theme) {
    fn resolve(theme: &Theme, scope_str: &str) -> Option<Color> {
        let scope = Scope::new(scope_str).ok()?;
        let style = Highlighter::new(theme).style_mod_for_stack(&[scope]);
        let fg = style.foreground.or(theme.settings.foreground)?;
        let mute = |ch: u8| -> u8 { ((ch as u16 + 128) / 2) as u8 };
        Some(Color::Rgb(mute(fg.r), mute(fg.g), mute(fg.b)))
    }
    if let Some(c) = resolve(theme, "comment") {
        let _ = TOOL_DIM_COLOR.set(c);
    }
    if let Some(c) = resolve(theme, "support.function") {
        let _ = TOOL_FN_COLOR.set(c);
    }
    if let Some(c) = resolve(theme, "constant.numeric") {
        let _ = TOOL_KEY_COLOR.set(c);
    }
    if let Some(c) = resolve(theme, "string") {
        let _ = TOOL_WARN_COLOR.set(c);
    }
    let replay_color = Scope::new("entity.name")
        .ok()
        .and_then(|scope| {
            let style = Highlighter::new(theme).style_mod_for_stack(&[scope]);
            style.foreground.or(theme.settings.foreground)
        })
        .map(|fg| Color::Rgb(fg.r, fg.g, fg.b));
    if let Some(c) = replay_color {
        let _ = REPLAY_LABEL_COLOR.set(c);
    }
}

pub fn now() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

pub fn now_timestamp() -> i64 {
    chrono::Local::now().timestamp()
}

pub fn get_env_name(key: &str) -> String {
    format!("{}_{key}", env!("CARGO_CRATE_NAME"),).to_ascii_uppercase()
}

pub fn normalize_env_name(value: &str) -> String {
    value.replace('-', "_").to_ascii_uppercase()
}

pub fn parse_bool(value: &str) -> Option<bool> {
    match value {
        "1" | "true" => Some(true),
        "0" | "false" => Some(false),
        _ => None,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "stands down when crate::tui::active()"
)]
pub fn drain_stale_tty_input() {
    use crossterm::event::{poll, read};
    use std::time::{Duration, Instant};

    // Under the full-screen UI the event stream owns stdin; reading here
    // would steal its keystrokes and toggle the raw mode it set. The
    // inquire prompter drains before every widget; under the UI the modal
    // answers in its place, so this branch guards the next caller.
    // A piped stdin does not stop the drain: crossterm then reads keys from
    // /dev/tty, which is where the inquire widget reads its answer too.
    // The REPL's line editor owns both the queue and raw mode while it reads.
    if stale_drain_stands_down(*IS_STDOUT_TERMINAL) {
        return;
    }

    if crossterm::terminal::enable_raw_mode().is_err() {
        return;
    }

    let deadline = Instant::now() + Duration::from_millis(100);
    while Instant::now() < deadline {
        match poll(Duration::from_millis(10)) {
            Ok(true) => {
                if read().is_err() {
                    break;
                }
            }
            _ => break,
        }
    }

    let _ = crossterm::terminal::disable_raw_mode();
}

fn stale_drain_stands_down(stdout_is_terminal: bool) -> bool {
    crate::tui::active() || line_editor_reading() || !stdout_is_terminal
}

pub fn estimate_token_length(text: &str) -> usize {
    let weighted: usize = text.chars().map(|c| if c.is_ascii() { 1 } else { 2 }).sum();
    weighted.div_ceil(4)
}

pub fn strip_think_tag(text: &str) -> Cow<'_, str> {
    THINK_TAG_RE.replace_all(text, "")
}

pub fn extract_code_block(text: &str) -> &str {
    CODE_BLOCK_RE
        .captures(text)
        .ok()
        .and_then(|v| v?.get(1).map(|v| v.as_str().trim()))
        .unwrap_or(text)
}

pub fn convert_option_string(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_string())
    }
}

pub fn fuzzy_filter<T, F>(values: Vec<T>, get: F, pattern: &str) -> Vec<T>
where
    F: Fn(&T) -> &str,
{
    let matcher = SkimMatcherV2::default();
    let mut list: Vec<(T, i64)> = values
        .into_iter()
        .filter_map(|v| {
            let score = matcher.fuzzy_match(get(&v), pattern)?;
            Some((v, score))
        })
        .collect();
    list.sort_unstable_by_key(|b| cmp::Reverse(b.1));
    list.into_iter().map(|(v, _)| v).collect()
}

pub fn pretty_error(err: &anyhow::Error) -> String {
    pretty_error_with(err, |link| link.to_string())
}

/// `pretty_error` with each link of the chain spelled by `show`.
pub fn pretty_error_with(
    err: &anyhow::Error,
    show: impl Fn(&(dyn std::error::Error + 'static)) -> String,
) -> String {
    let mut output = vec![];
    let mut links = err.chain().map(show);
    output.push(format!("Error: {}", links.next().unwrap_or_default()));
    let causes: Vec<_> = links.collect();
    let causes_len = causes.len();
    if causes_len > 0 {
        output.push("\nCaused by:".to_string());
        if causes_len == 1 {
            output.push(format!("    {}", indent_text(&causes[0], 4).trim()));
        } else {
            for (i, cause) in causes.into_iter().enumerate() {
                output.push(format!("{i:5}: {}", indent_text(cause, 7).trim()));
            }
        }
    }
    output.join("\n")
}

pub fn indent_text<T: ToString>(s: T, size: usize) -> String {
    let indent_str = " ".repeat(size);
    s.to_string()
        .split('\n')
        .map(|line| format!("{indent_str}{line}"))
        .collect::<Vec<String>>()
        .join("\n")
}

pub fn error_text(input: &str) -> String {
    color_text(input, Color::Red)
}

/// `error_text` for text going to stderr, keyed on stderr being a terminal rather than
/// stdout, so a redirected stdout does not strip the colour and a redirected stderr
/// does not get escape codes.
pub fn stderr_error_text(input: &str) -> String {
    if !colour_for_stderr(*IS_STDERR_TERMINAL, no_color_env_set()) {
        return input.to_string();
    }
    nu_ansi_term::Style::new()
        .fg(Color::Red)
        .paint(input)
        .to_string()
}

fn colour_for_stderr(is_tty: bool, no_color: bool) -> bool {
    is_tty && !no_color
}

pub fn warning_text(input: &str) -> String {
    color_text(input, Color::Yellow)
}

pub fn muted_warning_text(input: &str) -> String {
    if *NO_COLOR {
        return input.to_string();
    }
    let color = TOOL_WARN_COLOR.get().copied().unwrap_or(Color::Fixed(136));
    color.paint(input).to_string()
}

pub fn color_text(input: &str, color: Color) -> String {
    if *NO_COLOR {
        return input.to_string();
    }
    nu_ansi_term::Style::new()
        .fg(color)
        .paint(input)
        .to_string()
}

pub fn dimmed_text(input: &str) -> String {
    if *NO_COLOR {
        return input.to_string();
    }
    tool_dim_color().paint(input).to_string()
}

pub fn cyan_bold_text(input: &str) -> String {
    if *NO_COLOR {
        return input.to_string();
    }
    tool_name_text_forced(input)
}

/// `cyan_bold_text` without the `NO_COLOR` gate, for a caller that settled colour itself.
pub(crate) fn tool_name_text_forced(input: &str) -> String {
    tool_name_style().paint(input).to_string()
}

/// The style `tool_name_text_forced` paints with.
pub(crate) fn tool_name_style() -> nu_ansi_term::Style {
    nu_ansi_term::Style::new().fg(tool_fn_color()).bold()
}

pub fn replay_label_text(input: &str) -> String {
    if *NO_COLOR {
        return input.to_string();
    }
    let color = REPLAY_LABEL_COLOR.get().copied().unwrap_or(Color::Green);
    nu_ansi_term::Style::new()
        .fg(color)
        .bold()
        .paint(input)
        .to_string()
}

pub fn magenta_text(input: &str) -> String {
    if *NO_COLOR {
        return input.to_string();
    }
    tool_key_color().paint(input).to_string()
}

/// The muted colour of a tool call line's punctuation, as the theme set it.
pub(crate) fn tool_dim_color() -> Color {
    TOOL_DIM_COLOR.get().copied().unwrap_or(Color::Fixed(243))
}

/// The colour of a tool call line's function name.
pub(crate) fn tool_fn_color() -> Color {
    TOOL_FN_COLOR.get().copied().unwrap_or(Color::Fixed(73))
}

/// The colour of a tool call line's argument names.
pub(crate) fn tool_key_color() -> Color {
    TOOL_KEY_COLOR.get().copied().unwrap_or(Color::Fixed(133))
}

pub fn multiline_text(input: &str) -> String {
    input
        .split('\n')
        .enumerate()
        .map(|(i, v)| {
            if i == 0 {
                v.to_string()
            } else {
                format!(".. {v}")
            }
        })
        .collect::<Vec<String>>()
        .join("\n")
}

pub fn temp_file(prefix: &str, suffix: &str) -> PathBuf {
    env::temp_dir().join(format!(
        "{}-{}{prefix}{}{suffix}",
        env!("CARGO_CRATE_NAME").to_lowercase(),
        std::process::id(),
        uuid::Uuid::new_v4()
    ))
}

pub fn is_url(path: &str) -> bool {
    path.starts_with("http://") || path.starts_with("https://")
}

pub fn set_proxy(
    mut builder: reqwest::ClientBuilder,
    proxy: &str,
) -> Result<reqwest::ClientBuilder> {
    builder = builder.no_proxy();
    if !proxy.is_empty() && proxy != "-" {
        builder = builder
            .proxy(reqwest::Proxy::all(proxy).with_context(|| format!("Invalid proxy `{proxy}`"))?);
    };
    Ok(builder)
}

pub fn decode_bin<T: serde::de::DeserializeOwned>(data: &[u8]) -> Result<T> {
    let (v, _) = bincode::serde::decode_from_slice(data, bincode::config::legacy())?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn the_stale_drain_stands_down_while_the_line_editor_reads() {
        let _keyboard = LineEditorGuard::hold();
        assert!(stale_drain_stands_down(true));
    }

    #[test]
    #[serial]
    fn the_stale_drain_runs_on_a_terminal_nothing_else_owns() {
        let _shell = crate::tui::OwnerGuard::shell_for_test();
        assert!(!line_editor_reading());
        assert!(!stale_drain_stands_down(true));
    }

    #[test]
    #[serial]
    fn the_stale_drain_stands_down_under_the_tui() {
        let _tui = crate::tui::OwnerGuard::tui_for_test();
        assert!(stale_drain_stands_down(true));
    }

    #[test]
    #[serial]
    fn the_stale_drain_stands_down_off_a_terminal() {
        let _shell = crate::tui::OwnerGuard::shell_for_test();
        assert!(!line_editor_reading());
        assert!(stale_drain_stands_down(false));
    }

    #[test]
    fn stderr_colour_needs_a_terminal_and_no_opt_out() {
        assert!(colour_for_stderr(true, false));
        assert!(!colour_for_stderr(true, true));
        assert!(!colour_for_stderr(false, false));
        assert!(!colour_for_stderr(false, true));
    }

    #[test]
    fn sinks_are_stdout_without_json_and_the_requested_sink_under_it() {
        let cases = [
            (false, OutputSink::Stdout, OutputSink::Stdout),
            (true, OutputSink::Stderr, OutputSink::Suppressed),
        ];
        for (under_json, diagnostic, chatter) in cases {
            assert_eq!(
                OutputSink::diagnostic_under(under_json),
                diagnostic,
                "diagnostic, under_json {under_json}"
            );
            assert_eq!(
                OutputSink::chatter_under(under_json),
                chatter,
                "chatter, under_json {under_json}"
            );
        }
    }

    #[test]
    fn a_suppressed_writer_accepts_and_drops_everything() {
        let mut writer = OutputSink::Suppressed.writer();
        assert_eq!(writer.write(b"dropped").unwrap(), 7);
        writer.flush().unwrap();
    }

    #[test]
    #[cfg(not(target_os = "windows"))]
    fn test_safe_join_path() {
        assert_eq!(
            safe_join_path("/home/user/dir1", "files/file1"),
            Some(PathBuf::from("/home/user/dir1/files/file1"))
        );
        assert!(safe_join_path("/home/user/dir1", "/files/file1").is_none());
        assert!(safe_join_path("/home/user/dir1", "../file1").is_none());
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn test_safe_join_path() {
        assert_eq!(
            safe_join_path("C:\\Users\\user\\dir1", "files/file1"),
            Some(PathBuf::from("C:\\Users\\user\\dir1\\files\\file1"))
        );
        assert!(safe_join_path("C:\\Users\\user\\dir1", "/files/file1").is_none());
        assert!(safe_join_path("C:\\Users\\user\\dir1", "../file1").is_none());
    }
}
