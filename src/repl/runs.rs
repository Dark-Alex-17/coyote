//! The `.runs` commands. Each verb is spelled as the run flags of the
//! command line, parsed by clap and performed by the shared runs actions,
//! so it prints exactly what its flag prints.

use crate::cli::Cli;
use crate::repl::mesh::{err_path_text, err_text, out_path_text, out_text};
use crate::runs::actions::{self, ActionReport, OutcomeKind, RunsAction};
use crate::runs::paths::RunsPaths;
use crate::runs::submit::SubmitRequest;
use crate::utils::NO_COLOR;
use anyhow::{Context, Result, anyhow};
use clap::Parser;
use is_terminal::IsTerminal;
use tokio::runtime::Handle;

/// The last line of every `.runs` command's output in the TUI.
const TUI_HINT: &str = "Alt+R opens the runs screen.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    Help,
    Show,
    Log,
    Follow,
    Wait,
    Start,
    Pause,
    Kill,
    Rerun,
    Remove,
    Stash,
    Enqueue,
    Clean,
    Groups,
    GroupAdd,
    GroupRemove,
    GroupParallel,
    Submit,
}

/// One `.runs` command: the words naming it after `.runs`, the arguments
/// its usage line shows, and the run flag its arguments follow on the
/// command line.
pub(crate) struct VerbRow {
    pub(crate) verb: Verb,
    pub(crate) words: &'static str,
    pub(crate) args: &'static str,
    pub(crate) summary: &'static str,
    flag: &'static str,
}

/// In `.runs help` order. Dispatch, the help, each verb's `--help` and
/// every usage line read this table.
pub(crate) const VERBS: &[VerbRow] = &[
    VerbRow {
        verb: Verb::Help,
        words: "help",
        args: "",
        summary: "List the runs commands",
        flag: "",
    },
    VerbRow {
        verb: Verb::Show,
        words: "show",
        args: "<id>",
        summary: "Show everything about one run",
        flag: "--run-show",
    },
    VerbRow {
        verb: Verb::Log,
        words: "log",
        args: "<id> [--run-lines N]",
        summary: "Print a run's log, or only its last N lines",
        flag: "--run-log",
    },
    VerbRow {
        verb: Verb::Follow,
        words: "follow",
        args: "<id>",
        summary: "Stream a run's log until it ends; Ctrl+C detaches and never kills",
        flag: "--run-follow",
    },
    VerbRow {
        verb: Verb::Wait,
        words: "wait",
        args: "[ids] [--run-group NAME]",
        summary: "Wait until these runs, or the whole group, finish",
        flag: "--run-wait",
    },
    VerbRow {
        verb: Verb::Start,
        words: "start",
        args: "<ids> [--run-group NAME]",
        summary: "Resume paused runs and start queued ones; with --run-group, resume the group",
        flag: "--run-start",
    },
    VerbRow {
        verb: Verb::Pause,
        words: "pause",
        args: "<ids> [--run-group NAME]",
        summary: "Freeze runs; with --run-group, stop the group starting new runs",
        flag: "--run-pause",
    },
    VerbRow {
        verb: Verb::Kill,
        words: "kill",
        args: "<ids> [--run-group NAME]",
        summary: "Stop runs, or every run of the group",
        flag: "--run-kill",
    },
    VerbRow {
        verb: Verb::Rerun,
        words: "rerun",
        args: "<ids>",
        summary: "Queue a fresh copy of each run",
        flag: "--run-rerun",
    },
    VerbRow {
        verb: Verb::Remove,
        words: "remove",
        args: "<ids>",
        summary: "Delete runs that are not running, with their logs",
        flag: "--run-remove",
    },
    VerbRow {
        verb: Verb::Stash,
        words: "stash",
        args: "<ids>",
        summary: "Hold queued runs",
        flag: "--run-stash",
    },
    VerbRow {
        verb: Verb::Enqueue,
        words: "enqueue",
        args: "<ids>",
        summary: "Release held or delayed runs",
        flag: "--run-enqueue",
    },
    VerbRow {
        verb: Verb::Clean,
        words: "clean",
        args: "[--run-group NAME]",
        summary: "Remove finished runs, of one group only when given",
        flag: "--run-clean",
    },
    VerbRow {
        verb: Verb::Groups,
        words: "groups",
        args: "",
        summary: "List the run groups with their limits and run counts",
        flag: "--list-run-groups",
    },
    VerbRow {
        verb: Verb::GroupAdd,
        words: "group add",
        args: "NAME [--run-parallel N]",
        summary: "Create a run group; its parallel limit is 1 unless given",
        flag: "--run-group-add",
    },
    VerbRow {
        verb: Verb::GroupRemove,
        words: "group remove",
        args: "NAME",
        summary: "Delete an empty run group",
        flag: "--run-group-remove",
    },
    VerbRow {
        verb: Verb::GroupParallel,
        words: "group parallel",
        args: "NAME N",
        summary: "Set how many runs of a group start at once",
        flag: "--run-group",
    },
    VerbRow {
        verb: Verb::Submit,
        words: "submit",
        args: "<the flags and prompt coyote takes>",
        summary: "Queue a run, read as the command line `coyote --run` takes",
        flag: "--run",
    },
];

