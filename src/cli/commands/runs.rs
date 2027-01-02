use super::HelpVerb;
use crate::cli::Cli;
use crate::cli::completer::{run_group_completer, run_id_completer, unfinished_run_id_completer};
use crate::worker_run::is_worker_flag;
use clap::error::ErrorKind;
use clap::{Args, Command, Subcommand, ValueHint};
use clap_complete::ArgValueCompleter;
use std::ffi::OsStr;
use std::fmt::Display;
use std::path::Path;

const SANDBOX_REFUSAL: &str = "a queued run cannot launch a sandbox; to queue the run inside one, \
     put --sandbox first: coyote --sandbox runs submit ... or coyote --sandbox --run ...";
const WORKER_RUN_REFUSAL: &str = "a queued run cannot carry --worker-run or the other --worker-* arguments; only coyote \
     itself starts a worker run";

#[derive(Args, Debug)]
#[command(
    arg_required_else_help = true,
    after_help = "Examples:\n  coyote runs submit --label x -- -a reviewer \"p\"\n  coyote runs list\n  coyote runs log 3 --follow\n  coyote runs kill 3 4"
)]
pub(in crate::cli) struct RunsCommand {
    #[command(subcommand)]
    verb: RunsVerb,
}

impl RunsCommand {
    pub(super) fn flat_args(&self) -> Vec<String> {
        self.verb.flat_args()
    }
}

/// Refuses a re-parsed invocation that asks for a sandbox. The sandbox
/// pre-scan in main stops at `--`, so it never sees these options inside a
/// queued invocation, and they would otherwise be stored with the run. The
/// usage line names the binary after `program`, as clap does.
pub(in crate::cli) fn refuse_queued_sandbox(cli: &Cli, program: &OsStr) -> Result<(), clap::Error> {
    if !(cli.sandbox || cli.sandbox_name.is_some() || cli.fresh) {
        return Ok(());
    }
    Err(submit_usage_error(program, SANDBOX_REFUSAL))
}

/// Refuses a queued invocation typed with a worker-run argument. Main claims those only
/// as the first argument, so behind `--run` or `runs submit` they land in the prompt.
/// The runs side queues a worker run from a request built in code, never through here.
pub(in crate::cli) fn refuse_queued_worker_run(
    cli: &Cli,
    program: &OsStr,
) -> Result<(), clap::Error> {
    let typed = cli
        .prompt_args()
        .iter()
        .any(|arg| is_worker_flag(OsStr::new(arg)));
    if !(cli.run && typed) {
        return Ok(());
    }
    Err(submit_usage_error(program, WORKER_RUN_REFUSAL))
}

fn submit_usage_error(program: &OsStr, message: &str) -> clap::Error {
    let bin = Path::new(program)
        .file_name()
        .and_then(OsStr::to_str)
        .unwrap_or("coyote");
    let mut submit =
        SubmitArgs::augment_args(Command::new("submit").bin_name(format!("{bin} runs submit")));
    submit.error(ErrorKind::ArgumentConflict, message)
}

