//! The `.runs` commands. Each line is read as the `coyote runs` command of
//! the same words, parsed by clap and performed by the shared runs actions,
//! so it prints exactly what that command prints.

use crate::cli::Cli;
use crate::repl::mesh::{err_path_text, err_text, out_path_text, out_text};
use crate::runs::actions::{self, ActionReport, OutcomeKind, RunsAction};
use crate::runs::paths::RunsPaths;
use crate::runs::submit::SubmitRequest;
use crate::utils::NO_COLOR;
use anyhow::{Context, Result, anyhow};
use clap::builder::StyledStr;
use clap::error::ErrorKind;
use clap::{Arg, Command, CommandFactory, Parser};
use clap_complete::{ArgValueCompleter, CompletionCandidate};
use is_terminal::IsTerminal;
use std::ffi::{OsStr, OsString};
use std::sync::OnceLock;
use tokio::runtime::Handle;

/// The last line of every `.runs` command's output in the TUI.
const TUI_HINT: &str = "Alt+R opens the runs screen.";

/// What the `help` row says of itself. Clap's `runs help` names `coyote runs
/// help <verb>`, which `.runs` does not take.
const HELP_ABOUT: &str = "List the .runs commands";

/// The width `.runs` help and usage wrap at, whatever the terminal's.
const HELP_WIDTH: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verb {
    Help,
    List,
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
    InstallDaemon,
    UninstallDaemon,
    Groups,
    GroupAdd,
    GroupRemove,
    GroupParallel,
    Submit,
}

/// One `.runs` command: the words naming it after `.runs`, which are the
/// words of its `coyote runs` verb.
pub(crate) struct VerbRow {
    pub(crate) verb: Verb,
    pub(crate) words: &'static str,
}

/// In `.runs help` order. Dispatch, the help and completion read this table.
pub(crate) const VERBS: &[VerbRow] = &[
    VerbRow {
        verb: Verb::Help,
        words: "help",
    },
    VerbRow {
        verb: Verb::List,
        words: "list",
    },
    VerbRow {
        verb: Verb::Show,
        words: "show",
    },
    VerbRow {
        verb: Verb::Log,
        words: "log",
    },
    VerbRow {
        verb: Verb::Follow,
        words: "follow",
    },
    VerbRow {
        verb: Verb::Wait,
        words: "wait",
    },
    VerbRow {
        verb: Verb::Start,
        words: "start",
    },
    VerbRow {
        verb: Verb::Pause,
        words: "pause",
    },
    VerbRow {
        verb: Verb::Kill,
        words: "kill",
    },
    VerbRow {
        verb: Verb::Rerun,
        words: "rerun",
    },
    VerbRow {
        verb: Verb::Remove,
        words: "remove",
    },
    VerbRow {
        verb: Verb::Stash,
        words: "stash",
    },
    VerbRow {
        verb: Verb::Enqueue,
        words: "enqueue",
    },
    VerbRow {
        verb: Verb::Clean,
        words: "clean",
    },
    VerbRow {
        verb: Verb::InstallDaemon,
        words: "install-daemon",
    },
    VerbRow {
        verb: Verb::UninstallDaemon,
        words: "uninstall-daemon",
    },
    VerbRow {
        verb: Verb::Groups,
        words: "groups",
    },
    VerbRow {
        verb: Verb::GroupAdd,
        words: "group add",
    },
    VerbRow {
        verb: Verb::GroupRemove,
        words: "group remove",
    },
    VerbRow {
        verb: Verb::GroupParallel,
        words: "group parallel",
    },
    VerbRow {
        verb: Verb::Submit,
        words: "submit",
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

/// The `coyote` command, built once: building is what lets each verb's usage
/// name it `coyote runs <words>` (an unbuilt verb knows only its own name)
/// and what hands the root's settings down to the subcommands.
fn root_command() -> &'static Command {
    static ROOT: OnceLock<Command> = OnceLock::new();
    ROOT.get_or_init(|| {
        let mut command = Cli::command();
        command.build();
        command
    })
}

fn runs_command() -> &'static Command {
    root_command()
        .find_subcommand("runs")
        .expect("coyote has a runs command")
}

/// What `render` writes for the `coyote runs` verb of `row`, spelled as the
/// `.runs` command. Every `.runs` help and usage text comes from here.
fn verb_text(
    runs: &Command,
    row: &VerbRow,
    render: impl FnOnce(&mut Command) -> StyledStr,
) -> String {
    let mut verb = verb_command(runs, row).clone().term_width(HELP_WIDTH);
    render(&mut verb)
        .to_string()
        .replace("coyote runs ", ".runs ")
}

/// The first line of what the verb of `row` does.
fn verb_about(runs: &Command, row: &VerbRow) -> String {
    if row.verb == Verb::Help {
        return HELP_ABOUT.to_string();
    }
    let about = verb_text(runs, row, |verb| {
        verb.get_about().cloned().unwrap_or_default()
    });
    about.lines().next().unwrap_or_default().to_string()
}

fn usage_line(row: &VerbRow) -> String {
    if row.verb == Verb::Help {
        return format!("Usage: {}", command_line(Verb::Help, ""));
    }
    verb_text(runs_command(), row, Command::render_usage)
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
    let runs = runs_command();
    let rows: Vec<(String, String)> = VERBS
        .iter()
        .map(|row| (command_line(row.verb, ""), verb_about(runs, row)))
        .collect();
    let width = rows.iter().map(|(line, _)| line.len()).max().unwrap_or(0);
    let mut text =
        "Runs commands; `--help` after a command shows its usage. Typed commands act at once."
            .to_string();
    for (line, about) in rows {
        text.push_str(&format!("\n  {line:width$}  {about}"));
    }
    text
}

fn verb_help(row: &VerbRow) -> String {
    if row.verb == Verb::Help {
        return format!("{}\n  {HELP_ABOUT}", usage_line(row));
    }
    verb_text(runs_command(), row, Command::render_help)
        .trim_end()
        .to_string()
}