impl Verb {
    fn row(self) -> &'static VerbRow {
        VERBS
            .iter()
            .find(|row| row.verb == self)
            .expect("every verb has a row")
    }
}

/// The `.runs` command line that does `verb` on `target`, the arguments
/// after the verb's words. Every `.runs` string shown elsewhere is spelled
/// here, so it reads back through `.runs` as typed.
pub(crate) fn command_line(verb: Verb, target: &str) -> String {
    let line = format!(".runs {} {target}", verb.row().words);
    line.trim_end().to_string()
}

fn usage_line(row: &VerbRow) -> String {
    format!("Usage: {}", command_line(row.verb, row.args))
}

/// `Usage: .runs <help|show|...>`, each first word once.
fn commands_usage() -> String {
    let mut first_words: Vec<&str> = Vec::new();
    for row in VERBS {
        let first = row.words.split(' ').next().unwrap_or(row.words);
        if !first_words.contains(&first) {
            first_words.push(first);
        }
    }
    format!("Usage: .runs <{}> [args]", first_words.join("|"))
}

fn help_text() -> String {
    let rows: Vec<(String, &str)> = VERBS
        .iter()
        .map(|row| (command_line(row.verb, row.args), row.summary))
        .collect();
    let width = rows.iter().map(|(usage, _)| usage.len()).max().unwrap_or(0);
    let mut text =
        "Runs commands; `--help` after a command shows its usage. Typed commands act at once."
            .to_string();
    for (usage, summary) in rows {
        text.push_str(&format!("\n  {usage:width$}  {summary}"));
    }
    text
}

fn verb_help(row: &VerbRow) -> String {
    format!("{}\n  {}", usage_line(row), row.summary)
}