#[derive(Subcommand, Debug)]
enum RunsVerb {
    /// Queue a coyote invocation as a run instead of executing it
    #[command(
        after_help = "Example:\n  coyote runs submit --label x -- -a reviewer \"p\"\n\nThe `--` before the invocation may be left out."
    )]
    Submit(SubmitArgs),
    /// List the runs by group
    #[command(after_help = "Example:\n  coyote runs list --group reviews --all")]
    List {
        /// List only this group
        #[arg(long, value_name = "NAME", alias = "run-group", add = ArgValueCompleter::new(run_group_completer))]
        group: Option<String>,
        /// Include every finished run
        #[arg(long, alias = "run-all")]
        all: bool,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show everything about one run
    #[command(after_help = "Example:\n  coyote runs show 3")]
    Show {
        #[arg(value_name = "ID", add = ArgValueCompleter::new(run_id_completer))]
        id: u64,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Print a run's log
    #[command(
        after_help = "Examples:\n  coyote runs log 3 --lines 20\n  coyote runs log 3 --follow"
    )]
    Log {
        #[arg(value_name = "ID", add = ArgValueCompleter::new(run_id_completer))]
        id: u64,
        /// Print only the last N lines
        #[arg(long, value_name = "N", alias = "run-lines")]
        lines: Option<usize>,
        /// Stream the log until the run ends, as `coyote runs follow` does
        #[arg(short, long, alias = "run-follow", conflicts_with = "lines")]
        follow: bool,
    },
    /// Stream a run's log until it ends; Ctrl+C detaches and never kills
    #[command(after_help = "Example:\n  coyote runs follow 3")]
    Follow {
        #[arg(value_name = "ID", add = ArgValueCompleter::new(run_id_completer))]
        id: u64,
    },
    /// Wait until these runs, or the whole group, finish; exit 1 if any did not succeed
    #[command(after_help = "Examples:\n  coyote runs wait 3 4\n  coyote runs wait --group reviews")]
    Wait(RunTargets),
    /// Resume paused runs and start queued ones; with --group, resume the group
    #[command(after_help = "Examples:\n  coyote runs start 3\n  coyote runs start --group reviews")]
    Start(RunTargets),
    /// Freeze runs; with --group, stop the group starting new runs
    #[command(after_help = "Examples:\n  coyote runs pause 3\n  coyote runs pause --group reviews")]
    Pause(RunTargets),
    /// Stop runs, or every run of --group, with SIGTERM and then SIGKILL after a grace period
    #[command(after_help = "Examples:\n  coyote runs kill 3 4\n  coyote runs kill --group reviews")]
    Kill(RunTargets),
    /// Queue a fresh copy of each run
    #[command(after_help = "Example:\n  coyote runs rerun 3 4")]
    Rerun(RunIds),
    /// Delete runs that are not running, with their logs
    #[command(after_help = "Example:\n  coyote runs remove 3,4")]
    Remove(RunIds),
    /// Hold queued runs
    #[command(after_help = "Example:\n  coyote runs stash 3")]
    Stash(UnfinishedRunIds),
    /// Release held or delayed runs
    #[command(after_help = "Example:\n  coyote runs enqueue 3")]
    Enqueue(UnfinishedRunIds),
    /// Remove finished runs, of --group only when given
    #[command(after_help = "Example:\n  coyote runs clean --group reviews")]
    Clean {
        /// Clean only this group
        #[arg(long, value_name = "NAME", alias = "run-group", add = ArgValueCompleter::new(run_group_completer))]
        group: Option<String>,
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// List the run groups with their limits and run counts
    #[command(after_help = "Example:\n  coyote runs groups")]
    Groups {
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Create, delete and limit run groups
    Group(GroupCommand),
    /// Start the runs daemon at login, so queued and scheduled runs resume after a reboot
    #[command(after_help = "Example:\n  coyote runs install-daemon")]
    InstallDaemon,
    /// Stop starting the runs daemon at login; a daemon with active runs keeps serving
    #[command(after_help = "Example:\n  coyote runs uninstall-daemon")]
    UninstallDaemon,
    /// Print this message or the help of the given subcommand(s)
    #[command(after_help = "Example:\n  coyote runs help submit")]
    Help(HelpVerb),
}

impl RunsVerb {
    /// Values are attached with `=` so one starting with `-` is not read
    /// back as a flag when the flat args are parsed again.
    fn flat_args(&self) -> Vec<String> {
        match self {
            Self::Submit(submit) => submit.flat_args(),
            Self::List { group, all, json } => present([
                Some("--list-runs".to_string()),
                with_value("--run-group", group.as_ref()),
                switch("--run-all", *all),
                switch("--json", *json),
            ]),
            Self::Show { id, json } => {
                present([Some(format!("--run-show={id}")), switch("--json", *json)])
            }
            Self::Log {
                id, follow: true, ..
            }
            | Self::Follow { id } => vec![format!("--run-follow={id}")],
            Self::Log { id, lines, .. } => present([
                Some(format!("--run-log={id}")),
                with_value("--run-lines", *lines),
            ]),
            Self::Wait(targets) => targets.flat_args("--run-wait"),
            Self::Start(targets) => targets.flat_args("--run-start"),
            Self::Pause(targets) => targets.flat_args("--run-pause"),
            Self::Kill(targets) => targets.flat_args("--run-kill"),
            Self::Rerun(ids) => ids.flat_args("--run-rerun"),
            Self::Remove(ids) => ids.flat_args("--run-remove"),
            Self::Stash(ids) => ids.flat_args("--run-stash"),
            Self::Enqueue(ids) => ids.flat_args("--run-enqueue"),
            Self::Clean { group, json } => present([
                Some("--run-clean".to_string()),
                with_value("--run-group", group.as_ref()),
                switch("--json", *json),
            ]),
            Self::Groups { json } => list_groups(*json),
            Self::Group(group) => group.verb.flat_args(),
            Self::InstallDaemon => vec!["--install-daemon".to_string()],
            Self::UninstallDaemon => vec!["--uninstall-daemon".to_string()],
            Self::Help(help) => help.flat_args(&["runs"]),
        }
    }
}

#[derive(Args, Debug)]
struct SubmitArgs {
    /// Free-text label for the run
    #[arg(
        long,
        value_name = "TEXT",
        allow_hyphen_values = true,
        alias = "run-label"
    )]
    label: Option<String>,
    /// Group to submit to (default: default)
    #[arg(long, value_name = "NAME", alias = "run-group", add = ArgValueCompleter::new(run_group_completer))]
    group: Option<String>,
    /// Start the run only after these runs succeed
    #[arg(long, value_name = "ID[,ID...]", value_delimiter = ',', alias = "run-after", add = ArgValueCompleter::new(run_id_completer))]
    after: Vec<u64>,
    /// Hold the run until then: 10m, 2h, 22:00 or 2026-12-15T09:00
    #[arg(long, value_name = "DURATION|TIME", alias = "run-delay")]
    delay: Option<String>,
    /// Submit the run held; it starts only after `coyote runs enqueue`
    #[arg(long, alias = "run-stashed")]
    stashed: bool,
    /// Start the run now, past its group's parallel limit
    #[arg(long, alias = "run-immediate", conflicts_with = "stashed")]
    immediate: bool,
    /// Extra env for the run (repeatable); VALUE may be cmd:<shell> or vault:<NAME>, resolved when the run starts
    #[arg(long, value_name = "KEY=VALUE", alias = "run-env")]
    env: Vec<String>,
    /// Working directory of the run (default: the current directory)
    #[arg(long, value_name = "DIR", value_hint = ValueHint::DirPath, alias = "run-cwd")]
    cwd: Option<String>,
    /// Higher starts first within the group (default 0)
    #[arg(
        long,
        value_name = "N",
        allow_negative_numbers = true,
        alias = "run-priority"
    )]
    priority: Option<i32>,
    /// Print the queued run as JSON
    #[arg(long)]
    json: bool,
    /// The coyote options and prompt to queue
    #[arg(
        value_name = "INVOCATION",
        required = true,
        trailing_var_arg = true,
        allow_hyphen_values = true
    )]
    invocation: Vec<String>,
}