/// What a `.runs` line asks for.
enum Parsed {
    Help,
    VerbHelp(&'static VerbRow),
    Unknown(String),
    /// Arguments the verb does not take; its usage line says what it does,
    /// after clap's reason for rejecting them where clap gave one.
    Usage(&'static VerbRow, Option<String>),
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
        // Intercepted before clap, whose own `runs help` prints clap's help.
        Verb::Help => Parsed::Usage(row, None),
        _ => runs_action(row, &tokens),
    }
}

/// The runs action `coyote runs <tokens>` asks for. A submit is read from
/// the flat arguments it stands for alone, never from this process's
/// arguments or the input piped to it.
fn runs_action(row: &'static VerbRow, tokens: &[String]) -> Parsed {
    let submit = |request: Result<SubmitRequest>| -> Result<Option<RunsAction>> {
        Ok(Some(RunsAction::Submit(Box::new(request?))))
    };
    let argv = ["coyote", "runs"]
        .into_iter()
        .map(str::to_string)
        .chain(tokens.iter().cloned());
    let cli = match Cli::try_parse_from(argv) {
        Ok(cli) => cli,
        // The invocation is the only argument submit requires; the submit's
        // own error for a missing one says a prompt is needed.
        Err(err)
            if row.verb == Verb::Submit && err.kind() == ErrorKind::MissingRequiredArgument =>
        {
            return action_or_usage(row, submit(SubmitRequest::from_submit_args(&[])));
        }
        Err(err) => return clap_usage(row, &err),
    };
    let cli = match cli.desugar_command() {
        Ok(cli) => cli,
        Err(err) if err.kind() == ErrorKind::ArgumentConflict => {
            return Parsed::Failed(anyhow!(clap_message(&err)));
        }
        Err(err) => return clap_usage(row, &err),
    };
    if row.verb != Verb::Submit {
        return action_or_usage(row, RunsAction::from_cli(&cli));
    }
    action_or_usage(row, submit(SubmitRequest::from_desugared(&cli, None)))
}

fn action_or_usage(row: &'static VerbRow, action: Result<Option<RunsAction>>) -> Parsed {
    match action {
        Ok(Some(action)) => Parsed::Action(action),
        Ok(None) => Parsed::Usage(row, None),
        Err(err) => match err.downcast_ref::<clap::Error>() {
            Some(err) => clap_usage(row, err),
            None => Parsed::Failed(err),
        },
    }
}

/// The usage error for `err`, with clap's reason unless `err` is clap
/// displaying help or the version rather than rejecting the arguments.
fn clap_usage(row: &'static VerbRow, err: &clap::Error) -> Parsed {
    let displays = matches!(
        err.kind(),
        ErrorKind::DisplayHelp
            | ErrorKind::DisplayVersion
            | ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
    );
    Parsed::Usage(row, (!displays).then(|| clap_reason(err)))
}

/// Like [`clap_message`], but a missing-argument error keeps the argument
/// names clap prints indented on the lines after its message line.
fn clap_reason(err: &clap::Error) -> String {
    let message = clap_message(err);
    if err.kind() != ErrorKind::MissingRequiredArgument {
        return message;
    }
    let rendered = err.to_string();
    let missing: Vec<&str> = rendered
        .lines()
        .skip(1)
        .take_while(|line| line.starts_with("  "))
        .map(str::trim)
        .collect();
    if missing.is_empty() {
        return message;
    }
    format!("{message} {}", missing.join(", "))
}

/// The message line of a clap error, without the usage and help lines that
/// follow it, which name the `coyote runs` command rather than `.runs`.
fn clap_message(err: &clap::Error) -> String {
    let rendered = err.to_string();
    let first = rendered.lines().next().unwrap_or_default();
    first.strip_prefix("error: ").unwrap_or(first).to_string()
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

/// The runs action the run flags in `args` ask for. Words left over for a
/// prompt are not run flags, so they ask for none.
fn flags_action(args: Vec<String>) -> Result<Option<RunsAction>> {
    let cli = Cli::try_parse_from(args)?;
    if !cli.prompt_args().is_empty() {
        return Ok(None);
    }
    RunsAction::from_cli(&cli)
}

/// Completions after `.runs`, `args` ending with the word being typed: the
/// verbs' words, then what clap completes for the `coyote runs` verb of the
/// same words. A submit's invocation completes as the flat command line.
pub(crate) fn completions(args: &[&str]) -> Vec<(String, Option<String>)> {
    let Some((typed, before)) = args.split_last() else {
        return Vec::new();
    };
    let before: Vec<String> = before.iter().map(ToString::to_string).collect();
    let Some((row, rest)) = find_row(&before) else {
        return verb_words(&before);
    };
    if row.verb == Verb::Help {
        return Vec::new();
    }
    // Built from the root, whose settings the subcommands take on, such as
    // having no help subcommand beside the `help` verb. Completing needs
    // mutable commands, hence the clones.
    let mut command = root_command().clone();
    let mut runs = runs_command().clone();
    if row.verb == Verb::Submit {
        return submit_completions(&mut command, &mut runs, row, rest, typed);
    }
    let verb = verb_command(&runs, row);
    let rest: Vec<String> = rest.iter().map(|token| short_name(verb, token)).collect();
    clap_completions(&mut runs, row, &rest, typed)
}

/// Completions in a submit: submit's own options and their values, beside
/// every flag a run takes, until the invocation starts. The invocation
/// completes against the flat command line, where `--run-group` and the
/// other run flags keep their names.
fn submit_completions(
    command: &mut Command,
    runs: &mut Command,
    row: &VerbRow,
    rest: &[String],
    typed: &str,
) -> Vec<(String, Option<String>)> {
    let submit = verb_command(runs, row);
    let (options, invocation) = split_invocation(submit, rest);
    let names: Vec<String> = submit
        .get_arguments()
        .flat_map(|arg| {
            arg.get_long()
                .into_iter()
                .chain(arg.get_all_aliases().unwrap_or_default())
        })
        .map(|name| format!("--{name}"))
        .collect();
    if let Some(invocation) = invocation {
        return match invocation.last() {
            Some(previous) if find_arg(command, previous).is_some_and(takes_values) => {
                flag_values(command, previous, typed)
            }
            _ if typed.starts_with('-') => {
                attached_values(command, typed).unwrap_or_else(|| flags(command, &names))
            }
            _ => Vec::new(),
        };
    }
    let value_pending = options
        .last()
        .and_then(|word| find_arg(submit, word))
        .is_some_and(takes_values);
    // Submit's own options complete their attached values through clap.
    let own_option = typed
        .split_once('=')
        .is_some_and(|(flag, _)| names.iter().any(|name| name == flag));
    if !value_pending
        && !own_option
        && let Some(rows) = attached_values(command, typed)
    {
        return rows;
    }
    let mut rows = clap_completions(runs, row, &options, typed);
    if typed.starts_with('-') && !value_pending && !own_option {
        rows.extend(
            flags(command, &[])
                .into_iter()
                .filter(|(flag, _)| !names.contains(flag)),
        );
    }
    rows
}

/// The words of a submit before its invocation, aliases spelled by their
/// short names, and the invocation: the words from the first that is not
/// one of submit's options or the value of one, or the words after `--`.
fn split_invocation<'a>(
    submit: &Command,
    rest: &'a [String],
) -> (Vec<String>, Option<&'a [String]>) {
    let mut options = Vec::new();
    let mut value_next = false;
    for (at, token) in rest.iter().enumerate() {
        if value_next {
            value_next = false;
            options.push(token.clone());
            continue;
        }
        if token == "--" {
            return (options, Some(&rest[at + 1..]));
        }
        let token = short_name(submit, token);
        let (flag, value) = token
            .split_once('=')
            .map_or((token.as_str(), None), |(flag, value)| (flag, Some(value)));
        let Some(arg) = find_arg(submit, flag) else {
            return (options, Some(&rest[at..]));
        };
        value_next = value.is_none() && takes_values(arg);
        options.push(token);
    }
    (options, None)
}

/// The values of the flag `typed` names in the attached `--<long>=<partial>`
/// form, spelled the same way; `None` when `typed` is not that form of one of
/// `command`'s flags that takes values.
fn attached_values(command: &Command, typed: &str) -> Option<Vec<(String, Option<String>)>> {
    let (flag, partial) = typed.split_once('=')?;
    if !flag.starts_with("--") || !find_arg(command, flag).is_some_and(takes_values) {
        return None;
    }
    let rows = flag_values(command, flag, partial)
        .into_iter()
        .map(|(value, help)| (format!("{flag}={value}"), help))
        .collect();
    Some(rows)
}

/// What clap completes for `typed` after `.runs <row> <rest>`, with options
/// only when `typed` is one.
fn clap_completions(
    runs: &mut Command,
    row: &VerbRow,
    rest: &[String],
    typed: &str,
) -> Vec<(String, Option<String>)> {
    let word = short_name(verb_command(runs, row), typed);
    // Every option is offered for an option being typed, as callers filter
    // by what was typed; clap would offer `-h` in place of `--help` for `-`.
    let word = if word.starts_with('-') && !word.contains('=') {
        "--".to_string()
    } else {
        word
    };
    let args: Vec<OsString> = ["runs"]
        .into_iter()
        .chain(row.words.split(' '))
        .chain(rest.iter().map(String::as_str))
        .chain([word.as_str()])
        .map(OsString::from)
        .collect();
    let index = args.len() - 1;
    let option = typed.starts_with('-');
    clap_complete::engine::complete(runs, args, index, None)
        .unwrap_or_default()
        .into_iter()
        .filter(|candidate| {
            !candidate.is_hide_set()
                && (option || !candidate.get_value().to_string_lossy().starts_with('-'))
        })
        .map(candidate_row)
        .map(|(value, help)| (spelled_as_typed(value, &word, typed), help))
        .collect()
}

fn verb_command<'a>(runs: &'a Command, row: &VerbRow) -> &'a Command {
    row.words.split(' ').fold(runs, |command, word| {
        command
            .find_subcommand(word)
            .expect("every .runs verb is a coyote runs verb")
    })
}

