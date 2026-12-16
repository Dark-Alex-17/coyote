//! Reading and following a run's log, with the header and footer lines
//! built from its record.

use super::format::{duration_text, started_text, status_text};
use super::model::RunRecord;
use anyhow::{Context, Result};
use chrono::{DateTime, Local, TimeZone};
use futures_util::FutureExt;
use nu_ansi_term::Style;
use std::fmt::Display;
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::iter::Peekable;
use std::path::Path;
use std::str::Chars;
use std::time::Duration;

/// How often following and waiting look at a run again.
pub(crate) const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// The rule above a log: the run's id, group, label, agent, model and start
/// time, leaving out what the record does not have.
pub(crate) fn header<Tz: TimeZone>(record: &RunRecord, now: &DateTime<Tz>, colour: bool) -> String
where
    Tz::Offset: Display,
{
    let mut fields = vec![format!("run {}", record.id), clean(&record.group)];
    fields.extend(record.label.as_deref().map(clean));
    fields.extend(record.agent.as_deref().map(clean));
    fields.extend(record.model.as_deref().map(clean));
    if let Some(started) = record.started_at {
        fields.push(format!("started {}", started_text(started, now)));
    }
    rule(&fields.join(" · "), colour) // debris-exempt
}

/// `run 52 ended: success after 7m25s`, or `None` while the run is not
/// finished. A run that never started has no duration.
pub(crate) fn ended_text(record: &RunRecord) -> Option<String> {
    if !record.status.is_finished() {
        return None;
    }
    let (id, status) = (record.id, status_text(record));
    let text = match (record.started_at, record.ended_at) {
        (Some(started), Some(ended)) => {
            let duration = (ended - started).to_std().unwrap_or_default();
            format!("run {id} ended: {status} after {}", duration_text(duration))
        }
        _ => format!("run {id} ended: {status}"),
    };
    Some(clean(&text))
}

/// `ended_text` as a rule like the header's.
pub(crate) fn footer(record: &RunRecord, colour: bool) -> Option<String> {
    ended_text(record).map(|text| rule(&text, colour))
}

fn rule(text: &str, colour: bool) -> String {
    let line = format!("── {text} ──"); // debris-exempt
    if colour {
        Style::new().dimmed().paint(line).to_string()
    } else {
        line
    }
}