impl SubmitArgs {
    /// The `--run` form keeps the invocation last and without a `--`: a
    /// top-level `--` would send the rest to the MCP stdio command.
    fn flat_args(&self) -> Vec<String> {
        let mut args = present([
            Some("--run".to_string()),
            with_value("--run-label", self.label.as_ref()),
            with_value("--run-group", self.group.as_ref()),
            (!self.after.is_empty()).then(|| ids_flag("--run-after", &self.after)),
            with_value("--run-delay", self.delay.as_ref()),
            switch("--run-stashed", self.stashed),
            switch("--run-immediate", self.immediate),
        ]);
        args.extend(self.env.iter().map(|env| format!("--run-env={env}")));
        args.extend(present([
            with_value("--run-cwd", self.cwd.as_ref()),
            with_value("--run-priority", self.priority),
            switch("--json", self.json),
        ]));
        args.extend(self.invocation.iter().cloned());
        args
    }
}

/// Run ids for an action that, with none, acts on a group.
#[derive(Args, Debug)]
struct RunTargets {
    /// Run ids, separated by spaces or commas
    #[arg(value_name = "ID", value_delimiter = ',', add = ArgValueCompleter::new(unfinished_run_id_completer))]
    ids: Vec<u64>,
    /// The run group to act on
    #[arg(long, value_name = "NAME", alias = "run-group", add = ArgValueCompleter::new(run_group_completer))]
    group: Option<String>,
    /// Print the result as JSON
    #[arg(long)]
    json: bool,
}