/// `token` with a long alias of one of `verb`'s options, as in `--run-group`
/// or `--run-group=x`, spelled by that option's long name. Clap's completer
/// knows options only by their long names and visible aliases.
fn short_name(verb: &Command, token: &str) -> String {
    let Some(flag) = token.strip_prefix("--") else {
        return token.to_string();
    };
    let (name, value) = flag
        .split_once('=')
        .map_or((flag, None), |(name, value)| (name, Some(value)));
    let long = verb
        .get_arguments()
        .find(|arg| {
            arg.get_all_aliases()
                .is_some_and(|aliases| aliases.contains(&name))
        })
        .and_then(Arg::get_long);
    match (long, value) {
        (Some(long), Some(value)) => format!("--{long}={value}"),
        (Some(long), None) => format!("--{long}"),
        (None, _) => token.to_string(),
    }
}

/// `value`, completing `word`, with the option name of `typed` where `word`
/// respelled it, so `--run-group=re` completes to `--run-group=reviews`.
fn spelled_as_typed(value: String, word: &str, typed: &str) -> String {
    match (word.split_once('='), typed.split_once('=')) {
        (Some((short, _)), Some((alias, _))) if short != alias => match value.strip_prefix(short) {
            Some(tail) => format!("{alias}{tail}"),
            None => value,
        },
        _ => value,
    }
}

/// The next word of each verb whose words start with `typed`, once each: a
/// verb's last word with what it does, and a word that only starts longer
/// verbs with the words that may follow it.
fn verb_words(typed: &[String]) -> Vec<(String, Option<String>)> {
    let runs = runs_command();
    let mut rows: Vec<(String, Option<String>)> = Vec::new();
    for row in VERBS {
        let words: Vec<&str> = row.words.split(' ').collect();
        let continues =
            words.len() > typed.len() && words.iter().zip(typed).all(|(word, token)| word == token);
        if !continues {
            continue;
        }
        let next = words[typed.len()];
        let value = format!("{next} ");
        if rows.iter().any(|(seen, _)| *seen == value) {
            continue;
        }
        let description = if words.len() == typed.len() + 1 {
            verb_about(runs, row)
        } else {
            let prefix = &words[..=typed.len()];
            let followers: Vec<&str> = VERBS
                .iter()
                .filter_map(|other| {
                    let words: Vec<&str> = other.words.split(' ').collect();
                    (words.len() > prefix.len() && words[..prefix.len()] == *prefix)
                        .then(|| words[prefix.len()])
                })
                .collect();
            format!("{next} <{}>", followers.join("|"))
        };
        rows.push((value, Some(description)));
    }
    rows
}

fn find_arg<'a>(command: &'a Command, token: &str) -> Option<&'a Arg> {
    if let Some(long) = token.strip_prefix("--") {
        return command
            .get_arguments()
            .find(|arg| arg.get_long() == Some(long));
    }
    let mut shorts = token.strip_prefix('-')?.chars();
    match (shorts.next(), shorts.next()) {
        (Some(short), None) => command
            .get_arguments()
            .find(|arg| arg.get_short() == Some(short)),
        _ => None,
    }
}

fn takes_values(arg: &Arg) -> bool {
    arg.get_action().takes_values()
}

fn flag_values(command: &Command, flag: &str, typed: &str) -> Vec<(String, Option<String>)> {
    let Some(completer) = find_arg(command, flag).and_then(|arg| arg.get::<ArgValueCompleter>())
    else {
        return Vec::new();
    };
    completer
        .complete(OsStr::new(typed))
        .into_iter()
        .filter(|candidate| !candidate.is_hide_set())
        .map(candidate_row)
        .collect()
}

fn candidate_row(candidate: CompletionCandidate) -> (String, Option<String>) {
    (
        candidate.get_value().to_string_lossy().into_owned(),
        candidate.get_help().map(ToString::to_string),
    )
}

/// The flags a run takes, then `--help`: the flags clap accepts beside
/// `--run` and a prompt that need no other flag given alone, or are named
/// in `run_flags`. Acceptance alone is not enough, as clap waives a
/// requirement that conflicts with a flag given: `--run --run-lines 3`
/// parses.
fn flags(command: &mut Command, run_flags: &[String]) -> Vec<(String, Option<String>)> {
    let base: Vec<String> = ["coyote", "--run", "1", "1"]
        .into_iter()
        .map(str::to_string)
        .collect();
    let alone = &base[..1];
    let candidates: Vec<Arg> = command
        .get_arguments()
        .filter(|arg| {
            !arg.is_hide_set()
                && arg.get_long().is_some()
                && !matches!(arg.get_id().as_str(), "help" | "version")
        })
        .cloned()
        .collect();
    let mut rows: Vec<(String, Option<String>)> = candidates
        .iter()
        .filter(|arg| {
            let named = arg
                .get_long()
                .is_some_and(|long| run_flags.contains(&format!("--{long}")));
            (named || !requires_another(command, with_arg(alone, arg)))
                && accepted(command, with_arg(&base, arg))
        })
        .filter_map(flag_row)
        .collect();
    rows.extend(
        command
            .get_arguments()
            .find(|arg| arg.get_id() == "help")
            .and_then(flag_row),
    );
    rows
}