/// The run's whole log, or its last `last_n` lines. A run that has not
/// started has no log file yet, which reads as empty.
pub(crate) fn read_log(record: &RunRecord, last_n: Option<usize>) -> Result<String> {
    let bytes = match fs::read(&record.log_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => Vec::new(),
        Err(err) => {
            return Err(err).with_context(|| {
                format!(
                    "Failed to read the log of run {} at '{}'",
                    record.id,
                    record.log_path.display()
                )
            });
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    Ok(match last_n {
        Some(n) => last_lines(&text, n).to_string(),
        None => text.into_owned(),
    })
}

fn last_lines(text: &str, n: usize) -> &str {
    if n == 0 {
        return "";
    }
    let body = text.strip_suffix('\n').unwrap_or(text);
    match body.rmatch_indices('\n').nth(n - 1) {
        Some((at, _)) => &text[at + 1..],
        None => text,
    }
}

/// Writes the header, the log or its last `last_n` lines and, once the run
/// has finished, the footer.
pub(crate) fn write_log(
    record: &RunRecord,
    last_n: Option<usize>,
    colour: bool,
    sink: &mut impl Write,
) -> Result<()> {
    writeln!(sink, "{}", header(record, &Local::now(), colour))?;
    let log = read_log(record, last_n)?;
    sink.write_all(sanitize(&log, colour).as_bytes())?;
    if !log.is_empty() && !log.ends_with('\n') {
        writeln!(sink)?;
    }
    if let Some(footer) = footer(record, colour) {
        writeln!(sink, "{footer}")?;
    }
    sink.flush()?;
    Ok(())
}

/// Writes the header and the log of the run `refresh` returns, then every
/// line appended to `log_path`, until the run finishes and the footer is
/// written or `abort` completes. Either way the run is left as it is.
pub(crate) async fn follow(
    log_path: &Path,
    mut refresh: impl AsyncFnMut() -> Result<RunRecord>,
    abort: impl Future<Output = ()>,
    colour: bool,
    sink: &mut impl Write,
) -> Result<()> {
    let mut abort = std::pin::pin!(abort);
    // Polled once before the header is written, so a signal listener behind
    // `abort` is installed by the time anyone watching sees the follow start.
    if abort.as_mut().now_or_never().is_some() {
        return Ok(());
    }
    let mut record = refresh().await?;
    writeln!(sink, "{}", header(&record, &Local::now(), colour))?;
    let mut tail = LogTail::default();
    loop {
        // The record is read before the log, so once it says finished every
        // line the run wrote is already in the file.
        tail.write_new(log_path, colour, sink)?;
        if let Some(footer) = footer(&record, colour) {
            tail.write_rest(colour, sink)?;
            writeln!(sink, "{footer}")?;
            sink.flush()?;
            return Ok(());
        }
        sink.flush()?;
        tokio::select! {
            () = &mut abort => return Ok(()),
            next = async {
                tokio::time::sleep(POLL_INTERVAL).await;
                refresh().await
            } => record = next?,
        }
    }
}

/// How far a follow has read a log. Only whole lines are written, so an
/// escape sequence or a character split across two reads stays intact.
#[derive(Default)]
struct LogTail {
    offset: u64,
    partial: Vec<u8>,
}

impl LogTail {
    fn write_new(&mut self, path: &Path, colour: bool, sink: &mut impl Write) -> Result<()> {
        let mut file = match File::open(path) {
            Ok(file) => file,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Failed to open the log '{}'", path.display()));
            }
        };
        file.seek(SeekFrom::Start(self.offset))?;
        let read = file.read_to_end(&mut self.partial)?;
        self.offset += read as u64;
        if let Some(end) = self.partial.iter().rposition(|&byte| byte == b'\n') {
            let lines: Vec<u8> = self.partial.drain(..=end).collect();
            sink.write_all(sanitize(&String::from_utf8_lossy(&lines), colour).as_bytes())?;
        }
        Ok(())
    }

    /// Writes a last line the log ends without a line break.
    fn write_rest(&mut self, colour: bool, sink: &mut impl Write) -> Result<()> {
        if !self.partial.is_empty() {
            let rest = String::from_utf8_lossy(&self.partial).into_owned();
            writeln!(sink, "{}", sanitize(&rest, colour))?;
            self.partial.clear();
        }
        Ok(())
    }
}

/// A record field made safe for the one-line header and footer: no escape
/// sequences or controls, and line breaks and tabs become spaces.
fn clean(field: &str) -> String {
    sanitize(field, false).replace(['\n', '\t'], " ")
}

/// Text from a run made safe for a terminal. Only SGR colour sequences
/// survive, and only with `keep_sgr`; every other escape sequence and every
/// control character but tab and newline is dropped, so a log cannot move
/// the cursor, set the title or write the clipboard.
fn sanitize(text: &str, keep_sgr: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => escape(&mut chars, keep_sgr, &mut out),
            '\u{9b}' => {
                csi(&mut chars);
            }
            '\u{90}' | '\u{98}' | '\u{9d}' | '\u{9e}' | '\u{9f}' => skip_string(&mut chars),
            '\t' | '\n' => out.push(c),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out
}

/// Consumes what follows an ESC, writing it back only when it is an SGR
/// sequence and `keep_sgr` is set.
fn escape(chars: &mut Peekable<Chars>, keep_sgr: bool, out: &mut String) {
    match chars.peek() {
        Some('[') => {
            chars.next();
            if let Some(params) = csi(chars)
                && keep_sgr
            {
                out.push_str(&format!("\x1b[{params}m"));
            }
        }
        Some(']' | 'P' | 'X' | '^' | '_') => {
            chars.next();
            skip_string(chars);
        }
        Some(' '..='/') => {
            while chars.next_if(|c| (' '..='/').contains(c)).is_some() {}
            chars.next_if(|c| ('0'..='~').contains(c));
        }
        Some('0'..='~') => {
            chars.next();
        }
        _ => {}
    }
}

/// Consumes a CSI body after its introducer and returns the parameters when
/// it is an SGR sequence (digits, `;` and `:` ending in `m`).
fn csi(chars: &mut Peekable<Chars>) -> Option<String> {
    let mut params = String::new();
    while let Some(c) = chars.next_if(|c| (' '..='?').contains(c)) {
        params.push(c);
    }
    let last = chars.next_if(|c| ('@'..='~').contains(c))?;
    let sgr = last == 'm'
        && params
            .chars()
            .all(|c| c.is_ascii_digit() || c == ';' || c == ':');
    sgr.then_some(params)
}

/// Consumes an OSC, DCS, SOS, PM or APC body up to BEL or ST. Without a
/// terminator the body runs to the end of the text, and all of it is dropped.
fn skip_string(chars: &mut Peekable<Chars>) {
    while let Some(c) = chars.next() {
        match c {
            '\x07' | '\u{9c}' => return,
            '\x1b' => {
                chars.next_if_eq(&'\\');
                return;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::TempDir;
    use crate::runs::model::RunStatus;
    use crate::runs::model::test_support::record;
    use chrono::{FixedOffset, Utc};
    use std::cell::Cell;

    fn at(hour: u32, minute: u32, second: u32) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 15, hour, minute, second)
            .unwrap()
    }

    fn finished(status: RunStatus, exit_code: Option<i32>) -> RunRecord {
        RunRecord {
            exit_code,
            started_at: Some(at(13, 5, 40)),
            ended_at: Some(at(13, 13, 5)),
            ..record(52, "reviews", status)
        }
    }

    #[test]
    fn the_header_names_the_run_and_what_it_runs() {
        let now = FixedOffset::east_opt(0)
            .unwrap()
            .with_ymd_and_hms(2026, 12, 15, 14, 0, 0)
            .unwrap();
        let full = RunRecord {
            label: Some("web-app/pr:812#jdoe@44ab01c9".to_string()),
            agent: Some("pr-reviewer".to_string()),
            model: Some("claude:claude-sonnet-5-5".to_string()),
            started_at: Some(at(13, 5, 40)),
            ..record(52, "reviews", RunStatus::Running)
        };

        assert_eq!(
            header(&full, &now, false),
            "── run 52 · reviews · web-app/pr:812#jdoe@44ab01c9 · pr-reviewer · claude:claude-sonnet-5-5 · started 13:05:40 ──" // debris-exempt
        );
        assert_eq!(
            header(&record(3, "default", RunStatus::Queued), &now, false),
            "── run 3 · default ──" // debris-exempt
        );
    }

    #[test]
    fn the_footer_gives_the_status_and_how_long_the_run_took() {
        assert_eq!(
            footer(&finished(RunStatus::Success, Some(0)), false).as_deref(),
            Some("── run 52 ended: success after 7m25s ──") // debris-exempt
        );
        assert_eq!(
            ended_text(&finished(RunStatus::Failed, Some(1))).as_deref(),
            Some("run 52 ended: failed (1) after 7m25s")
        );
        assert_eq!(
            ended_text(&record(4, "default", RunStatus::DependencyFailed)).as_deref(),
            Some("run 4 ended: dependency-failed")
        );
        assert_eq!(
            footer(&record(5, "default", RunStatus::Running), false),
            None
        );
    }

    #[test]
    fn colour_dims_the_header_and_footer() {
        let run = finished(RunStatus::Success, Some(0));
        let dim = Style::new().dimmed();

        assert_eq!(
            footer(&run, true).unwrap(),
            dim.paint(footer(&run, false).unwrap()).to_string()
        );
        assert_eq!(
            header(&run, &Local::now(), true),
            dim.paint(header(&run, &Local::now(), false)).to_string()
        );
    }

    #[test]
    fn the_last_lines_are_counted_from_the_end() {
        let log = "a\nb\nc\nd\n";

        assert_eq!(last_lines(log, 3), "b\nc\nd\n");
        assert_eq!(last_lines(log, 4), log);
        assert_eq!(last_lines(log, 9), log);
        assert_eq!(last_lines(log, 0), "");
        assert_eq!(last_lines("a\nb", 1), "b");
    }

    #[test]
    fn read_log_returns_the_whole_log_or_its_tail_and_nothing_before_a_start() {
        let dir = TempDir::new("runs-log-read");
        let run = RunRecord {
            log_path: dir.path.join("52.log"),
            ..record(52, "reviews", RunStatus::Running)
        };

        assert_eq!(read_log(&run, None).unwrap(), "");
        fs::write(&run.log_path, "one\ntwo\nthree\nfour\n").unwrap();
        assert_eq!(read_log(&run, None).unwrap(), "one\ntwo\nthree\nfour\n");
        assert_eq!(read_log(&run, Some(3)).unwrap(), "two\nthree\nfour\n");
    }

    #[test]
    fn colour_sequences_are_stripped_without_colour() {
        assert_eq!(
            sanitize(
                "\x1b[1;31mred\x1b[0m plain \x1b(Bx\x1b]0;title\x07y\x1b]8;;u\x1b\\z",
                false
            ),
            "red plain xyz"
        );
        assert_eq!(sanitize("\x1b[31mred\x1b[0m", false), "red");
    }

    #[test]
    fn colour_keeps_sgr_sequences_and_nothing_else() {
        let sgr = "\x1b[31mred\x1b[0m \x1b[38:5:208mx\x1b[m";
        assert_eq!(sanitize(sgr, true), sgr);
        assert_eq!(sanitize(sgr, false), "red x");
    }

    #[test]
    fn osc_sequences_are_removed_with_or_without_colour() {
        for colour in [true, false] {
            assert_eq!(sanitize("a\x1b]52;c;aGVsbG8=\x07b", colour), "ab");
            assert_eq!(sanitize("a\x1b]0;pwned\x1b\\b", colour), "ab");
            assert_eq!(
                sanitize("a\x1b]8;;http://x\x1b\\link\x1b]8;;\x1b\\", colour),
                "alink"
            );
        }
    }

    #[test]
    fn cursor_and_screen_sequences_are_removed_with_colour() {
        assert_eq!(
            sanitize("a\x1b[2Ab\x1b[Hc\x1b[2Jd\x1b[?25le\x1b[1;31;2Hf", true),
            "abcdef"
        );
    }

    #[test]
    fn device_and_private_strings_and_short_escapes_are_removed() {
        for colour in [true, false] {
            assert_eq!(
                sanitize(
                    "a\x1bPq#0\x1b\\b\x1bXsos\x1b\\c\x1b^pm\x1b\\d\x1b_apc\x07e",
                    colour
                ),
                "abcde"
            );
            assert_eq!(sanitize("a\x1b7b\x1bcc\x1b(Bd\x1bMe", colour), "abcde");
        }
    }

    #[test]
    fn bare_controls_are_removed_but_tab_and_newline_kept() {
        for colour in [true, false] {
            assert_eq!(
                sanitize("a\rb\x07c\x08d\x7fe\x1b\tf\ng\x00", colour),
                "abcde\tf\ng"
            );
        }
    }

    #[test]
    fn c1_controls_are_removed_with_their_bodies() {
        for colour in [true, false] {
            assert_eq!(sanitize("a\u{9b}2Ab\u{9b}31mc", colour), "abc");
            assert_eq!(sanitize("a\u{9d}52;c;aGVsbG8=\u{9c}b", colour), "ab");
            assert_eq!(sanitize("a\u{90}q\u{9c}b\u{85}c\u{8d}d", colour), "abcd");
        }
    }

    #[test]
    fn an_unterminated_string_sequence_drops_the_rest() {
        for colour in [true, false] {
            assert_eq!(sanitize("a\x1b]52;c;aGVsbG8=\nsecret\n", colour), "a");
            assert_eq!(sanitize("a\x1bPq secret", colour), "a");
        }
    }

    #[test]
    fn record_fields_cannot_break_or_escape_the_header_and_footer() {
        let run = RunRecord {
            label: Some("pr\x1b]52;c;aGVsbG8=\x07:1".to_string()),
            agent: Some("\x1b[31mreviewer\x1b[0m\nnext".to_string()),
            model: Some("m\x1b[2A\tx\u{9b}2A".to_string()),
            ..finished(RunStatus::Success, Some(0))
        };
        let now = Utc::now();

        let plain = header(&run, &now, false);
        assert!(!plain.contains(['\x1b', '\n', '\u{9b}']), "{plain:?}");
        assert!(plain.contains("pr:1 · reviewer next · m x"), "{plain:?}"); // debris-exempt
        assert_eq!(
            header(&run, &now, true),
            Style::new().dimmed().paint(plain).to_string()
        );

        let group = RunRecord {
            group: "g\x1b]0;t\x07\nh".to_string(),
            ..run
        };
        assert_eq!(
            footer(&group, false).as_deref(),
            Some("── run 52 ended: success after 7m25s ──") // debris-exempt
        );
        assert!(header(&group, &now, false).contains("run 52 · g h ·")); // debris-exempt
    }

    #[test]
    fn write_log_ends_a_finished_run_with_the_footer() {
        let dir = TempDir::new("runs-log-write");
        let run = RunRecord {
            log_path: dir.path.join("52.log"),
            ..finished(RunStatus::Success, Some(0))
        };
        fs::write(&run.log_path, "one\n\x1b[32mtwo\x1b[0m\nthree").unwrap();
        let mut out = Vec::new();

        write_log(&run, Some(2), false, &mut out).unwrap();

        let out = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = out.lines().collect();
        assert_eq!(lines[0], header(&run, &Local::now(), false));
        assert_eq!(
            lines[1..],
            ["two", "three", "── run 52 ended: success after 7m25s ──"] // debris-exempt
        );
    }

    #[tokio::test]
    async fn follow_writes_appended_lines_until_the_run_finishes() {
        let dir = TempDir::new("runs-log-follow");
        let log_path = dir.path.join("52.log");
        let running = RunRecord {
            log_path: log_path.clone(),
            ..record(52, "reviews", RunStatus::Running)
        };
        let calls = Cell::new(0);
        let mut out = Vec::new();

        follow(
            &log_path,
            async || {
                calls.set(calls.get() + 1);
                match calls.get() {
                    1 => Ok(running.clone()),
                    2 => {
                        fs::write(&log_path, "one\n\x1b[31mtw").unwrap();
                        Ok(running.clone())
                    }
                    _ => {
                        fs::write(&log_path, "one\n\x1b[31mtwo\x1b[0m\nthree").unwrap();
                        Ok(finished(RunStatus::Success, Some(0)))
                    }
                }
            },
            std::future::pending(),
            false,
            &mut out,
        )
        .await
        .unwrap();

        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out.lines().skip(1).collect::<Vec<_>>(),
            [
                "one",
                "two",
                "three",
                "── run 52 ended: success after 7m25s ──" // debris-exempt
            ]
        );
        assert_eq!(calls.get(), 3);
    }

    #[tokio::test]
    async fn follow_stops_on_abort_and_never_touches_the_log() {
        let dir = TempDir::new("runs-log-abort");
        let log_path = dir.path.join("52.log");
        fs::write(&log_path, "one\n").unwrap();
        let running = RunRecord {
            log_path: log_path.clone(),
            ..record(52, "reviews", RunStatus::Running)
        };
        let mut out = Vec::new();

        follow(
            &log_path,
            async || Ok(running.clone()),
            tokio::time::sleep(POLL_INTERVAL * 3),
            false,
            &mut out,
        )
        .await
        .unwrap();

        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().skip(1).collect::<Vec<_>>(), ["one"]);
        assert_eq!(fs::read_to_string(&log_path).unwrap(), "one\n");
    }
}