impl RunTargets {
    fn flat_args(&self, flag: &str) -> Vec<String> {
        present([
            Some(ids_flag(flag, &self.ids)),
            with_value("--run-group", self.group.as_ref()),
            switch("--json", self.json),
        ])
    }
}

#[derive(Args, Debug)]
struct RunIds {
    /// Run ids, separated by spaces or commas
    #[arg(value_name = "ID", required = true, value_delimiter = ',', add = ArgValueCompleter::new(run_id_completer))]
    ids: Vec<u64>,
    /// Print the result as JSON
    #[arg(long)]
    json: bool,
}

impl RunIds {
    fn flat_args(&self, flag: &str) -> Vec<String> {
        present([Some(ids_flag(flag, &self.ids)), switch("--json", self.json)])
    }
}

#[derive(Args, Debug)]
struct UnfinishedRunIds {
    /// Run ids, separated by spaces or commas
    #[arg(value_name = "ID", required = true, value_delimiter = ',', add = ArgValueCompleter::new(unfinished_run_id_completer))]
    ids: Vec<u64>,
    /// Print the result as JSON
    #[arg(long)]
    json: bool,
}

impl UnfinishedRunIds {
    fn flat_args(&self, flag: &str) -> Vec<String> {
        present([Some(ids_flag(flag, &self.ids)), switch("--json", self.json)])
    }
}

#[derive(Args, Debug)]
#[command(
    arg_required_else_help = true,
    after_help = "Examples:\n  coyote runs group add reviews --parallel 2\n  coyote runs group parallel reviews 4"
)]
struct GroupCommand {
    #[command(subcommand)]
    verb: GroupVerb,
}

#[derive(Subcommand, Debug)]
enum GroupVerb {
    /// List the run groups with their limits and run counts
    #[command(after_help = "Example:\n  coyote runs group list")]
    List {
        /// Print the result as JSON
        #[arg(long)]
        json: bool,
    },
    /// Create a run group
    #[command(after_help = "Example:\n  coyote runs group add reviews --parallel 2")]
    Add {
        #[arg(value_name = "NAME")]
        name: String,
        /// How many of its runs start at once (default 1)
        #[arg(long, value_name = "N", alias = "run-parallel")]
        parallel: Option<usize>,
    },
    /// Delete an empty run group
    #[command(after_help = "Example:\n  coyote runs group remove reviews")]
    Remove {
        #[arg(value_name = "NAME", add = ArgValueCompleter::new(run_group_completer))]
        name: String,
    },
    /// Set how many runs of a group start at once
    #[command(after_help = "Example:\n  coyote runs group parallel reviews 4")]
    Parallel {
        #[arg(value_name = "NAME", add = ArgValueCompleter::new(run_group_completer))]
        name: String,
        #[arg(value_name = "N")]
        parallel: usize,
    },
    /// Print this message or the help of the given subcommand(s)
    #[command(after_help = "Example:\n  coyote runs group help add")]
    Help(HelpVerb),
}

impl GroupVerb {
    fn flat_args(&self) -> Vec<String> {
        match self {
            Self::List { json } => list_groups(*json),
            Self::Add { name, parallel } => present([
                Some(format!("--run-group-add={name}")),
                with_value("--run-parallel", *parallel),
            ]),
            Self::Remove { name } => vec![format!("--run-group-remove={name}")],
            Self::Parallel { name, parallel } => vec![
                format!("--run-group={name}"),
                format!("--run-parallel={parallel}"),
            ],
            Self::Help(help) => help.flat_args(&["runs", "group"]),
        }
    }
}

fn list_groups(json: bool) -> Vec<String> {
    present([
        Some("--list-run-groups".to_string()),
        switch("--json", json),
    ])
}

