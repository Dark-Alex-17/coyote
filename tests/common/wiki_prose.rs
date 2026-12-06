//! The prose of a markdown page: what is left once fenced code blocks and
//! inline code spans are set aside. The doc suites that hold wiki prose to
//! plain ASCII all read it through here, so they agree on what counts as
//! code.

/// An open fenced code block: its fence char, run length, blockquote depth
/// and the 1-based line that opened it.
#[derive(Clone, Copy)]
struct Fence {
    marker: char,
    run: usize,
    depth: usize,
    line: usize,
}

/// The blockquote depth of `line` and the text after its markers: any number
/// of `>`, each optionally followed by one space, with whitespace allowed
/// before each.
fn quote_prefix(line: &str) -> (usize, &str) {
    let mut depth = 0;
    let mut rest = line;
    while let Some(after) = rest.trim_start().strip_prefix('>') {
        depth += 1;
        rest = after.strip_prefix(' ').unwrap_or(after);
    }
    (depth, rest)
}

/// The fence that `line` opens, if any: after the blockquote markers, a run
/// of 3 or more backticks or tildes, optionally followed by an info string
/// that for a backtick fence holds no backtick. Indentation is not bounded,
/// so fences nested in lists are recognised.
fn fence_opener(line: &str, line_number: usize) -> Option<Fence> {
    let (depth, rest) = quote_prefix(line);
    let trimmed = rest.trim_start();
    let fence = trimmed.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let run = trimmed.chars().take_while(|c| *c == fence).count();
    let info = &trimmed[run * fence.len_utf8()..];
    (run >= 3 && !(fence == '`' && info.contains('`'))).then_some(Fence {
        marker: fence,
        run,
        depth,
        line: line_number,
    })
}

/// Whether `line` closes `fence`: after blockquote markers of the same depth,
/// whitespace and at least that many of the same char, nothing else.
fn closes_fence(line: &str, fence: Fence) -> bool {
    let (depth, rest) = quote_prefix(line);
    let trimmed = rest.trim();
    depth == fence.depth
        && trimmed.chars().all(|c| c == fence.marker)
        && trimmed.chars().count() >= fence.run
}

/// Every line of `text`, with the lines of fenced code blocks, fences
/// included, as `None`. The second value is the 1-based opener line of a
/// fence still open at the end, whose remaining lines are all `None`.
pub fn prose_lines(text: &str) -> (Vec<Option<&str>>, Option<usize>) {
    let mut fence: Option<Fence> = None;
    let mut lines = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if let Some(open) = fence {
            if closes_fence(line, open) {
                fence = None;
            }
            lines.push(None);
        } else if let Some(opener) = fence_opener(line, i + 1) {
            fence = Some(opener);
            lines.push(None);
        } else {
            lines.push(Some(line));
        }
    }
    (lines, fence.map(|open| open.line))
}

/// The chars of `line` outside inline code spans, each with its 0-based char
/// column. A run of n backticks closes at the next run of exactly n
/// backticks on the same line; a run with no such close is literal text.
pub fn prose_chars(line: &str) -> Vec<(usize, char)> {
    let chars: Vec<char> = line.chars().collect();
    let run_at = |start: usize| chars[start..].iter().take_while(|c| **c == '`').count();
    let mut prose = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] != '`' {
            prose.push((i, chars[i]));
            i += 1;
            continue;
        }
        let open = run_at(i);
        let mut j = i + open;
        let mut close = None;
        while j < chars.len() {
            if chars[j] == '`' {
                let run = run_at(j);
                if run == open {
                    close = Some(j + run);
                    break;
                }
                j += run;
            } else {
                j += 1;
            }
        }
        match close {
            Some(end) => i = end,
            None => {
                prose.extend((i..i + open).map(|column| (column, '`')));
                i += open;
            }
        }
    }
    prose
}

/// The 0-based char column and value of the first non-ASCII char of `line`
/// outside inline code spans.
fn first_prose_non_ascii(line: &str) -> Option<(usize, char)> {
    prose_chars(line).into_iter().find(|(_, c)| !c.is_ascii())
}

/// One `<label>:<line>:<col> U+XXXX` hit for the first non-ASCII prose
/// character of each line in `bytes`, skipping fenced code blocks and inline
/// code spans. A fence still open at the end fails closed with a hit at its
/// opener line, since the lines after it were not scanned. Invalid UTF-8
/// surfaces as U+FFFD.
pub fn prose_non_ascii_hits(label: &str, bytes: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(bytes);
    let (lines, unclosed) = prose_lines(&text);
    let mut hits: Vec<String> = lines
        .iter()
        .enumerate()
        .filter_map(|(i, line)| {
            let (col, c) = first_prose_non_ascii((*line)?)?;
            Some(format!("{label}:{}:{} U+{:04X}", i + 1, col + 1, c as u32))
        })
        .collect();
    if let Some(line) = unclosed {
        hits.push(format!(
            "{label}:{line}: unclosed fence opened here; the rest of the page was not scanned"
        ));
    }
    hits
}