/// What a `.runs` line asks for.
enum Parsed {
    Help,
    VerbHelp(&'static VerbRow),
    Unknown(String),
    /// Arguments the verb does not take; its usage line says what it does.
    Usage(&'static VerbRow),
    Failed(anyhow::Error),
    Action(RunsAction),
}

fn parse(args: &str) -> Parsed {
    let tokens = match shell_words::split(args) {
        Ok(tokens) => tokens,
        Err(err) => return Parsed::Failed(anyhow!(err)),
    };
    if tokens.is_empty() || tokens == ["--help"] {
        return Parsed::Help;
    }
    let Some((row, rest)) = find_row(&tokens) else {
        return Parsed::Unknown(typed_command(&tokens));
    };
    if rest == ["--help"] {
        return Parsed::VerbHelp(row);
    }
    match row.verb {
        Verb::Help if rest.is_empty() => Parsed::Help,
        Verb::Help => Parsed::Usage(row),
        Verb::Submit => match SubmitRequest::from_args(rest) {
            Ok(request) => Parsed::Action(RunsAction::Submit(Box::new(request))),
            Err(err) if err.is::<clap::Error>() => Parsed::Usage(row),
            Err(err) => Parsed::Failed(err),
        },
        _ => match flags_action(cli_args(row, rest)) {
            Ok(Some(action)) => Parsed::Action(action),
            Ok(None) => Parsed::Usage(row),
            Err(err) if err.is::<clap::Error>() => Parsed::Usage(row),
            Err(err) => Parsed::Failed(err),
        },
    }
}

fn find_row(tokens: &[String]) -> Option<(&'static VerbRow, &[String])> {
    VERBS.iter().find_map(|row| {
        let words: Vec<&str> = row.words.split(' ').collect();
        let named = tokens.len() >= words.len()
            && words.iter().zip(tokens).all(|(word, token)| word == token);
        named.then(|| (row, &tokens[words.len()..]))
    })
}

/// The words of an unknown command: the first, and the second after a word
/// that only starts commands, such as `group`.
fn typed_command(tokens: &[String]) -> String {
    let first = tokens[0].as_str();
    let starts_longer = VERBS.iter().any(|row| {
        row.words
            .split_once(' ')
            .is_some_and(|(head, _)| head == first)
    });
    match tokens.get(1) {
        Some(second) if starts_longer => format!("{first} {second}"),
        _ => first.to_string(),
    }
}

/// The command line `coyote` would be given for `row` with `rest` typed
/// after it.
fn cli_args(row: &VerbRow, rest: &[String]) -> Vec<String> {
    let mut args = vec!["coyote".to_string(), row.flag.to_string()];
    match (row.verb, rest.split_first()) {
        (Verb::GroupParallel, Some((name, parallel))) => {
            args.push(name.clone());
            args.push("--run-parallel".to_string());
            args.extend_from_slice(parallel);
        }
        _ => args.extend_from_slice(rest),
    }
    args
}

/// The runs action the run flags in `args` ask for. Words left over for a
/// prompt are not run flags, so they ask for none.
fn flags_action(args: Vec<String>) -> Result<Option<RunsAction>> {
    let cli = Cli::try_parse_from(args)?;
    if !cli.prompt_args().is_empty() {
        return Ok(None);
    }
    RunsAction::from_cli(&cli)
}

/// Runs `.runs <args>`, acting at once: a typed command asks no question.
pub(crate) async fn run(args: Option<&str>) {
    run_with(
        &RunsPaths::resolve(),
        crate::tui::active(),
        args.unwrap_or_default(),
    )
    .await;
}

async fn run_with(paths: &RunsPaths, tui: bool, args: &str) {
    match parse(args) {
        Parsed::Help => out_text(&help_text()),
        Parsed::VerbHelp(row) => out_text(&verb_help(row)),
        Parsed::Unknown(typed) => {
            err_text(&format!("error: unknown .runs command '{typed}'"));
            err_text(&commands_usage());
        }
        Parsed::Usage(row) => err_text(&usage_line(row)),
        Parsed::Failed(err) => err_path_text(&format!("error: {err:#}")),
        Parsed::Action(action) => perform(paths, tui, action).await,
    }
    if tui {
        out_text(TUI_HINT);
    }
}

async fn perform(paths: &RunsPaths, tui: bool, action: RunsAction) {
    // The TUI's transcript is no place to stream into; the runs screen
    // follows a run there.
    let action = match action {
        RunsAction::Follow(id) if tui => RunsAction::Log { id, lines: None },
        action => action,
    };
    match perform_on_blocking_thread(paths, action).await {
        Ok(report) => {
            for line in report_lines(&report) {
                match line {
                    Line::Out(text) => out_path_text(&text),
                    Line::Err(text) => err_path_text(&text),
                }
            }
        }
        Err(err) => err_path_text(&format!("error: {err:#}")),
    }
}

/// `actions::perform` on the blocking pool under a nested `block_on`, as
/// the TUI's runs feed does: the compiler cannot prove its future `Send`,
/// and the TUI drives REPL commands on a task that must be.
async fn perform_on_blocking_thread(paths: &RunsPaths, action: RunsAction) -> Result<ActionReport> {
    let paths = paths.clone();
    let handle = Handle::current();
    tokio::task::spawn_blocking(move || handle.block_on(actions::perform(&paths, action))).await?
}

enum Line {
    Out(String),
    Err(String),
}

/// The report as `coyote` prints it for the same flags, line for line.
fn report_lines(report: &ActionReport) -> Vec<Line> {
    let mut lines: Vec<Line> = report
        .outcomes
        .iter()
        .map(|outcome| match outcome.kind {
            OutcomeKind::Ok => Line::Out(outcome.message.clone()),
            OutcomeKind::Refused | OutcomeKind::NotFound => {
                Line::Err(format!("error: {}", outcome.message))
            }
        })
        .collect();
    let width = std::io::stdout()
        .is_terminal()
        .then(crossterm::terminal::size)
        .and_then(Result::ok)
        .map(|(columns, _)| usize::from(columns));
    lines.extend(report.text(!*NO_COLOR, width).map(Line::Out));
    lines
}

/// What `.list runs [GROUP]` prints: `--list-runs [--run-group GROUP]`.
pub(crate) async fn list_output(group: Option<&str>) -> Result<String> {
    list_text(&RunsPaths::resolve(), group).await
}

pub(super) async fn list_text(paths: &RunsPaths, group: Option<&str>) -> Result<String> {
    let mut args = vec!["coyote".to_string(), "--list-runs".to_string()];
    if let Some(group) = group {
        args.extend(["--run-group".to_string(), group.to_string()]);
    }
    let action = flags_action(args)?.context("--list-runs asked for no runs action")?;
    let report = perform_on_blocking_thread(paths, action).await?;
    let mut text = String::new();
    for line in report_lines(&report) {
        let (Line::Out(line) | Line::Err(line)) = line;
        text.push_str(&line);
        text.push('\n');
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::mesh::test_support::TempDir;
    use crate::repl::mesh::capture::{self, Stream};
    use crate::runs::engine::test_daemon::TestDaemon;
    use crate::runs::model::RunId;
    use serial_test::serial;
    #[cfg(unix)]
    use std::io::Write;
    #[cfg(unix)]
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::path::Path;
    use std::time::Duration;

    fn no_daemon() -> RunsPaths {
        RunsPaths::under(Path::new("/nonexistent-coyote-runs-test"))
    }

    fn action(args: &str) -> RunsAction {
        match parse(args) {
            Parsed::Action(action) => action,
            _ => panic!("`.runs {args}` asks for no action"),
        }
    }

    fn usage_of(args: &str) -> Verb {
        match parse(args) {
            Parsed::Usage(row) => row.verb,
            _ => panic!("`.runs {args}` is not a usage error"),
        }
    }

    fn ids(ids: &[u64]) -> Vec<RunId> {
        ids.iter().copied().map(RunId).collect()
    }

    /// What `.runs <args>` printed.
    async fn printed(paths: &RunsPaths, tui: bool, args: &str) -> Vec<(Stream, String)> {
        let _capture = capture::install();
        run_with(paths, tui, args).await;
        capture::lines()
    }

    /// Where run `id` logs, as `.runs show` reports it.
    async fn run_log_path(paths: &RunsPaths, id: RunId) -> std::path::PathBuf {
        let report = actions::perform(paths, RunsAction::Show(id)).await.unwrap();
        let record: serde_json::Value =
            serde_json::from_str(&report.json().expect("show reports the run")).unwrap();
        record["log_path"]
            .as_str()
            .expect("the run record names its log")
            .into()
    }

    /// Puts fd 1 back when dropped, even when the test panics.
    #[cfg(unix)]
    struct RestoreStdout(OwnedFd);

    #[cfg(unix)]
    impl Drop for RestoreStdout {
        fn drop(&mut self) {
            std::io::stdout().flush().unwrap();
            // SAFETY: both descriptors are open; dup2 takes no pointers.
            assert_ne!(
                unsafe { libc::dup2(self.0.as_raw_fd(), libc::STDOUT_FILENO) },
                -1
            );
        }
    }

    /// What `.runs <args>` wrote to fd 1 and what it printed. The log
    /// action writes through `io::stdout()` on a blocking-pool thread, so
    /// `testing::capture_stdout`, which holds that lock, would deadlock it.
    #[cfg(unix)]
    async fn stdout_and_printed(
        paths: &RunsPaths,
        tui: bool,
        args: &str,
    ) -> (String, Vec<(Stream, String)>) {
        let dir = TempDir::new("repl-runs-stdout");
        let path = dir.path.join("stdout");
        let file = std::fs::File::create(&path).unwrap();
        std::io::stdout().flush().unwrap();
        // SAFETY: dup takes no pointers; the result is checked.
        let saved = unsafe { libc::dup(libc::STDOUT_FILENO) };
        assert_ne!(saved, -1);
        // SAFETY: `saved` was just created by dup and nothing else owns it.
        let restore = RestoreStdout(unsafe { OwnedFd::from_raw_fd(saved) });
        // SAFETY: both descriptors are open; dup2 takes no pointers.
        assert_ne!(
            unsafe { libc::dup2(file.as_raw_fd(), libc::STDOUT_FILENO) },
            -1
        );
        let lines = printed(paths, tui, args).await;
        drop(restore);
        (std::fs::read_to_string(&path).unwrap(), lines)
    }

    /// The header and the two log lines out of a capture of the whole
    /// process's fd 1, which also holds libtest's and other tests' output.
    #[cfg(unix)]
    fn log_block(capture: &str) -> Vec<&str> {
        let lines: Vec<&str> = capture.lines().collect();
        let at = lines
            .iter()
            .position(|line| *line == "first log line")
            .unwrap_or_else(|| panic!("no log line in {capture:?}"));
        assert!(at > 0 && at + 1 < lines.len(), "{capture:?}");
        lines[at - 1..=at + 1].to_vec()
    }

    /// What `coyote <flags>` prints for the report of the same action.
    async fn cli_printed(paths: &RunsPaths, flags: &[&str]) -> Vec<(Stream, String)> {
        let mut args = vec!["coyote".to_string()];
        args.extend(flags.iter().map(ToString::to_string));
        let action = flags_action(args).unwrap().unwrap();
        let report = actions::perform(paths, action).await.unwrap();
        report_lines(&report)
            .into_iter()
            .map(|line| match line {
                Line::Out(text) => (Stream::Out, text),
                Line::Err(text) => (Stream::Err, text),
            })
            .collect()
    }

    fn out(text: &str) -> (Stream, String) {
        (Stream::Out, text.to_string())
    }

    fn err(text: &str) -> (Stream, String) {
        (Stream::Err, text.to_string())
    }

    #[test]
    fn each_verb_reads_as_its_run_flags() {
        assert!(matches!(action("show 5"), RunsAction::Show(RunId(5))));
        assert!(matches!(
            action("log 5 --run-lines 10"),
            RunsAction::Log {
                id: RunId(5),
                lines: Some(10)
            }
        ));
        assert!(matches!(action("follow 5"), RunsAction::Follow(RunId(5))));
        assert!(matches!(
            action("wait 1,2"),
            RunsAction::Wait { ids: waited, group: None } if waited == ids(&[1, 2])
        ));
        assert!(matches!(
            action("start 3 4"),
            RunsAction::Start { ids: started, group: None } if started == ids(&[3, 4])
        ));
        assert!(matches!(
            action("pause --run-group reviews"),
            RunsAction::Pause { ids: paused, group: Some(group) } if paused.is_empty() && group == "reviews"
        ));
        assert!(matches!(
            action("kill 7"),
            RunsAction::Kill { ids: killed, group: None } if killed == ids(&[7])
        ));
        assert!(matches!(action("rerun 1 2"), RunsAction::Rerun(rerun) if rerun == ids(&[1, 2])));
        assert!(matches!(action("remove 1"), RunsAction::Remove(removed) if removed == ids(&[1])));
        assert!(matches!(action("stash 1"), RunsAction::Stash(stashed) if stashed == ids(&[1])));
        assert!(matches!(action("enqueue 1"), RunsAction::Enqueue(queued) if queued == ids(&[1])));
        assert!(matches!(action("clean"), RunsAction::Clean { group: None }));
        assert!(matches!(
            action("clean --run-group reviews"),
            RunsAction::Clean { group: Some(group) } if group == "reviews"
        ));
        assert!(matches!(action("groups"), RunsAction::Groups));
        assert!(matches!(
            action("group add reviews"),
            RunsAction::GroupAdd { name, parallel: 1 } if name == "reviews"
        ));
        assert!(matches!(
            action("group add reviews --run-parallel 3"),
            RunsAction::GroupAdd { name, parallel: 3 } if name == "reviews"
        ));
        assert!(matches!(
            action("group remove reviews"),
            RunsAction::GroupRemove(name) if name == "reviews"
        ));
        assert!(matches!(
            action("group parallel \"code reviews\" 4"),
            RunsAction::Parallel { group, parallel: 4 } if group == "code reviews"
        ));
    }

    #[test]
    fn arguments_a_verb_does_not_take_give_its_usage() {
        assert_eq!(usage_of("show"), Verb::Show);
        assert_eq!(usage_of("show abc"), Verb::Show);
        assert_eq!(usage_of("show 5 extra words"), Verb::Show);
        assert_eq!(usage_of("show 5 --run-group reviews"), Verb::Show);
        assert_eq!(usage_of("kill 3 --group reviews"), Verb::Kill);
        assert_eq!(usage_of("kill 3 --run-show 4"), Verb::Kill);
        assert_eq!(usage_of("group parallel reviews"), Verb::GroupParallel);
        assert_eq!(usage_of("group parallel"), Verb::GroupParallel);
        assert_eq!(usage_of("help me"), Verb::Help);
        assert_eq!(usage_of("submit --run-priority high hi"), Verb::Submit);
    }

    #[test]
    fn command_line_reads_back_through_runs() {
        for row in VERBS {
            let target = match row.verb {
                Verb::Help | Verb::Groups => "",
                Verb::Show | Verb::Follow => "5",
                Verb::Log => "5 --run-lines 20",
                Verb::Wait | Verb::Start | Verb::Pause | Verb::Kill => "--run-group reviews",
                Verb::Rerun | Verb::Remove | Verb::Stash | Verb::Enqueue => "5 6",
                Verb::Clean => "--run-group reviews",
                Verb::GroupAdd => "reviews --run-parallel 2",
                Verb::GroupRemove => "reviews",
                Verb::GroupParallel => "reviews 3",
                Verb::Submit => "--run-stashed hello",
            };
            let line = command_line(row.verb, target);
            let args = line
                .strip_prefix(".runs")
                .unwrap_or_else(|| panic!("{line} does not start with .runs"));
            match parse(args) {
                Parsed::Help => assert_eq!(row.verb, Verb::Help, "{line}"),
                Parsed::Action(_) => {}
                _ => panic!("{line} does not read back through .runs"),
            }
        }
        assert_eq!(
            command_line(Verb::GroupParallel, "reviews 3"),
            ".runs group parallel reviews 3"
        );
        assert_eq!(command_line(Verb::Groups, ""), ".runs groups");
    }

    #[test]
    fn usage_lines_name_the_group_flag_the_command_line_takes() {
        for row in VERBS {
            let usage = usage_line(row);
            assert!(!usage.contains("--group "), "{usage}");
            assert!(usage.starts_with("Usage: .runs "), "{usage}");
        }
        assert_eq!(
            usage_line(Verb::Kill.row()),
            "Usage: .runs kill <ids> [--run-group NAME]"
        );
    }

    #[test]
    fn submit_reads_its_tail_as_a_coyote_run_command_line_and_takes_nothing_from_the_session() {
        let Parsed::Action(RunsAction::Submit(request)) = parse(
            "submit --run-group reviews -a pr-reviewer --agent-variable pr https://example.com/pr/1 \"Review this pull request\"",
        ) else {
            panic!("the submit did not parse");
        };
        assert_eq!(request.group, "reviews");
        assert_eq!(request.agent.as_deref(), Some("pr-reviewer"));
        assert_eq!(request.prompt.as_deref(), Some("Review this pull request"));
        assert_eq!(request.cwd, std::env::current_dir().unwrap());

        let Parsed::Action(RunsAction::Submit(request)) = parse("submit hello") else {
            panic!("the submit did not parse");
        };
        assert_eq!(request.agent, None);
        assert_eq!(request.model, None);
        assert_eq!(request.group, "default");
        assert!(matches!(parse("submit"), Parsed::Failed(_)));
    }

    #[tokio::test]
    #[serial]
    async fn bare_runs_and_runs_help_print_every_verb_with_its_summary() {
        let paths = no_daemon();
        let bare = printed(&paths, false, "").await;
        assert_eq!(bare, [out(&help_text())]);
        assert_eq!(printed(&paths, false, "help").await, bare);
        assert_eq!(printed(&paths, false, "--help").await, bare);
        for row in VERBS {
            let usage = command_line(row.verb, row.args);
            assert!(help_text().contains(&usage), "{usage}");
            assert!(help_text().contains(row.summary), "{}", row.summary);
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_verbs_help_flag_prints_its_usage() {
        assert_eq!(
            printed(&no_daemon(), false, "kill --help").await,
            [out(
                "Usage: .runs kill <ids> [--run-group NAME]\n  Stop runs, or every run of the group"
            )]
        );
        assert_eq!(
            printed(&no_daemon(), false, "group add --help").await,
            [out(&verb_help(Verb::GroupAdd.row()))]
        );
    }

    #[tokio::test]
    #[serial]
    async fn an_unknown_verb_is_named_with_the_usage_line() {
        let usage = commands_usage();
        assert!(usage.starts_with("Usage: .runs <help|show|log|"), "{usage}");
        assert!(usage.contains("|groups|group|submit>"), "{usage}");
        assert_eq!(
            printed(&no_daemon(), false, "frobnicate 3").await,
            [
                err("error: unknown .runs command 'frobnicate'"),
                err(&usage)
            ]
        );
        assert_eq!(
            printed(&no_daemon(), false, "group rename a b").await,
            [
                err("error: unknown .runs command 'group rename'"),
                err(&usage)
            ]
        );
    }

    #[tokio::test]
    #[serial]
    async fn a_clap_error_becomes_the_verbs_usage_line() {
        assert_eq!(
            printed(&no_daemon(), false, "show abc").await,
            [err("Usage: .runs show <id>")]
        );
    }

    #[tokio::test]
    #[serial]
    async fn show_and_groups_print_what_their_flags_print() {
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "1")]).await;
        let paths = daemon.paths();

        let shown = printed(paths, false, "show 1").await;
        assert!(shown[0].1.starts_with("Run 1"), "{shown:?}");
        assert_eq!(shown, cli_printed(paths, &["--run-show", "1"]).await);

        assert_eq!(
            printed(paths, false, "groups").await,
            cli_printed(paths, &["--list-run-groups"]).await
        );

        let missing = printed(paths, false, "show 9").await;
        assert_eq!(missing, cli_printed(paths, &["--run-show", "9"]).await);
        assert_eq!(
            missing,
            [err(
                "error: no run 9 (run 1 exists; removed runs are gone for good)"
            )]
        );
    }

    #[tokio::test]
    #[serial]
    async fn in_the_tui_every_runs_output_ends_with_the_runs_screen_hint() {
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "1")]).await;
        let paths = daemon.paths();