fn present<const N: usize>(args: [Option<String>; N]) -> Vec<String> {
    args.into_iter().flatten().collect()
}

fn with_value(flag: &str, value: Option<impl Display>) -> Option<String> {
    value.map(|value| format!("{flag}={value}"))
}

fn switch(flag: &str, on: bool) -> Option<String> {
    on.then(|| flag.to_string())
}

/// With no ids the flag stands alone, as typing it without a value does.
fn ids_flag(flag: &str, ids: &[u64]) -> String {
    if ids.is_empty() {
        return flag.to_string();
    }
    let ids: Vec<String> = ids.iter().map(u64::to_string).collect();
    format!("{flag}={}", ids.join(","))
}

#[cfg(test)]
mod tests {
    use crate::cli::Cli;
    use crate::sandbox::split_sandbox_args;
    use clap::Parser;
    use clap::error::ErrorKind;
    use std::ffi::OsString;

    /// Each verb and the flat flags it stands for.
    const VERB_FLAGS: [(&[&str], &[&str]); 32] = [
        (
            &["runs", "submit", "--label", "x", "-a", "reviewer", "p"],
            &["--run", "--run-label=x", "-a", "reviewer", "p"],
        ),
        (
            &[
                "runs", "submit", "--label", "x", "--", "-a", "reviewer", "p",
            ],
            &["--run", "--run-label=x", "-a", "reviewer", "p"],
        ),
        (
            &[
                "runs",
                "submit",
                "--group",
                "g",
                "--after",
                "3,4",
                "--delay",
                "10m",
                "--stashed",
                "--env",
                "K=V",
                "--env",
                "L=cmd:true",
                "--cwd",
                "dir",
                "--priority",
                "-1",
                "--json",
                "--",
                "-m",
                "x:y",
                "p",
            ],
            &[
                "--run",
                "--run-group=g",
                "--run-after=3,4",
                "--run-delay=10m",
                "--run-stashed",
                "--run-env=K=V",
                "--run-env=L=cmd:true",
                "--run-cwd=dir",
                "--run-priority=-1",
                "--json",
                "-m",
                "x:y",
                "p",
            ],
        ),
        (
            &["runs", "submit", "--immediate", "p"],
            &["--run", "--run-immediate", "p"],
        ),
        (&["runs", "list"], &["--list-runs"]),
        (
            &["runs", "list", "--group", "g", "--all", "--json"],
            &["--list-runs", "--run-group=g", "--run-all", "--json"],
        ),
        (
            &["runs", "show", "3", "--json"],
            &["--run-show=3", "--json"],
        ),
        (&["runs", "log", "3"], &["--run-log=3"]),
        (
            &["runs", "log", "3", "--lines", "5"],
            &["--run-log=3", "--run-lines=5"],
        ),
        (&["runs", "log", "3", "--follow"], &["--run-follow=3"]),
        (&["runs", "log", "3", "-f"], &["--run-follow=3"]),
        (&["runs", "follow", "3"], &["--run-follow=3"]),
        (&["runs", "wait", "3", "4"], &["--run-wait=3,4"]),
        (
            &["runs", "wait", "--group", "g", "--json"],
            &["--run-wait", "--run-group=g", "--json"],
        ),
        (&["runs", "start", "3,4"], &["--run-start=3,4"]),
        (&["runs", "pause", "3"], &["--run-pause=3"]),
        (&["runs", "kill", "3", "4"], &["--run-kill=3,4"]),
        (&["runs", "kill", "3,4"], &["--run-kill=3,4"]),
        (&["runs", "rerun", "3", "4"], &["--run-rerun=3,4"]),
        (
            &["runs", "remove", "3,4", "--json"],
            &["--run-remove=3,4", "--json"],
        ),
        (&["runs", "stash", "3"], &["--run-stash=3"]),
        (&["runs", "enqueue", "3", "4"], &["--run-enqueue=3,4"]),
        (&["runs", "clean"], &["--run-clean"]),
        (
            &["runs", "clean", "--group", "g", "--json"],
            &["--run-clean", "--run-group=g", "--json"],
        ),
        (
            &["runs", "groups", "--json"],
            &["--list-run-groups", "--json"],
        ),
        (&["runs", "group", "list"], &["--list-run-groups"]),
        (
            &["runs", "group", "add", "g", "--parallel", "2"],
            &["--run-group-add=g", "--run-parallel=2"],
        ),
        (&["runs", "group", "add", "g"], &["--run-group-add=g"]),
        (&["runs", "group", "remove", "g"], &["--run-group-remove=g"]),
        (
            &["runs", "group", "parallel", "g", "4"],
            &["--run-group=g", "--run-parallel=4"],
        ),
        (&["runs", "install-daemon"], &["--install-daemon"]),
        (&["runs", "uninstall-daemon"], &["--uninstall-daemon"]),
    ];

