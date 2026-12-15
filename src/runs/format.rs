//! How the runs flags print: aligned text tables and their `--json` forms.

use super::engine::{GroupState, GroupSummary};
use nu_ansi_term::{Color, Style};
use serde::Serialize;
use unicode_width::UnicodeWidthStr;

const GROUP_HEADER: [&str; 6] = [
    "GROUP", "STATUS", "PARALLEL", "RUNNING", "QUEUED", "FINISHED",
];
const STATUS_COLUMN: usize = 1;
const COLUMN_GAP: &str = "  ";

/// The groups as a table: left-aligned columns, each as wide as its widest
/// cell, two spaces apart. With `colour`, the header is dim and the status
/// coloured.
pub(crate) fn groups_table(groups: &[GroupSummary], colour: bool) -> String {
    let rows: Vec<[String; 6]> = groups
        .iter()
        .map(|group| {
            [
                group.name.clone(),
                group.status.as_str().to_string(),
                group.parallel.to_string(),
                group.running.to_string(),
                group.queued.to_string(),
                group.finished.to_string(),
            ]
        })
        .collect();
    let mut widths = GROUP_HEADER.map(UnicodeWidthStr::width);
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.width());
        }
    }
    let header_style = colour.then(|| Style::new().dimmed());
    let mut lines = vec![table_line(&GROUP_HEADER, &widths, |_| header_style)];
    for (row, group) in rows.iter().zip(groups) {
        let status_style = colour.then(|| status_style(group.status));
        lines.push(table_line(row, &widths, |column| {
            status_style.filter(|_| column == STATUS_COLUMN)
        }));
    }
    lines.join("\n")
}

fn status_style(status: GroupState) -> Style {
    match status {
        GroupState::Running => Color::Green.normal(),
        GroupState::Paused => Color::Yellow.normal(),
    }
}

/// One line of the table, without trailing spaces.
fn table_line(
    cells: &[impl AsRef<str>],
    widths: &[usize],
    style: impl Fn(usize) -> Option<Style>,
) -> String {
    let last = cells.len() - 1;
    let mut line = String::new();
    for (column, (cell, width)) in cells.iter().zip(widths).enumerate() {
        let cell = cell.as_ref();
        match style(column) {
            Some(style) => line.push_str(&style.paint(cell).to_string()),
            None => line.push_str(cell),
        }
        if column < last {
            line.push_str(&" ".repeat(width - cell.width()));
            line.push_str(COLUMN_GAP);
        }
    }
    line
}

#[derive(Serialize)]
struct GroupsJson<'a> {
    groups: Vec<GroupJson<'a>>,
}

#[derive(Serialize)]
struct GroupJson<'a> {
    name: &'a str,
    status: &'static str,
    parallel: usize,
    running: usize,
    queued: usize,
    finished: usize,
}

/// `{"groups": [{"name", "status", "parallel", "running", "queued",
/// "finished"}]}` on one line.
pub(crate) fn groups_json(groups: &[GroupSummary]) -> String {
    let report = GroupsJson {
        groups: groups
            .iter()
            .map(|group| GroupJson {
                name: &group.name,
                status: group.status.as_str(),
                parallel: group.parallel,
                running: group.running,
                queued: group.queued,
                finished: group.finished,
            })
            .collect(),
    };
    serde_json::to_string(&report).expect("the groups report serialises")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn group(name: &str, status: GroupState, counts: [usize; 4]) -> GroupSummary {
        GroupSummary {
            name: name.to_string(),
            status,
            parallel: counts[0],
            running: counts[1],
            queued: counts[2],
            finished: counts[3],
        }
    }

    fn sample() -> Vec<GroupSummary> {
        vec![
            group("default", GroupState::Paused, [1, 0, 1, 0]),
            group("triage", GroupState::Running, [5, 1, 0, 4]),
            group("reviews", GroupState::Running, [3, 2, 1, 136]),
        ]
    }

    #[test]
    fn the_table_pads_each_column_to_its_widest_cell() {
        assert_eq!(
            groups_table(&sample(), false),
            "\
GROUP    STATUS   PARALLEL  RUNNING  QUEUED  FINISHED
default  paused   1         0        1       0
triage   running  5         1        0       4
reviews  running  3         2        1       136"
        );
    }

    #[test]
    fn a_long_group_name_widens_its_column() {
        let groups = [group("nightly-builds", GroupState::Running, [2, 0, 0, 0])];

        assert_eq!(
            groups_table(&groups, false),
            "\
GROUP           STATUS   PARALLEL  RUNNING  QUEUED  FINISHED
nightly-builds  running  2         0        0       0"
        );
    }

    #[test]
    fn colour_dims_the_header_and_colours_only_the_status() {
        let table = groups_table(&sample()[..2], true);
        let lines: Vec<&str> = table.lines().collect();

        let dim = Style::new().dimmed();
        assert!(
            lines[0].starts_with(&dim.paint("GROUP").to_string()),
            "{table}"
        );
        assert!(
            lines[0].ends_with(&dim.paint("FINISHED").to_string()),
            "{table}"
        );
        let paused = Color::Yellow.normal().paint("paused").to_string();
        assert_eq!(
            lines[1],
            format!("default  {paused}   1         0        1       0")
        );
        let running = Color::Green.normal().paint("running").to_string();
        assert_eq!(
            lines[2],
            format!("triage   {running}  5         1        0       4")
        );
    }

    #[test]
    fn the_json_lists_each_group_with_its_counts_in_order() {
        let report = groups_json(&sample()[..1]);

        assert_eq!(
            report,
            r#"{"groups":[{"name":"default","status":"paused","parallel":1,"running":0,"queued":1,"finished":0}]}"#
        );
        let parsed: serde_json::Value = serde_json::from_str(&report).unwrap();
        assert_eq!(
            parsed,
            json!({"groups": [{"name": "default", "status": "paused", "parallel": 1, "running": 0, "queued": 1, "finished": 0}]})
        );
    }

    #[test]
    fn no_groups_is_an_empty_list() {
        assert_eq!(groups_json(&[]), r#"{"groups":[]}"#);
    }
}