/// `args` with `arg` and a value for it right after the program name, since
/// the prompt swallows every word from its first on. The value is one `arg`
/// accepts where clap knows its values, as clap checks values before
/// conflicts.
fn with_arg(args: &[String], arg: &Arg) -> Vec<String> {
    let (program, rest) = args
        .split_first()
        .expect("a command line names its program");
    let mut argv = vec![program.clone()];
    argv.extend(arg.get_long().map(|long| format!("--{long}")));
    if takes_values(arg) {
        let value = arg
            .get_possible_values()
            .first()
            .map_or_else(|| "1".to_string(), |value| value.get_name().to_string());
        let count = arg
            .get_num_args()
            .map_or(1, |range| range.min_values().max(1));
        argv.extend(std::iter::repeat_n(value, count));
    }
    argv.extend_from_slice(rest);
    argv
}

/// False when clap rejects `argv` for a conflict or a missing requirement.
fn accepted(command: &mut Command, argv: Vec<String>) -> bool {
    match command.try_get_matches_from_mut(argv) {
        Ok(_) => true,
        Err(err) => !matches!(
            err.kind(),
            ErrorKind::ArgumentConflict | ErrorKind::MissingRequiredArgument
        ),
    }
}

fn requires_another(command: &mut Command, argv: Vec<String>) -> bool {
    command
        .try_get_matches_from_mut(argv)
        .is_err_and(|err| err.kind() == ErrorKind::MissingRequiredArgument)
}