    /// Each short option beside its hidden `--run-*` alias.
    const ALIASES: [(&[&str], &[&str]); 19] = [
        (
            &["runs", "submit", "--label", "x", "p"],
            &["runs", "submit", "--run-label", "x", "p"],
        ),
        (
            &["runs", "submit", "--group", "g", "p"],
            &["runs", "submit", "--run-group", "g", "p"],
        ),
        (
            &["runs", "submit", "--after", "3", "p"],
            &["runs", "submit", "--run-after", "3", "p"],
        ),
        (
            &["runs", "submit", "--delay", "10m", "p"],
            &["runs", "submit", "--run-delay", "10m", "p"],
        ),
        (
            &["runs", "submit", "--stashed", "p"],
            &["runs", "submit", "--run-stashed", "p"],
        ),
        (
            &["runs", "submit", "--immediate", "p"],
            &["runs", "submit", "--run-immediate", "p"],
        ),
        (
            &["runs", "submit", "--env", "K=V", "p"],
            &["runs", "submit", "--run-env", "K=V", "p"],
        ),
        (
            &["runs", "submit", "--cwd", "dir", "p"],
            &["runs", "submit", "--run-cwd", "dir", "p"],
        ),
        (
            &["runs", "submit", "--priority", "2", "p"],
            &["runs", "submit", "--run-priority", "2", "p"],
        ),
        (&["runs", "list", "--all"], &["runs", "list", "--run-all"]),
        (
            &["runs", "list", "--group", "g"],
            &["runs", "list", "--run-group", "g"],
        ),
        (
            &["runs", "wait", "--group", "g"],
            &["runs", "wait", "--run-group", "g"],
        ),
        (
            &["runs", "start", "--group", "g"],
            &["runs", "start", "--run-group", "g"],
        ),
        (
            &["runs", "pause", "--group", "g"],
            &["runs", "pause", "--run-group", "g"],
        ),
        (
            &["runs", "kill", "--group", "g"],
            &["runs", "kill", "--run-group", "g"],
        ),
        (
            &["runs", "log", "3", "--lines", "5"],
            &["runs", "log", "3", "--run-lines", "5"],
        ),
        (
            &["runs", "log", "3", "--follow"],
            &["runs", "log", "3", "--run-follow"],
        ),
        (
            &["runs", "group", "add", "g", "--parallel", "2"],
            &["runs", "group", "add", "g", "--run-parallel", "2"],
        ),
        (
            &["runs", "clean", "--group", "g"],
            &["runs", "clean", "--run-group", "g"],
        ),
    ];