        let shown = printed(paths, true, "show 1").await;
        assert_eq!(shown.last(), Some(&out(TUI_HINT)), "{shown:?}");
        assert_eq!(
            shown[..shown.len() - 1],
            printed(paths, false, "show 1").await
        );

        for args in [
            "",
            "help",
            "kill --help",
            "frobnicate",
            "show abc",
            "groups",
        ] {
            let lines = printed(paths, true, args).await;
            assert_eq!(lines.last(), Some(&out(TUI_HINT)), "{args}: {lines:?}");
        }
    }

    /// A stashed run never ends, so a follow that streamed would never
    /// return; in the TUI it prints the log so far and the hint instead.
    #[tokio::test]
    #[serial]
    async fn in_the_tui_follow_prints_the_log_so_far_instead_of_streaming() {
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "1")]).await;

        let lines = tokio::time::timeout(
            Duration::from_secs(30),
            printed(daemon.paths(), true, "follow 1"),
        )
        .await
        .expect("a follow in the TUI returns at once");

        assert_eq!(lines, [out(TUI_HINT)]);
    }

    #[cfg(unix)]
    #[tokio::test]
    #[serial]
    async fn in_the_tui_follow_prints_what_runs_log_prints() {
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "1")]).await;
        let paths = daemon.paths();
        let log_path = run_log_path(paths, RunId(1)).await;
        std::fs::create_dir_all(log_path.parent().unwrap()).unwrap();
        std::fs::write(&log_path, "first log line\nsecond log line\n").unwrap();

        let (logged, log_lines) = stdout_and_printed(paths, false, "log 1").await;
        let (followed, follow_lines) = tokio::time::timeout(
            Duration::from_secs(30),
            stdout_and_printed(paths, true, "follow 1"),
        )
        .await
        .expect("a follow in the TUI returns at once");

        let followed_block = log_block(&followed);
        assert!(followed_block[0].contains("run 1"), "{followed:?}");
        assert_eq!(followed_block[1..], ["first log line", "second log line"]);
        assert_eq!(followed_block, log_block(&logged));
        assert!(log_lines.is_empty(), "{log_lines:?}");
        assert_eq!(follow_lines, [out(TUI_HINT)]);
    }

    #[tokio::test]
    #[serial]
    async fn list_runs_prints_what_list_runs_prints() {
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "1")]).await;
        let paths = daemon.paths();

        let cli = cli_printed(paths, &["--list-runs"]).await;
        assert_eq!(cli.len(), 1, "{cli:?}");
        let expected = format!("{}\n", cli[0].1);
        assert!(expected.contains("default"), "{expected}");
        assert_eq!(list_text(paths, None).await.unwrap(), expected);
        assert_eq!(list_text(paths, Some("default")).await.unwrap(), expected);
        assert_eq!(
            list_text(paths, Some("reviews")).await.unwrap(),
            "error: no run group reviews (create it with --run-group-add reviews)\n"
        );
    }
}