fn flag_row(arg: &Arg) -> Option<(String, Option<String>)> {
    let long = arg.get_long()?;
    Some((format!("--{long}"), arg.get_help().map(ToString::to_string)))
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
        Parsed::Usage(row, reason) => {
            if let Some(reason) = reason {
                err_text(&reason);
            }
            err_text(&usage_line(row));
        }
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
            Parsed::Usage(row, _) => row.verb,
            _ => panic!("`.runs {args}` is not a usage error"),
        }
    }

    /// The action `.runs <args>` asks for, then the one `coyote runs <args>`
    /// asks for.
    fn repl_and_cli_actions(args: &str) -> [RunsAction; 2] {
        let mut argv = vec!["coyote".to_string(), "runs".to_string()];
        argv.extend(shell_words::split(args).unwrap());
        let cli = Cli::try_parse_from(argv)
            .unwrap()
            .desugar_command()
            .unwrap();
        let cli_action = RunsAction::from_cli(&cli)
            .unwrap()
            .unwrap_or_else(|| panic!("`coyote runs {args}` asks for no action"));
        [action(args), cli_action]
    }

    fn ids(ids: &[u64]) -> Vec<RunId> {
        ids.iter().copied().map(RunId).collect()
    }

    async fn printed(paths: &RunsPaths, tui: bool, args: &str) -> Vec<(Stream, String)> {
        let _capture = capture::install();
        run_with(paths, tui, args).await;
        capture::lines()
    }

    /// Where run `id` logs, as `.runs show` reports it.
    #[cfg(unix)]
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
            action("install-daemon"),
            RunsAction::InstallDaemon
        ));
        assert!(matches!(
            action("uninstall-daemon"),
            RunsAction::UninstallDaemon
        ));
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
    fn each_verb_reads_as_coyote_runs_reads_it() {
        let all = |args: &str, check: fn(&RunsAction) -> bool| {
            for (surface, action) in ["repl", "cli"].iter().zip(repl_and_cli_actions(args)) {
                assert!(check(&action), "{surface}: {args}");
            }
        };
        all("list", |a| {
            matches!(
                a,
                RunsAction::List {
                    group: None,
                    all: false
                }
            )
        });
        all(
            "list --group reviews --all",
            |a| matches!(a, RunsAction::List { group: Some(group), all: true } if group == "reviews"),
        );
        all("show 5", |a| matches!(a, RunsAction::Show(RunId(5))));
        all("log 5 --lines 10", |a| {
            matches!(
                a,
                RunsAction::Log {
                    id: RunId(5),
                    lines: Some(10)
                }
            )
        });
        all("log 5 --follow", |a| {
            matches!(a, RunsAction::Follow(RunId(5)))
        });
        all("follow 5", |a| matches!(a, RunsAction::Follow(RunId(5))));
        all(
            "wait 1,2",
            |a| matches!(a, RunsAction::Wait { ids: waited, group: None } if *waited == ids(&[1, 2])),
        );
        all(
            "start 3 4",
            |a| matches!(a, RunsAction::Start { ids: started, group: None } if *started == ids(&[3, 4])),
        );
        all(
            "pause --group reviews",
            |a| matches!(a, RunsAction::Pause { ids: paused, group: Some(group) } if paused.is_empty() && group == "reviews"),
        );
        all(
            "kill --group reviews",
            |a| matches!(a, RunsAction::Kill { ids: killed, group: Some(group) } if killed.is_empty() && group == "reviews"),
        );
        all(
            "kill 3 --group reviews",
            |a| matches!(a, RunsAction::Kill { ids: killed, group: Some(group) } if *killed == ids(&[3]) && group == "reviews"),
        );
        all(
            "rerun 1 2",
            |a| matches!(a, RunsAction::Rerun(rerun) if *rerun == ids(&[1, 2])),
        );
        all(
            "remove 1",
            |a| matches!(a, RunsAction::Remove(removed) if *removed == ids(&[1])),
        );
        all(
            "stash 1",
            |a| matches!(a, RunsAction::Stash(stashed) if *stashed == ids(&[1])),
        );
        all(
            "enqueue 1",
            |a| matches!(a, RunsAction::Enqueue(queued) if *queued == ids(&[1])),
        );
        all("clean", |a| matches!(a, RunsAction::Clean { group: None }));
        all(
            "clean --group reviews",
            |a| matches!(a, RunsAction::Clean { group: Some(group) } if group == "reviews"),
        );
        all("groups", |a| matches!(a, RunsAction::Groups));
        all(
            "group add reviews --parallel 3",
            |a| matches!(a, RunsAction::GroupAdd { name, parallel: 3 } if name == "reviews"),
        );
        all(
            "group remove reviews",
            |a| matches!(a, RunsAction::GroupRemove(name) if name == "reviews"),
        );
        all(
            "group parallel \"code reviews\" 4",
            |a| matches!(a, RunsAction::Parallel { group, parallel: 4 } if group == "code reviews"),
        );
        all(
            "kill --run-group g",
            |a| matches!(a, RunsAction::Kill { ids: killed, group: Some(group) } if killed.is_empty() && group == "g"),
        );
        all("log 1 --run-lines 3", |a| {
            matches!(
                a,
                RunsAction::Log {
                    id: RunId(1),
                    lines: Some(3)
                }
            )
        });
        all(
            "clean --run-group g",
            |a| matches!(a, RunsAction::Clean { group: Some(group) } if group == "g"),
        );
        all(
            "list --run-group g --run-all",
            |a| matches!(a, RunsAction::List { group: Some(group), all: true } if group == "g"),
        );
        all(
            "group add g --run-parallel 2",
            |a| matches!(a, RunsAction::GroupAdd { name, parallel: 2 } if name == "g"),
        );
    }

    #[test]
    fn documented_submit_lines_queue_a_run() {
        let submit = |args: &str| match parse(args) {
            Parsed::Action(RunsAction::Submit(request)) => request,
            _ => panic!("`.runs {args}` did not parse as a submit"),
        };
        let request = submit("submit -a reviewer \"p\"");
        assert_eq!(request.agent.as_deref(), Some("reviewer"));
        assert_eq!(request.prompt.as_deref(), Some("p"));
        let request = submit("submit --run-label x \"p\"");
        assert_eq!(request.label.as_deref(), Some("x"));
        assert_eq!(request.prompt.as_deref(), Some("p"));
    }

    /// The submit `.runs <args>` asks for, then the one `coyote runs <args>`
    /// asks for.
    fn repl_and_cli_submits(args: &str) -> [SubmitRequest; 2] {
        let Parsed::Action(RunsAction::Submit(repl)) = parse(args) else {
            panic!("`.runs {args}` did not parse as a submit");
        };
        let mut argv = vec!["coyote".to_string(), "runs".to_string()];
        argv.extend(shell_words::split(args).unwrap());
        let cli = Cli::try_parse_from(argv)
            .unwrap()
            .desugar_command()
            .unwrap();
        let cli = SubmitRequest::from_desugared(&cli, None).unwrap();
        [*repl, cli]
    }

    #[test]
    fn each_submit_reads_as_coyote_runs_submit_reads_it() {
        let cwd = std::env::temp_dir();
        let scheduled = format!(
            "submit --after 1,2 --delay 2030-01-02T09:00 --env K=V --cwd {} --priority 2 --stashed p",
            shell_words::quote(&cwd.to_string_lossy())
        );
        let lines = [
            "submit p",
            "submit -a reviewer \"p\"",
            "submit --label x p",
            "submit --group g -- -a reviewer p",
            "submit --run-label x p",
            scheduled.as_str(),
        ];
        for args in lines {
            let [repl, cli] = repl_and_cli_submits(args);
            assert_eq!(repl.argv, cli.argv, "argv: {args}");
            assert_eq!(repl.prompt, cli.prompt, "prompt: {args}");
            assert_eq!(repl.agent, cli.agent, "agent: {args}");
            assert_eq!(repl.model, cli.model, "model: {args}");
            assert_eq!(repl.label, cli.label, "label: {args}");
            assert_eq!(repl.group, cli.group, "group: {args}");
            assert_eq!(repl.literal_env, cli.literal_env, "literal_env: {args}");
            assert_eq!(repl.deferred_env, cli.deferred_env, "deferred_env: {args}");
            assert_eq!(repl.cwd, cli.cwd, "cwd: {args}");
            assert_eq!(repl.after, cli.after, "after: {args}");
            assert_eq!(repl.enqueue_at, cli.enqueue_at, "enqueue_at: {args}");
            assert_eq!(repl.stashed, cli.stashed, "stashed: {args}");
            assert_eq!(
                repl.start_immediately, cli.start_immediately,
                "start_immediately: {args}"
            );
            assert_eq!(repl.priority, cli.priority, "priority: {args}");
        }

        let [labelled, _] = repl_and_cli_submits("submit --label x p");
        assert_eq!(labelled.label.as_deref(), Some("x"));
        let [grouped, _] = repl_and_cli_submits("submit --group g -- -a reviewer p");
        assert_eq!(grouped.group, "g");
        assert_eq!(grouped.argv, ["-a", "reviewer", "p"]);
        assert_eq!(grouped.agent.as_deref(), Some("reviewer"));
        let [scheduled, _] = repl_and_cli_submits(&scheduled);
        assert_eq!(scheduled.after, ids(&[1, 2]));
        assert_eq!(
            scheduled.enqueue_at.map(|at| at.naive_local().to_string()),
            Some("2030-01-02 09:00:00".to_string())
        );
        assert_eq!(
            scheduled.literal_env.get("K").map(String::as_str),
            Some("V")
        );
        assert_eq!(scheduled.cwd, cwd);
        assert_eq!(scheduled.priority, 2);
        assert!(scheduled.stashed);
    }

    #[test]
    fn arguments_a_verb_does_not_take_give_its_usage() {
        assert_eq!(usage_of("show"), Verb::Show);
        assert_eq!(usage_of("show abc"), Verb::Show);
        assert_eq!(usage_of("show 5 extra words"), Verb::Show);
        assert_eq!(usage_of("show 5 --run-group reviews"), Verb::Show);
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
                Verb::Help | Verb::Groups | Verb::InstallDaemon | Verb::UninstallDaemon => "",
                Verb::List => "--group reviews --all",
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
    fn usage_lines_are_the_coyote_runs_usage_spelled_as_runs() {
        assert_eq!(
            usage_line(Verb::Kill.row()),
            "Usage: .runs kill [OPTIONS] [ID]..."
        );
        assert_eq!(
            usage_line(Verb::GroupAdd.row()),
            "Usage: .runs group add [OPTIONS] <NAME>"
        );
        assert_eq!(usage_line(Verb::Help.row()), "Usage: .runs help");
        for row in VERBS {
            let usage = usage_line(row);
            assert!(
                usage.starts_with(&format!("Usage: .runs {}", row.words)),
                "{usage}"
            );
            assert!(!usage.contains("coyote"), "{usage}");
        }
    }

    /// What clap prints for `coyote runs <words> --help` at the `.runs`
    /// width, with `.runs` for `coyote runs`.
    fn clap_help(words: &str) -> String {
        let mut root = Cli::command();
        root.build();
        let runs = root.find_subcommand("runs").unwrap();
        let verb = words.split(' ').fold(runs, |command, word| {
            command
                .find_subcommand(word)
                .unwrap_or_else(|| panic!("coyote runs has no command `{words}`"))
        });
        verb.clone()
            .term_width(100)
            .render_help()
            .to_string()
            .replace("coyote runs ", ".runs ")
    }

    #[test]
    fn a_verbs_help_is_the_coyote_runs_help_spelled_as_runs() {
        for row in VERBS.iter().filter(|row| row.verb != Verb::Help) {
            let args = format!("{} --help", row.words);
            let Parsed::VerbHelp(parsed) = parse(&args) else {
                panic!("`.runs {args}` is not a verb's help");
            };
            assert_eq!(parsed.verb, row.verb, "{args}");
            let help = verb_help(parsed);
            assert_eq!(help, clap_help(row.words).trim_end(), "{args}");
            let words: Vec<&str> = help.split_whitespace().collect();
            assert!(!words.join(" ").contains("coyote runs"), "{help}");
        }
        let start = verb_help(Verb::Start.row());
        assert!(
            start.contains("Usage: .runs start [OPTIONS] [ID]..."),
            "{start}"
        );
        let log = verb_help(Verb::Log.row());
        assert!(log.contains("-f, --follow"), "{log}");
        let submit = verb_help(Verb::Submit.row());
        assert!(
            submit.contains(".runs submit --label x -- -a reviewer"),
            "{submit}"
        );
        assert_eq!(
            verb_help(Verb::Help.row()),
            "Usage: .runs help\n  List the .runs commands"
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

    fn failure_of(args: &str) -> String {
        match parse(args) {
            Parsed::Failed(err) => format!("{err:#}"),
            _ => panic!("`.runs {args}` does not fail"),
        }
    }

    #[test]
    fn a_submit_with_no_prompt_says_it_needs_one() {
        for args in ["submit", "submit --label x", "submit --run-label x"] {
            let message = failure_of(args);
            assert!(
                message.contains("--run requires a prompt"),
                "{args}: {message}"
            );
        }
    }

    /// The message line of the refusal `coyote runs submit -- --sandbox p` gives.
    fn cli_sandbox_refusal() -> String {
        let argv = ["coyote", "runs", "submit", "--", "--sandbox", "p"];
        let err = Cli::try_parse_from(argv)
            .unwrap()
            .desugar_command()
            .expect_err("coyote runs refuses a queued sandbox");
        let rendered = err.to_string();
        let first = rendered.lines().next().unwrap();
        first.strip_prefix("error: ").unwrap().to_string()
    }

    #[test]
    fn a_queued_sandbox_is_refused_with_the_message_coyote_runs_gives() {
        let refusal = cli_sandbox_refusal();
        assert!(
            refusal.starts_with("a queued run cannot launch a sandbox"),
            "{refusal}"
        );
        for args in [
            "submit --sandbox p",
            "submit -- --sandbox p",
            "submit --sandbox --sandbox-name n p",
            "submit --sandbox --fresh p",
        ] {
            assert_eq!(failure_of(args), refusal, "{args}");
        }
        // `coyote runs` rejects these for the missing --sandbox they require
        // before it gets to the refusal.
        assert_eq!(usage_of("submit --sandbox-name n p"), Verb::Submit);
        assert_eq!(usage_of("submit --fresh p"), Verb::Submit);
    }

    #[tokio::test]
    #[serial]
    async fn a_queued_sandbox_refusal_prints_as_an_error_line() {
        assert_eq!(
            printed(&no_daemon(), false, "submit --sandbox p").await,
            [err(&format!("error: {}", cli_sandbox_refusal()))]
        );
    }

    #[tokio::test]
    #[serial]
    async fn bare_runs_and_runs_help_print_every_verb_with_its_summary() {
        let paths = no_daemon();
        let bare = printed(&paths, false, "").await;
        assert_eq!(bare, [out(&help_text())]);
        assert_eq!(printed(&paths, false, "help").await, bare);
        assert_eq!(printed(&paths, false, "--help").await, bare);
        let help = help_text();
        let lines: Vec<&str> = help.lines().skip(1).collect();
        let expected = [
            "help",
            "list",
            "show",
            "log",
            "follow",
            "wait",
            "start",
            "pause",
            "kill",
            "rerun",
            "remove",
            "stash",
            "enqueue",
            "clean",
            "install-daemon",
            "uninstall-daemon",
            "groups",
            "group add",
            "group remove",
            "group parallel",
            "submit",
        ];
        assert_eq!(lines.len(), expected.len(), "{help}");
        for (line, words) in lines.iter().zip(expected) {
            assert!(line.starts_with(&format!("  .runs {words} ")), "{line}");
        }
        for (at, about) in [
            (0, "List the .runs commands"),
            (1, "List the runs by group"),
            (3, "Print a run's log"),
            (
                8,
                "Stop runs, or every run of --group, with SIGTERM and then SIGKILL after a grace period",
            ),
        ] {
            assert!(lines[at].ends_with(&format!("  {about}")), "{help}");
        }
    }

    #[tokio::test]
    #[serial]
    async fn a_verbs_help_flag_prints_its_help() {
        let kill = printed(&no_daemon(), false, "kill --help").await;
        assert_eq!(kill, [out(&verb_help(Verb::Kill.row()))]);
        assert!(
            kill[0].1.contains("Usage: .runs kill [OPTIONS] [ID]..."),
            "{kill:?}"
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
        assert!(
            usage.starts_with("Usage: .runs <help|list|show|log|"),
            "{usage}"
        );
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
    async fn a_clap_error_becomes_its_reason_and_the_verbs_usage_line() {
        let show = "Usage: .runs show [OPTIONS] <ID>";
        let kill = "Usage: .runs kill [OPTIONS] [ID]...";
        for (line, reason, usage) in [
            (
                "show abc",
                "invalid value 'abc' for '<ID>': invalid digit found in string",
                show,
            ),
            (
                "show",
                "the following required arguments were not provided: <ID>",
                show,
            ),
            ("kill --bogus", "unexpected argument '--bogus' found", kill),
            (
                "kill abc",
                "invalid value 'abc' for '[ID]...': invalid digit found in string",
                kill,
            ),
            (
                "list --bogus",
                "unexpected argument '--bogus' found",
                "Usage: .runs list [OPTIONS]",
            ),
            (
                "group add x --parallel abc",
                "invalid value 'abc' for '--parallel <N>': invalid digit found in string",
                "Usage: .runs group add [OPTIONS] <NAME>",
            ),
        ] {
            assert_eq!(
                printed(&no_daemon(), false, line).await,
                [err(reason), err(usage)],
                "{line}"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn help_asked_for_after_arguments_prints_the_usage_line_alone() {
        assert_eq!(
            printed(&no_daemon(), false, "kill 3 --help").await,
            [err("Usage: .runs kill [OPTIONS] [ID]...")]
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
    async fn a_worker_run_prints_its_tag_as_the_flags_print_it() {
        use crate::runs::records::{self, RunMeta, WorkerRunTag};
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "1")]).await;
        let paths = daemon.paths();
        let meta = RunMeta {
            label: Some("work:dev 7f3a9c01".to_string()),
            prompt: Some("peer task text".to_string()),
            worker: Some(WorkerRunTag {
                task: "task-7".to_string(),
                requester_label: "al\u{1b}[31mice\u{7}".to_string(),
            }),
            ..RunMeta::default()
        };
        records::write_meta(paths, RunId(1), &meta).unwrap();

        for (args, flags) in [
            ("list", &["--list-runs"][..]),
            ("show 1", &["--run-show", "1"]),
        ] {
            let repl = printed(paths, false, args).await;
            let tui = printed(paths, true, args).await;
            let text: String = repl.iter().map(|(_, line)| line.as_str()).collect();

            assert!(text.contains("worker · al[31mice · task task-7"), "{text}");
            assert!(!text.contains("peer task text"), "{text}");
            assert!(!text.contains(['\u{1b}', '\u{7}']), "{text:?}");
            assert_eq!(repl, cli_printed(paths, flags).await);
            assert_eq!(tui[..tui.len() - 1], repl[..]);
        }
        let listed = printed(paths, false, "list").await;
        assert!(
            listed[0].1.starts_with("default (al[31mice)  "),
            "{listed:?}"
        );
        let groups = printed(paths, false, "groups").await;
        let text: String = groups.iter().map(|(_, line)| line.as_str()).collect();
        assert!(text.contains("default (al[31mice)  "), "{text}");
        assert_eq!(groups, cli_printed(paths, &["--list-run-groups"]).await);
        for action in [
            RunsAction::List {
                group: None,
                all: false,
            },
            RunsAction::Show(RunId(1)),
        ] {
            let report = actions::perform(paths, action).await.unwrap();
            let json = report.json().expect("the report has data");

            assert!(json.contains("\"prompt\":null"), "{json}");
            assert!(!json.contains("peer task text"), "{json}");
        }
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

    fn row(value: &str, description: &str) -> (String, Option<String>) {
        (value.to_string(), Some(description.to_string()))
    }

    fn values(rows: Vec<(String, Option<String>)>) -> Vec<String> {
        rows.into_iter().map(|(value, _)| value).collect()
    }

    /// Puts the TUI up with run 1 (queued, labelled), run 2 (finished) and
    /// the groups `default` and `reviews`, which completion then reads.
    fn tui_with_runs() -> crate::tui::OwnerGuard {
        use crate::runs::model::test_support::record;
        use crate::runs::model::{GroupStatus, RunGroup, RunRecord, RunStatus, RunsSnapshot};
        let guard = crate::tui::OwnerGuard::tui_for_test();
        let group = |name: &str| RunGroup {
            name: name.to_string(),
            status: GroupStatus::Running,
            parallel: 1,
        };
        crate::runs::completion::cache_snapshot(RunsSnapshot {
            groups: vec![group("default"), group("reviews")],
            runs: vec![
                RunRecord {
                    label: Some("nightly review".to_string()),
                    ..record(1, "reviews", RunStatus::Queued)
                },
                RunRecord {
                    prompt: Some("summarise the logs".to_string()),
                    ..record(2, "default", RunStatus::Success)
                },
            ],
        });
        guard
    }

    #[test]
    fn the_first_word_offers_every_verb_once_and_group_once() {
        let offered = completions(&[""]);

        let runs = runs_command();
        let mut expected: Vec<(String, Option<String>)> = VERBS
            .iter()
            .filter(|row| !row.words.contains(' '))
            .map(|verb| row(&format!("{} ", verb.words), &verb_about(runs, verb)))
            .collect();
        let group_at = VERBS
            .iter()
            .position(|row| row.words.starts_with("group "))
            .unwrap();
        expected.insert(group_at, row("group ", "group <add|remove|parallel>"));
        assert_eq!(offered, expected);
        assert!(offered.contains(&row("help ", "List the .runs commands")));
        assert!(offered.contains(&row(
            "kill ",
            "Stop runs, or every run of --group, with SIGTERM and then SIGKILL after a grace period"
        )));
    }

    #[test]
    fn after_group_the_group_verbs_are_offered_with_their_summaries() {
        assert_eq!(
            completions(&["group", ""]),
            [
                row("add ", "Create a run group"),
                row("remove ", "Delete an empty run group"),
                row("parallel ", "Set how many runs of a group start at once"),
            ]
        );
        assert!(completions(&["frobnicate", ""]).is_empty());
        assert!(completions(&["help", ""]).is_empty());
    }

    #[test]
    fn a_verbs_options_are_the_ones_clap_declares_by_their_short_names() {
        let flags = |words: &[&str]| {
            let offered: Vec<Vec<String>> = ["-", "--"]
                .into_iter()
                .map(|typed| {
                    let mut args = words.to_vec();
                    args.push(typed);
                    values(completions(&args))
                })
                .collect();
            assert_eq!(offered[0], offered[1], "{words:?}");
            offered[1].clone()
        };
        for verb in ["kill", "wait", "start", "pause"] {
            let options = ["--group", "--json", "--help"];
            assert_eq!(flags(&[verb]), options, "{verb}");
            assert_eq!(flags(&[verb, "3"]), options, "{verb}");
        }
        assert_eq!(flags(&["clean"]), ["--group", "--json", "--help"]);
        assert_eq!(flags(&["list"]), ["--group", "--all", "--json", "--help"]);
        assert_eq!(flags(&["log", "3"]), ["--lines", "--follow", "--help"]);
        assert_eq!(
            flags(&["group", "add", "reviews"]),
            ["--parallel", "--help"]
        );
        for verb in [
            &["show"][..],
            &["rerun"],
            &["remove"],
            &["stash"],
            &["enqueue"],
            &["groups"],
        ] {
            assert_eq!(flags(verb), ["--json", "--help"], "{verb:?}");
        }
        for verb in [
            &["follow"][..],
            &["group", "remove"],
            &["group", "parallel"],
        ] {
            assert_eq!(flags(verb), ["--help"], "{verb:?}");
        }
        let kill = completions(&["kill", "--"]);
        assert_eq!(kill[0].1.as_deref(), Some("The run group to act on"));
    }

    #[test]
    fn submit_offers_every_flag_a_run_takes_and_no_action_flag() {
        let offered = values(completions(&["submit", "--"]));
        let mut command = Cli::command();
        command.build();
        let runs_actions: Vec<String> = command
            .get_groups()
            .find(|group| group.get_id() == "runs-action")
            .unwrap()
            .get_args()
            .map(|id| id.to_string())
            .collect();

        for flag in [
            "--model",
            "--role",
            "--agent",
            "--session",
            "--rag",
            "--macro",
            "--label",
            "--group",
            "--after",
            "--delay",
            "--stashed",
            "--immediate",
            "--env",
            "--cwd",
            "--priority",
            "--json",
            "--help",
        ] {
            assert!(offered.contains(&flag.to_string()), "{flag}: {offered:?}");
        }
        assert!(
            !offered.iter().any(|flag| flag.starts_with("--run")),
            "{offered:?}"
        );
        for flag in [
            "--run",
            "--run-kill",
            "--list-runs",
            "--run-parallel",
            "--run-lines",
            "--run-all",
            "--headless",
            "--tui",
            "--repl",
            "--version",
        ] {
            assert!(!offered.contains(&flag.to_string()), "{flag}: {offered:?}");
        }
        for arg in command.get_arguments() {
            let Some(long) = arg.get_long() else {
                continue;
            };
            let shown = offered.contains(&format!("--{long}"));
            let action = runs_actions.contains(&arg.get_id().to_string());
            assert!(
                !(shown && (arg.is_hide_set() || arg.is_exclusive_set() || action)),
                "--{long}"
            );
        }
        assert_eq!(offered.iter().filter(|flag| *flag == "--help").count(), 1);
        assert_eq!(offered.iter().filter(|flag| *flag == "--json").count(), 1);
    }

    #[test]
    fn a_submit_invocation_completes_as_the_flat_command_line() {
        let in_invocation = values(completions(&["submit", "-m", "x", "--"]));
        for flag in ["--model", "--run-group", "--run-label", "--help"] {
            assert!(
                in_invocation.contains(&flag.to_string()),
                "{flag}: {in_invocation:?}"
            );
        }
        assert!(!in_invocation.contains(&"--group".to_string()));
        assert_eq!(
            in_invocation
                .iter()
                .filter(|flag| *flag == "--help")
                .count(),
            1
        );

        let command = Cli::command();
        let agent = command
            .get_arguments()
            .find(|arg| arg.get_id() == "agent")
            .and_then(|arg| arg.get::<ArgValueCompleter>())
            .unwrap();
        let agents: Vec<(String, Option<String>)> = agent
            .complete(OsStr::new(""))
            .into_iter()
            .filter(|candidate| !candidate.is_hide_set())
            .map(candidate_row)
            .collect();
        assert_eq!(completions(&["submit", "-a", ""]), agents);
        assert_eq!(
            completions(&["submit", "--label", "x", "--", "-a", ""]),
            agents
        );
    }

    #[test]
    #[serial]
    fn an_attached_run_flag_value_completes_as_the_spaced_one_does() {
        // The process-wide model list is seeded with no chat model before
        // these tests run, so a role stands in for a model here.
        let _guard = crate::testing::TestConfigDirGuard::new("repl-runs-attached");
        std::fs::create_dir_all(crate::config::paths::roles_dir()).unwrap();
        std::fs::write(crate::config::paths::role_file("reviewer"), "Review.\n").unwrap();

        let spaced = completions(&["submit", "p", "--role", "rev"]);
        assert!(!spaced.is_empty());
        assert_eq!(completions(&["submit", "--role", "rev"]), spaced);
        let attached: Vec<(String, Option<String>)> = spaced
            .into_iter()
            .map(|(value, help)| (format!("--role={value}"), help))
            .collect();
        assert_eq!(completions(&["submit", "--role=rev"]), attached);
        assert_eq!(completions(&["submit", "p", "--role=rev"]), attached);
    }

    #[test]
    #[serial]
    fn ids_complete_by_verb_with_what_each_run_is_about() {
        let _tui = tui_with_runs();
        let unfinished = [row("1", "nightly review")];
        let every = [row("1", "nightly review"), row("2", "summarise the logs")];

        for verb in ["kill", "pause", "start", "wait", "stash", "enqueue"] {
            assert_eq!(completions(&[verb, ""]), unfinished, "{verb}");
            assert_eq!(completions(&[verb, "1", ""]), unfinished, "{verb}");
        }
        for verb in ["show", "log", "follow", "rerun", "remove"] {
            assert_eq!(completions(&[verb, ""]), every, "{verb}");
        }
        assert!(completions(&["log", "1", "--lines", ""]).is_empty());
        assert!(completions(&["log", "1", "--run-lines", ""]).is_empty());
        assert!(completions(&["clean", ""]).is_empty());
        assert!(completions(&["group", "add", ""]).is_empty());
        assert!(completions(&["submit", ""]).is_empty());
        assert!(completions(&["help", ""]).is_empty());
        assert!(completions(&["frobnicate", ""]).is_empty());
    }

    #[test]
    #[serial]
    fn group_names_complete_after_the_group_flag_and_for_group_verbs() {
        let _tui = tui_with_runs();
        let groups = ["default", "reviews"];

        for verb in ["kill", "wait", "start", "pause", "clean", "list"] {
            for flag in ["--group", "--run-group"] {
                assert_eq!(
                    values(completions(&[verb, flag, ""])),
                    groups,
                    "{verb} {flag}"
                );
            }
        }
        for args in [
            &["kill", "1", "--group", ""][..],
            &["kill", "1", "--run-group", ""],
            &["submit", "--group", ""],
            &["submit", "--run-group", ""],
            &["submit", "--label", "x", "--run-group", ""],
            &["submit", "-m", "x", "--run-group", ""],
            &["group", "remove", ""],
            &["group", "parallel", ""],
        ] {
            assert_eq!(values(completions(args)), groups, "{args:?}");
        }
        assert_eq!(
            values(completions(&["kill", "--run-group", "rev"])),
            ["reviews"]
        );
        assert_eq!(
            values(completions(&["kill", "--group=rev"])),
            ["--group=reviews"]
        );
        assert_eq!(
            values(completions(&["kill", "--run-group=rev"])),
            ["--run-group=reviews"]
        );
        for flag in ["--group", "--run-group"] {
            assert_eq!(
                values(completions(&["submit", &format!("{flag}=rev")])),
                [format!("{flag}=reviews")]
            );
        }
    }

    #[test]
    #[serial]
    fn with_no_daemon_nothing_is_offered_and_no_daemon_starts() {
        let dir = TempDir::new("repl-runs-completion");
        let _cache =
            crate::testing::EnvVarGuard::set(crate::utils::get_env_name("cache_dir"), &dir.path);

        assert!(completions(&["kill", ""]).is_empty());
        assert!(completions(&["show", ""]).is_empty());
        assert!(completions(&["kill", "--group", ""]).is_empty());
        assert!(completions(&["kill", "--run-group", ""]).is_empty());
        assert!(!completions(&[""]).is_empty());

        assert!(!RunsPaths::under(&dir.path).dir().exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[serial]
    async fn a_serving_daemon_answers_completion() {
        let daemon = TestDaemon::start().await;
        daemon.add_stashed(&[("COYOTE_RUN_ID", "4")]).await;
        let cache_dir = daemon.paths().dir().parent().unwrap().to_path_buf();
        let _cache =
            crate::testing::EnvVarGuard::set(crate::utils::get_env_name("cache_dir"), &cache_dir);

        assert_eq!(values(completions(&["kill", ""])), ["4"]);
        assert_eq!(values(completions(&["kill", "--group", ""])), ["default"]);
        assert_eq!(
            values(completions(&["kill", "--run-group", ""])),
            ["default"]
        );
    }

    /// Tab on any `.runs` line, however malformed, offers something or
    /// nothing and never takes the REPL down; the `=` spellings of the group
    /// options complete to group names as the spaced spellings do.
    #[test]
    #[serial]
    fn tab_on_odd_runs_lines_never_panics() {
        let _tui = tui_with_runs();
        let lines: &[&[&str]] = &[
            &[""],
            &["-"],
            &["--"],
            &["--help", ""],
            &["kill", "--", ""],
            &["kill", "--", "-"],
            &["kill", "--bogus", ""],
            &["kill", "--bogus", "-"],
            &["kill", "-x"],
            &["kill", "--json", "-"],
            &["kill", "--group", "--"],
            &["kill", "--group", "reviews", ""],
            &["kill", "--group", "reviews", "-"],
            &["kill", "1", "2", "3", ""],
            &["kill", "--group="],
            &["kill", "--run-group="],
            &["kill", "\u{e9}"],
            &["list", "--all", "-"],
            &["list", "--group=", "-"],
            &["list", "--run-all", "-"],
            &["log", "1", "--run-follow", "-"],
            &["log", "--lines", "x", ""],
            &["group", "add", "x", "--run-parallel", ""],
            &["group", "add", "x", "--parallel=", ""],
            &["group", "help", ""],
            &["group", "nope", "-"],
            &["help", "kill", ""],
            &["help", "-"],
            &["submit", "-"],
            &["submit", "--", ""],
            &["submit", "--", "--"],
            &["submit", "--", "--model", ""],
            &["submit", "--run-group="],
            &["submit", "--group", "x", "--label", ""],
            &["submit", "--bogus", "-"],
            &["submit", "prompt", "words", "-"],
            &["submit", "-m", ""],
            &["submit", "-m", "x", "-a", "y", "--", "-"],
            &["submit", "--json", "--json", "-"],
            &["groups", "--json", "-"],
        ];
        for line in lines {
            let offered = std::panic::catch_unwind(|| completions(line));
            let offered = offered.unwrap_or_else(|_| panic!("Tab on .runs {line:?} panicked"));
            assert!(
                offered.iter().all(|(value, _)| !value.is_empty()),
                "{line:?}: {offered:?}"
            );
        }
        assert_eq!(
            values(completions(&["kill", "--group="])),
            ["--group=default", "--group=reviews"]
        );
        assert_eq!(
            values(completions(&["list", "--run-group="])),
            ["--run-group=default", "--run-group=reviews"]
        );
        assert!(
            !values(completions(&["kill", "--group", "--"])).contains(&"1".to_string()),
            "a flag being typed after --group is never a run id"
        );
    }
}