    fn try_parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let mut full_args = vec!["coyote"];
        full_args.extend_from_slice(args);
        Cli::try_parse_from(full_args)
    }

    fn parse(args: &[&str]) -> Cli {
        try_parse(args).unwrap()
    }

    fn flat_args(args: &[&str]) -> Vec<String> {
        parse(args).command.unwrap().flat_args()
    }

    /// Everything the desugared `Cli` holds but the flat args it records,
    /// which a `Cli` parsed from those args lacks.
    fn desugared_fields(args: &[&str]) -> String {
        let mut cli = parse(args).desugar_command().unwrap();
        cli.desugared_args = None;
        format!("{cli:?}")
    }

    fn fields(args: &[&str]) -> String {
        format!("{:?}", parse(args))
    }

    fn os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn each_runs_verb_translates_to_its_flags() {
        for (verb, flags) in VERB_FLAGS {
            assert_eq!(flat_args(verb), flags, "{verb:?}");
        }
    }

    #[test]
    fn each_runs_verb_desugars_to_the_same_cli_as_its_flags() {
        for (verb, flags) in VERB_FLAGS {
            let desugared = parse(verb).desugar_command().unwrap();

            assert!(desugared.command.is_none(), "{verb:?}");
            assert_eq!(desugared.desugared_args.unwrap(), flags, "{verb:?}");
            assert_eq!(desugared_fields(verb), fields(flags), "{verb:?}");
        }
    }

    #[test]
    fn log_follow_is_follow_and_group_list_is_groups() {
        assert_eq!(
            desugared_fields(&["runs", "log", "3", "--follow"]),
            desugared_fields(&["runs", "follow", "3"])
        );
        assert_eq!(
            desugared_fields(&["runs", "group", "list", "--json"]),
            desugared_fields(&["runs", "groups", "--json"])
        );
    }

    #[test]
    fn each_short_option_also_takes_its_run_alias() {
        for (short, alias) in ALIASES {
            assert_eq!(flat_args(short), flat_args(alias), "{alias:?}");
        }
    }

    #[test]
    fn the_run_aliases_stay_out_of_the_help() {
        for verb in [
            &["runs", "submit", "--help"][..],
            &["runs", "log", "--help"],
        ] {
            let help = try_parse(verb).unwrap_err().render().to_string();

            assert!(!help.contains("--run-"), "{verb:?}: {help}");
        }
    }

    #[test]
    fn conflicting_verb_options_are_named_as_typed() {
        for (args, names) in [
            (
                &["runs", "submit", "--stashed", "--immediate", "--", "p"][..],
                ["--stashed", "--immediate"],
            ),
            (
                &["runs", "log", "5", "--follow", "--lines", "3"],
                ["--follow", "--lines"],
            ),
        ] {
            let err = try_parse(args).unwrap_err();

            assert_eq!(err.kind(), ErrorKind::ArgumentConflict, "{args:?}");
            assert_eq!(err.exit_code(), 2, "{args:?}");
            let rendered = err.render().to_string();
            for name in names {
                assert!(rendered.contains(name), "{args:?}: {rendered}");
            }
            assert!(!rendered.contains("--run-"), "{args:?}: {rendered}");
        }
    }

    #[test]
    fn a_submit_without_an_invocation_is_a_usage_error() {
        for args in [&["runs", "submit"][..], &["runs", "submit", "--label", "x"]] {
            let err = try_parse(args).unwrap_err();

            assert_eq!(err.kind(), ErrorKind::MissingRequiredArgument, "{args:?}");
            assert_eq!(err.exit_code(), 2, "{args:?}");
        }
    }

    #[test]
    fn a_double_dash_inside_the_invocation_is_kept_as_the_flag_form_keeps_it() {
        let desugared = parse(&["runs", "submit", "-a", "r", "--", "p"])
            .desugar_command()
            .unwrap();

        assert_eq!(
            desugared.desugared_args.as_deref().unwrap(),
            ["--run", "-a", "r", "--", "p"]
        );
        assert_eq!(desugared.mcp_command, ["p"]);
        assert_eq!(
            desugared_fields(&["runs", "submit", "-a", "r", "--", "p"]),
            fields(&["--run", "-a", "r", "--", "p"])
        );
    }

    #[test]
    fn a_short_run_option_inside_the_invocation_is_read_as_the_flag_form_reads_it() {
        let desugared = parse(&["runs", "submit", "-a", "r", "--env", "K=V", "p"])
            .desugar_command()
            .unwrap();

        assert_eq!(desugared.env, ["K=V"]);
        assert!(desugared.run_env.is_empty());
        assert_eq!(
            desugared_fields(&["runs", "submit", "-a", "r", "--env", "K=V", "p"]),
            fields(&["--run", "-a", "r", "--env", "K=V", "p"])
        );
        assert_eq!(
            desugared_fields(&["runs", "submit", "-a", "r", "--cwd", "dir", "p"]),
            fields(&["--run", "-a", "r", "--cwd", "dir", "p"])
        );
    }

    #[test]
    fn group_actions_without_ids_or_a_group_match_the_bare_flags() {
        for (verb, flag) in [
            ("wait", "--run-wait"),
            ("start", "--run-start"),
            ("pause", "--run-pause"),
            ("kill", "--run-kill"),
        ] {
            assert_eq!(flat_args(&["runs", verb]), [flag]);
            assert_eq!(desugared_fields(&["runs", verb]), fields(&[flag]), "{verb}");
        }
        assert_eq!(parse(&["--run-kill"]).run_kill, Some(Vec::new()));
    }

    #[test]
    fn the_sandbox_pre_scan_takes_a_flag_form_submit_but_stops_at_double_dash() {
        let flag_form = split_sandbox_args(&os(&["--run", "--sandbox", "p"]))
            .unwrap()
            .unwrap();

        assert_eq!(flag_form.forwarded, os(&["--run", "p"]));
        assert!(
            split_sandbox_args(&os(&["runs", "submit", "--", "--sandbox", "p"]))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_sandbox_inside_a_queued_invocation_is_refused() {
        for args in [
            &["runs", "submit", "--", "--sandbox", "p"][..],
            &["runs", "submit", "--", "--sandbox", "--fresh", "p"],
            &[
                "runs",
                "submit",
                "-a",
                "r",
                "--sandbox",
                "--sandbox-name",
                "box",
                "p",
            ],
        ] {
            let err = parse(args).desugar_command().unwrap_err();

            assert_eq!(err.kind(), ErrorKind::ArgumentConflict, "{args:?}");
            assert_eq!(err.exit_code(), 2, "{args:?}");
            let rendered = err.render().to_string();
            assert!(
                rendered.contains("coyote --sandbox --run ..."),
                "{args:?}: {rendered}"
            );
            assert!(
                rendered.contains("Usage: coyote runs submit"),
                "{args:?}: {rendered}"
            );
        }
    }

    #[test]
    fn sandbox_words_in_a_prompt_are_not_refused() {
        let desugared = parse(&["runs", "submit", "--", "-a", "r", "mention --sandbox here"])
            .desugar_command()
            .unwrap();

        assert!(!desugared.sandbox);
        assert_eq!(desugared.prompt_args(), ["mention --sandbox here"]);
    }

    #[test]
    fn a_worker_run_inside_a_queued_invocation_is_refused() {
        for args in [
            &[
                "runs",
                "submit",
                "--",
                "--worker-run=launch",
                "--worker-task",
                "t1",
            ][..],
            &["runs", "submit", "--label", "x", "--", "--worker-run=probe"],
            &["runs", "submit", "--worker-run=exec"],
            &[
                "runs",
                "submit",
                "--",
                "-a",
                "r",
                "--worker-task",
                "t1",
                "p",
            ],
            &["--run", "--worker-run=launch", "--worker-task", "t1"],
            &["--run", "p", "--worker-box", "b"],
        ] {
            let err = parse(args).desugar_command().unwrap_err();

            assert_eq!(err.kind(), ErrorKind::ArgumentConflict, "{args:?}");
            assert_eq!(err.exit_code(), 2, "{args:?}");
            let rendered = err.render().to_string();
            assert!(
                rendered.contains("a queued run cannot carry --worker-run"),
                "{args:?}: {rendered}"
            );
            assert!(
                rendered.contains("Usage: coyote runs submit"),
                "{args:?}: {rendered}"
            );
        }
    }

    #[test]
    fn worker_run_words_in_a_queued_prompt_or_an_unqueued_one_are_not_refused() {
        for args in [
            &[
                "runs",
                "submit",
                "--",
                "-a",
                "r",
                "mention --worker-run here",
            ][..],
            &["hi", "--worker-run=probe"],
        ] {
            parse(args).desugar_command().unwrap();
        }
    }

    #[test]
    fn an_unknown_runs_verb_is_an_invalid_subcommand() {
        let err = try_parse(&["runs", "the", "tests"]).unwrap_err();

        assert_eq!(err.kind(), ErrorKind::InvalidSubcommand);
    }
}
