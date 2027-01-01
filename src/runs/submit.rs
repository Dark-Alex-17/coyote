//! Turning an invocation into a run: the stored arguments, environment and
//! input, and the request that queues it.

use super::model::{RunEnv, RunId};
use super::records::{RunMeta, WorkerRunTag};
use crate::cli::{Cli, RUNS_HELP_HEADING};
use crate::config::Config;
use crate::sandbox::SANDBOX_ENV_FLAG;
use crate::utils::{glob_matches, is_url, resolve_home_dir};
use anyhow::{Context, Result, anyhow, bail};
use chrono::{
    DateTime, Days, FixedOffset, Local, MappedLocalTime, NaiveDateTime, NaiveTime, Offset,
    TimeDelta, TimeZone,
};
use clap::builder::ValueRange;
use clap::error::ErrorKind;
use clap::{Arg, Command, CommandFactory, Parser};
use is_terminal::IsTerminal;
use path_absolutize::Absolutize;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::io::{self, Read};
use std::iter::Peekable;
use std::path::{Path, PathBuf};

pub(crate) const DEFAULT_GROUP: &str = "default";
const JSON_ARG: &str = "json";
const FILE_ARG: &str = "file";
const DEFERRED_SOURCES: [&str; 2] = ["cmd:", "vault:"];
const MISSING_PROMPT: &str = "--run requires a prompt argument; REPL mode is not supported";

/// The submitter's environment as a run keeps it. Only `stored` holds
/// values; it goes to the engine and nowhere else.
#[derive(Default)]
pub(crate) struct CapturedEnv {
    pub(crate) stored: BTreeMap<String, String>,
    /// Names dropped by `runs.env.exclude`, sorted.
    pub(crate) excluded_names: Vec<String>,
}

/// The current process environment minus the names matching a
/// `runs.env.exclude` glob. Inside a sandbox everything is kept. The engine
/// holds env as strings, so a variable that is not UTF-8 is left out.
pub(crate) fn capture_env(config: &Config) -> CapturedEnv {
    let vars = std::env::vars_os()
        .filter_map(|(name, value)| Some((name.into_string().ok()?, value.into_string().ok()?)));
    filter_env(
        vars,
        &config.runs.env.exclude,
        std::env::var_os(SANDBOX_ENV_FLAG).is_some(),
    )
}

fn filter_env(
    vars: impl IntoIterator<Item = (String, String)>,
    exclude: &[String],
    sandboxed: bool,
) -> CapturedEnv {
    let mut captured = CapturedEnv::default();
    for (name, value) in vars {
        if !sandboxed && exclude.iter().any(|pattern| glob_matches(pattern, &name)) {
            captured.excluded_names.push(name);
        } else {
            captured.stored.insert(name, value);
        }
    }
    captured.excluded_names.sort();
    captured
}

/// Where a run's environment starts before `literal_env` is laid over it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum EnvBase {
    #[default]
    Submitter,
    /// The run does not inherit the submitter's environment; only
    /// `literal_env` and the deferred entries reach it.
    Empty,
}

impl EnvBase {
    pub(crate) fn is_submitter(&self) -> bool {
        *self == Self::Submitter
    }
}

/// A run to queue, everything but the submitter's environment, which is
/// captured when the run is queued.
pub(crate) struct SubmitRequest {
    /// The invocation without the run flags and `--json`, with `-f` paths
    /// made absolute.
    pub(crate) argv: Vec<String>,
    pub(crate) prompt: Option<String>,
    pub(crate) agent: Option<String>,
    pub(crate) model: Option<String>,
    pub(crate) cwd: PathBuf,
    pub(crate) group: String,
    pub(crate) label: Option<String>,
    pub(crate) priority: i32,
    pub(crate) after: Vec<RunId>,
    pub(crate) enqueue_at: Option<DateTime<Local>>,
    pub(crate) stashed: bool,
    pub(crate) start_immediately: bool,
    pub(crate) env_base: EnvBase,
    /// `--run-env` values given as is. They reach the engine and are never
    /// written to the run's record.
    pub(crate) literal_env: BTreeMap<String, String>,
    /// `NAME=cmd:...` and `NAME=vault:...` specs, resolved when the run
    /// starts.
    pub(crate) deferred_env: Vec<String>,
    pub(crate) stdin: Option<Vec<u8>>,
    pub(crate) worker: Option<WorkerRunTag>,
}

impl SubmitRequest {
    /// The submit `coyote --run` asks for, from this process's arguments,
    /// its working directory and the input piped to it. A `coyote runs
    /// submit` is read from the flat arguments it was translated to, so the
    /// subcommand's own words are never stored.
    pub(crate) fn from_cli(cli: &Cli) -> Result<Self> {
        if cli.desugared_args.is_some() {
            return Self::from_desugared(cli, piped_stdin()?);
        }
        let args = std::env::args_os()
            .skip(1)
            .map(|arg| {
                arg.into_string()
                    .map_err(|arg| anyhow!("The argument {arg:?} is not UTF-8"))
            })
            .collect::<Result<Vec<_>>>()?;
        let cwd = std::env::current_dir().context("Failed to read the current directory")?;
        Self::new(cli, &args, piped_stdin()?, &cwd, Local::now())
    }

    /// The submit a desugared `coyote runs submit` asks for, read from the
    /// flat `--run` arguments it was translated to.
    pub(crate) fn from_desugared(cli: &Cli, stdin: Option<Vec<u8>>) -> Result<Self> {
        let Some(args) = &cli.desugared_args else {
            bail!("The command line was not translated from a coyote subcommand");
        };
        let cwd = std::env::current_dir().context("Failed to read the current directory")?;
        Self::new(cli, args, stdin, &cwd, Local::now())
    }

    /// The submit `coyote runs submit <args>` asks for. A missing invocation
    /// fails as a submit with no prompt does; other parse errors stay
    /// `clap::Error`s.
    pub(crate) fn from_submit_args(args: &[String]) -> Result<Self> {
        let argv = ["coyote", "runs", "submit"]
            .into_iter()
            .map(str::to_string)
            .chain(args.iter().cloned());
        let cli = match Cli::try_parse_from(argv) {
            Ok(cli) => cli.desugar_command()?,
            Err(err) if err.kind() == ErrorKind::MissingRequiredArgument => bail!(MISSING_PROMPT),
            Err(err) => return Err(err.into()),
        };
        Self::from_desugared(&cli, None)
    }

    /// A fresh submit of a stored run, with no delay; `--run-env` values
    /// given as is were never stored.
    pub(crate) fn from_meta(meta: &RunMeta, stdin: Option<Vec<u8>>) -> Self {
        Self {
            argv: meta.argv.clone(),
            prompt: meta.prompt.clone(),
            agent: meta.agent.clone(),
            model: meta.model.clone(),
            cwd: meta.cwd.clone(),
            group: DEFAULT_GROUP.to_string(),
            label: meta.label.clone(),
            priority: meta.priority,
            after: meta.after.clone(),
            enqueue_at: None,
            stashed: false,
            start_immediately: false,
            env_base: meta.env_base,
            literal_env: BTreeMap::new(),
            deferred_env: meta.env.deferred.clone(),
            stdin,
            worker: meta.worker.clone(),
        }
    }

    /// `args` is the invocation `cli` was parsed from, without the program
    /// name; `cwd` resolves relative paths.
    fn new(
        cli: &Cli,
        args: &[String],
        stdin: Option<Vec<u8>>,
        cwd: &Path,
        now: DateTime<Local>,
    ) -> Result<Self> {
        if cli.prompt_args().is_empty() && cli.file.is_empty() && stdin.is_none() {
            bail!(MISSING_PROMPT);
        }
        let (literal_env, deferred_env) = parse_run_env(&cli.run_env)?;
        let run_cwd = match &cli.run_cwd {
            Some(dir) => {
                let dir = absolute(dir, cwd);
                if !dir.is_dir() {
                    bail!("--run-cwd '{}' is not a directory", dir.display());
                }
                dir
            }
            None => cwd.to_path_buf(),
        };
        Ok(Self {
            argv: stored_argv(args, cwd),
            prompt: (!cli.prompt_args().is_empty()).then(|| cli.prompt_args().join(" ")),
            agent: cli.agent.clone(),
            model: cli.model.clone(),
            cwd: run_cwd,
            group: cli
                .run_group
                .clone()
                .unwrap_or_else(|| DEFAULT_GROUP.to_string()),
            label: cli.run_label.clone(),
            priority: cli.run_priority.unwrap_or_default(),
            after: cli.run_after.iter().copied().map(RunId).collect(),
            enqueue_at: cli
                .run_delay
                .as_deref()
                .map(|delay| parse_delay(delay, now))
                .transpose()?,
            stashed: cli.run_stashed,
            start_immediately: cli.run_immediate,
            env_base: EnvBase::Submitter,
            literal_env,
            deferred_env,
            stdin,
            worker: None,
        })
    }

    pub(crate) fn meta(&self, captured: &CapturedEnv) -> RunMeta {
        RunMeta {
            agent: self.agent.clone(),
            model: self.model.clone(),
            prompt: self.prompt.clone(),
            argv: self.argv.clone(),
            cwd: self.cwd.clone(),
            label: self.label.clone(),
            after: self.after.clone(),
            rerun_of: None,
            priority: self.priority,
            env: RunEnv {
                inherited: captured.stored.len(),
                excluded: captured.excluded_names.clone(),
                deferred: self.deferred_env.clone(),
                literal_names: match self.env_base {
                    EnvBase::Submitter => Vec::new(),
                    EnvBase::Empty => self.literal_env.keys().cloned().collect(),
                },
            },
            env_base: self.env_base,
            submitter_pid: std::process::id(),
            worker: self.worker.clone(),
        }
    }
}

/// Stdin when it is piped and not empty. A terminal is never read.
fn piped_stdin() -> Result<Option<Vec<u8>>> {
    let mut stdin = io::stdin();
    if stdin.is_terminal() {
        return Ok(None);
    }
    let mut input = Vec::new();
    stdin
        .read_to_end(&mut input)
        .context("Failed to read the piped input")?;
    Ok((!input.is_empty()).then_some(input))
}

/// Splits `--run-env` specs into values given as is and deferred specs.
/// An error never quotes a value.
fn parse_run_env(specs: &[String]) -> Result<(BTreeMap<String, String>, Vec<String>)> {
    let mut literal = BTreeMap::new();
    let mut deferred = Vec::new();
    for spec in specs {
        let Some((name, value)) = spec.split_once('=') else {
            bail!("--run-env '{spec}' is not KEY=VALUE");
        };
        if name.is_empty() {
            bail!("--run-env takes KEY=VALUE; a spec has no KEY");
        }
        if DEFERRED_SOURCES
            .iter()
            .any(|source| value.starts_with(source))
        {
            deferred.push(spec.clone());
        } else {
            literal.insert(name.to_string(), value.to_string());
        }
    }
    Ok((literal, deferred))
}

/// When a run delayed by `spec` starts: `10m`, `2h` from `now`; `22:00` at
/// its next occurrence; `2026-12-15T09:00` in local time.
fn parse_delay<Tz: TimeZone>(spec: &str, now: DateTime<Tz>) -> Result<DateTime<Tz>> {
    if let Some(delay) = parse_duration(spec) {
        return now
            .checked_add_signed(delay)
            .with_context(|| format!("--run-delay '{spec}' is out of range"));
    }
    let zone = now.timezone();
    if let Ok(time) = NaiveTime::parse_from_str(spec, "%H:%M") {
        let today = now.date_naive().and_time(time);
        let at = local_time(spec, &zone, today)?;
        if at > now {
            return Ok(at);
        }
        let tomorrow = today
            .checked_add_days(Days::new(1))
            .with_context(|| format!("--run-delay '{spec}' is out of range"))?;
        return local_time(spec, &zone, tomorrow);
    }
    for format in ["%Y-%m-%dT%H:%M", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(at) = NaiveDateTime::parse_from_str(spec, format) {
            return local_time(spec, &zone, at);
        }
    }
    bail!(
        "--run-delay '{spec}' is neither a duration (10m, 2h) nor a time (22:00, 2026-12-15T09:00)"
    )
}

fn parse_duration(spec: &str) -> Option<TimeDelta> {
    let unit = spec.chars().last()?;
    let amount = i64::from(spec[..spec.len() - unit.len_utf8()].parse::<u32>().ok()?);
    match unit {
        's' => TimeDelta::try_seconds(amount),
        'm' => TimeDelta::try_minutes(amount),
        'h' => TimeDelta::try_hours(amount),
        'd' => TimeDelta::try_days(amount),
        _ => None,
    }
}

/// The earlier of two readings of a time the clocks pass twice. A time the
/// clocks skip is read with the offset in force before the skip, which moves
/// it forward by the skip's length: 02:30 in a 02:00 to 03:00 skip is 03:30.
fn local_time<Tz: TimeZone>(spec: &str, zone: &Tz, at: NaiveDateTime) -> Result<DateTime<Tz>> {
    match zone.from_local_datetime(&at) {
        MappedLocalTime::Single(time) | MappedLocalTime::Ambiguous(time, _) => Ok(time),
        MappedLocalTime::None => {
            let out_of_range = || anyhow!("--run-delay '{spec}' is out of range");
            // Reading `at` with either offset beside the skip lands on the other
            // side of it, so two lookups find both; the skip moves clocks forward,
            // so the earlier offset is the smaller.
            let first = zone.offset_from_utc_datetime(&at).fix();
            let second = at
                .checked_sub_offset(first)
                .map(|utc| zone.offset_from_utc_datetime(&utc).fix())
                .ok_or_else(out_of_range)?;
            let before = std::cmp::min_by_key(first, second, FixedOffset::local_minus_utc);
            let utc = at.checked_sub_offset(before).ok_or_else(out_of_range)?;
            Ok(zone.from_utc_datetime(&utc))
        }
    }
}

fn absolute(path: &Path, cwd: &Path) -> PathBuf {
    path.absolutize_from(cwd)
        .map_or_else(|_| cwd.join(path), |path| path.into_owned())
}

/// `-f`'s value with a local path made absolute. The other kinds keep their
/// meaning anywhere: `%%`, a `` `command` ``, a URL, and `<loader>:...`,
/// whose loader names are longer than a drive letter.
fn absolute_file(value: &str, cwd: &Path) -> String {
    let names_a_loader = value.split_once(':').is_some_and(|(prefix, _)| {
        prefix.len() > 1
            && prefix
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    });
    let command = value.len() > 2 && value.starts_with('`') && value.ends_with('`');
    if value == "%%" || command || is_url(value) || names_a_loader {
        return value.to_string();
    }
    absolute(Path::new(&resolve_home_dir(value)), cwd)
        .display()
        .to_string()
}

fn is_run_flag(arg: &Arg) -> bool {
    arg.get_help_heading() == Some(RUNS_HELP_HEADING) || arg.get_id() == JSON_ARG
}

/// `args` without the run flags and `--json`, with each `-f` path made
/// absolute against `cwd`. Which flags those are, and how many values each
/// takes, is read from the clap definition `args` was parsed with.
/// The prompt accepts values that start with a dash, so clap reads every
/// token from its first word on as prompt, flag-shaped or not.
fn stored_argv(args: &[String], cwd: &Path) -> Vec<String> {
    let mut command = Cli::command();
    command.build();
    let mut argv = Vec::with_capacity(args.len());
    let mut tokens = args.iter().peekable();
    while let Some(token) = tokens.next() {
        let flag = match token.as_str() {
            "--" => None,
            _ => flag_token(&command, token),
        };
        let Some(flag) = flag else {
            argv.push(token.clone());
            argv.extend(tokens.by_ref().cloned());
            break;
        };
        let values = match flag.attached_at {
            Some(_) => Vec::new(),
            None => take_values(flag.arg, &mut tokens),
        };
        if is_run_flag(flag.arg) {
            continue;
        }
        if flag.arg.get_id() == FILE_ARG {
            argv.push(match flag.attached_at {
                Some(at) => format!("{}{}", &token[..at], absolute_file(&token[at..], cwd)),
                None => token.clone(),
            });
            argv.extend(values.iter().map(|value| absolute_file(value, cwd)));
        } else {
            argv.push(token.clone());
            argv.extend(values);
        }
    }
    argv
}

/// A token naming a flag, and where its value starts when the token carries
/// it (`--flag=value`, `-fvalue`).
struct FlagToken<'a> {
    arg: &'a Arg,
    attached_at: Option<usize>,
}

/// `None` for a token clap takes as the prompt: one naming no flag, or a
/// short cluster holding a character that is no short flag.
fn flag_token<'a>(command: &'a Command, token: &str) -> Option<FlagToken<'a>> {
    if let Some(long) = token.strip_prefix("--") {
        let (name, attached_at) = match long.split_once('=') {
            Some((name, _)) => (name, Some(2 + name.len() + 1)),
            None => (long, None),
        };
        let arg = command.get_arguments().find(|arg| {
            arg.get_long() == Some(name)
                || arg
                    .get_all_aliases()
                    .is_some_and(|aliases| aliases.contains(&name))
        })?;
        return Some(FlagToken { arg, attached_at });
    }
    let shorts = token
        .strip_prefix('-')
        .filter(|shorts| !shorts.is_empty())?;
    let short_arg = |short: char| {
        command.get_arguments().find(|arg| {
            arg.get_short() == Some(short)
                || arg
                    .get_all_short_aliases()
                    .is_some_and(|aliases| aliases.contains(&short))
        })
    };
    // Clap reads a cluster holding any unknown short as prompt text, since
    // the prompt positional allows hyphen values, so `-mfake:model` is prompt.
    if shorts.chars().any(|short| short_arg(short).is_none()) {
        return None;
    }
    for (at, short) in shorts.char_indices() {
        let arg = short_arg(short)?;
        let rest = at + short.len_utf8();
        if rest == shorts.len() {
            return Some(FlagToken {
                arg,
                attached_at: None,
            });
        }
        if arg.get_action().takes_values() {
            return Some(FlagToken {
                arg,
                attached_at: Some(1 + rest),
            });
        }
    }
    None
}

/// The values following `arg`'s token. Clap has already accepted the
/// invocation, so the values it requires are taken as they come; optional
/// ones stop at the next flag.
fn take_values<'a>(
    arg: &Arg,
    tokens: &mut Peekable<impl Iterator<Item = &'a String>>,
) -> Vec<String> {
    if !arg.get_action().takes_values() {
        return Vec::new();
    }
    let range = arg.get_num_args().unwrap_or(ValueRange::SINGLE);
    let mut values = Vec::new();
    while values.len() < range.max_values() {
        let Some(next) = tokens.peek() else {
            break;
        };
        let optional = values.len() >= range.min_values();
        if optional && (next.as_str() == "--" || looks_like_flag(arg, next)) {
            break;
        }
        values.extend(tokens.next().cloned());
    }
    values
}

fn looks_like_flag(arg: &Arg, token: &str) -> bool {
    let negative_number = arg.is_allow_negative_numbers_set() && token.parse::<f64>().is_ok();
    token.len() > 1
        && token.starts_with('-')
        && !arg.is_allow_hyphen_values_set()
        && !negative_number
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::RunsEnvConfig;
    use crate::testing::EnvVarGuard;
    use chrono::Timelike;

    const SECRET_NAME: &str = "ANTHROPIC_API_KEY";

    fn vars(names: &[&str]) -> Vec<(String, String)> {
        names
            .iter()
            .map(|name| (name.to_string(), "test-value".to_string()))
            .collect()
    }

    fn stored_names(captured: &CapturedEnv) -> Vec<&str> {
        captured.stored.keys().map(String::as_str).collect()
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| arg.to_string()).collect()
    }

    fn cwd() -> PathBuf {
        if cfg!(windows) {
            PathBuf::from(r"C:\work")
        } else {
            PathBuf::from("/work")
        }
    }

    fn noon() -> DateTime<Local> {
        Local.with_ymd_and_hms(2026, 6, 10, 12, 0, 0).unwrap()
    }

    fn request(args: &[&str], stdin: Option<&[u8]>) -> Result<SubmitRequest> {
        let args = strings(args);
        let mut full = vec!["coyote".to_string()];
        full.extend(args.iter().cloned());
        let cli = Cli::try_parse_from(&full)?;
        SubmitRequest::new(&cli, &args, stdin.map(<[u8]>::to_vec), &cwd(), noon())
    }

    fn argv(args: &[&str]) -> Vec<String> {
        request(args, None).unwrap().argv
    }

    fn prompt_of(argv: &[String]) -> Vec<String> {
        let mut full = vec!["coyote".to_string()];
        full.extend(argv.iter().cloned());
        Cli::try_parse_from(&full).unwrap().prompt_args().to_vec()
    }

    #[test]
    fn the_default_patterns_drop_secret_shaped_names_and_keep_the_rest() {
        let exclude = RunsEnvConfig::default().exclude;

        let captured = filter_env(
            vars(&[
                "PATH",
                "GH_TOKEN",
                "SERVICE_SECRET",
                "SIGNING_KEY",
                "DB_PASSWORD_FILE",
                "CLOUD_CREDENTIALS",
                "HOME",
            ]),
            &exclude,
            false,
        );

        assert_eq!(stored_names(&captured), ["HOME", "PATH"]);
        assert_eq!(
            captured.excluded_names,
            [
                "CLOUD_CREDENTIALS",
                "DB_PASSWORD_FILE",
                "GH_TOKEN",
                "SERVICE_SECRET",
                "SIGNING_KEY",
            ]
        );
    }

    #[test]
    fn a_sandbox_keeps_every_variable() {
        let exclude = RunsEnvConfig::default().exclude;

        let captured = filter_env(vars(&["GH_TOKEN", "PATH"]), &exclude, true);

        assert_eq!(stored_names(&captured), ["GH_TOKEN", "PATH"]);
        assert!(captured.excluded_names.is_empty());
    }

    #[test]
    #[serial_test::serial]
    fn capture_env_drops_an_api_key_by_name_unless_sandboxed_or_unexcluded() {
        let _key = EnvVarGuard::set(SECRET_NAME, "test-value");
        let _kept = EnvVarGuard::set("COYOTE_TEST_CAPTURED", "test-value");
        let defaults = Config::default();
        let keep_all = Config::load_from_str("runs:\n  env:\n    exclude: []\n").unwrap();

        let outside = {
            let _sandbox = EnvVarGuard::unset(SANDBOX_ENV_FLAG);
            (capture_env(&defaults), capture_env(&keep_all))
        };
        let sandboxed = {
            let _sandbox = EnvVarGuard::set(SANDBOX_ENV_FLAG, "1");
            capture_env(&defaults)
        };

        let (excluded, unexcluded) = outside;
        assert!(!excluded.stored.contains_key(SECRET_NAME));
        assert!(excluded.excluded_names.contains(&SECRET_NAME.to_string()));
        assert_eq!(excluded.stored["COYOTE_TEST_CAPTURED"], "test-value");
        assert_eq!(unexcluded.stored[SECRET_NAME], "test-value");
        assert!(unexcluded.excluded_names.is_empty());
        assert_eq!(sandboxed.stored[SECRET_NAME], "test-value");
        assert!(!sandboxed.excluded_names.contains(&SECRET_NAME.to_string()));
    }

    #[test]
    fn the_stored_argv_keeps_a_tricky_prompt_byte_for_byte() {
        let prompts = [
            "say \"hi\"\nthen 'bye'",
            "  leading and trailing spaces  ",
            "tab\there; $HOME `date` \\n stays literal",
            "-starts with a dash",
            "--run-label looks like a flag",
            "unicode: caf\u{e9} \u{1f600}",
        ];
        for prompt in prompts {
            let args = ["--run", "--run-label", "demo", "-a", "probe", prompt];

            let stored = argv(&args);

            assert_eq!(stored, strings(&["-a", "probe", prompt]), "{prompt:?}");
            assert_eq!(prompt_of(&stored), strings(&[prompt]), "{prompt:?}");
        }
    }

    #[test]
    fn every_run_flag_and_json_is_stripped_in_each_spelling() {
        let stored = argv(&[
            "--run-label=-wip",
            "--run",
            "--json",
            "-m",
            "fake:model",
            "--run-group",
            "reviews",
            "--run-after",
            "1,2",
            "--run-after=3",
            "--run-env",
            "A=1",
            "--run-env=GH_TOKEN=cmd:gh auth token",
            "--run-delay",
            "10m",
            "--run-priority",
            "-5",
            "--run-stashed",
            "--agent-variable",
            "pr",
            "812",
            "--run-cwd=/",
            "first",
            "second",
        ]);

        assert_eq!(
            stored,
            strings(&[
                "-m",
                "fake:model",
                "--agent-variable",
                "pr",
                "812",
                "first",
                "second"
            ])
        );
        assert_eq!(prompt_of(&stored), strings(&["first", "second"]));
    }

    #[test]
    fn a_value_that_starts_with_a_dash_stays_with_its_flag() {
        let stored = argv(&[
            "--run",
            "--run-label",
            "-x",
            "--model=-odd",
            "-S",
            "-y prompt",
        ]);

        assert_eq!(stored, strings(&["--model=-odd", "-S", "-y prompt"]));
        assert_eq!(prompt_of(&stored), strings(&["-y prompt"]));
    }

    #[test]
    fn flags_after_the_first_prompt_word_are_prompt() {
        let stored = argv(&[
            "--run",
            "-a",
            "probe",
            "review",
            "--run-label",
            "x",
            "--json",
        ]);

        assert_eq!(
            stored,
            strings(&["-a", "probe", "review", "--run-label", "x", "--json"])
        );
    }

    #[test]
    fn file_paths_become_absolute_and_other_documents_stay() {
        let stored = argv(&[
            "--run",
            "-f",
            "notes.md",
            "--file=docs/../plan.md",
            "-fsrc",
            "-f",
            "https://example.com/a",
            "-f",
            "%%",
            "-f",
            "`git diff`",
            "-f",
            "jina:https://example.com",
            "go",
        ]);

        let at = |path: &str| cwd().join(path).display().to_string();
        assert_eq!(
            stored,
            vec![
                "-f".to_string(),
                at("notes.md"),
                format!("--file={}", at("plan.md")),
                format!("-f{}", at("src")),
                "-f".to_string(),
                "https://example.com/a".to_string(),
                "-f".to_string(),
                "%%".to_string(),
                "-f".to_string(),
                "`git diff`".to_string(),
                "-f".to_string(),
                "jina:https://example.com".to_string(),
                "go".to_string(),
            ]
        );
    }

    #[test]
    fn a_short_cluster_clap_reads_as_prompt_starts_the_stored_prompt() {
        for prompt in [
            strings(&["-fnotes.md", "go"]),
            strings(&["-mfake:model", "--run-group", "g", "hi"]),
        ] {
            let mut args = vec!["--run"];
            args.extend(prompt.iter().map(String::as_str));

            let stored = argv(&args);

            assert_eq!(prompt_of(&strings(&args)), prompt);
            assert_eq!(stored, prompt);
            assert_eq!(prompt_of(&stored), prompt);
        }
    }

    #[test]
    fn the_request_carries_the_run_flags() {
        let request = request(
            &[
                "--run",
                "--run-group",
                "reviews",
                "--run-label",
                "pr 812",
                "--run-after",
                "3,4",
                "--run-priority",
                "2",
                "--run-immediate",
                "-a",
                "probe",
                "-m",
                "fake:model",
                "review it",
            ],
            None,
        )
        .unwrap();

        assert_eq!(request.group, "reviews");
        assert_eq!(request.label.as_deref(), Some("pr 812"));
        assert_eq!(request.after, vec![RunId(3), RunId(4)]);
        assert_eq!(request.priority, 2);
        assert!(request.start_immediately);
        assert!(!request.stashed);
        assert_eq!(request.agent.as_deref(), Some("probe"));
        assert_eq!(request.model.as_deref(), Some("fake:model"));
        assert_eq!(request.prompt.as_deref(), Some("review it"));
        assert_eq!(request.cwd, cwd());
        assert_eq!(request.enqueue_at, None);
    }

    #[test]
    fn a_submit_without_options_goes_to_the_default_group_now() {
        let request = request(&["--run", "hi"], None).unwrap();

        assert_eq!(request.group, DEFAULT_GROUP);
        assert_eq!(request.priority, 0);
        assert!(request.after.is_empty());
        assert_eq!(request.label, None);
    }

    #[test]
    fn a_submit_without_a_prompt_fails_like_headless() {
        let error = request(&["--run", "-a", "probe"], None).err().unwrap();

        assert_eq!(
            error.to_string(),
            "--run requires a prompt argument; REPL mode is not supported"
        );
        assert!(request(&["--run", "-f", "notes.md"], None).is_ok());
        assert!(request(&["--run"], Some(b"piped")).is_ok());
    }

    #[test]
    fn run_env_values_split_into_literals_and_deferred_specs() {
        let request = request(
            &[
                "--run",
                "--run-env",
                "GH_TOKEN=cmd:gh auth token",
                "--run-env",
                "API=vault:api-key",
                "--run-env",
                "MODE=fast=yes",
                "x",
            ],
            None,
        )
        .unwrap();

        assert_eq!(
            request.deferred_env,
            strings(&["GH_TOKEN=cmd:gh auth token", "API=vault:api-key"])
        );
        assert_eq!(
            request.literal_env,
            BTreeMap::from([("MODE".to_string(), "fast=yes".to_string())])
        );
        let meta = request.meta(&CapturedEnv::default());
        let stored = serde_json::to_string(&meta).unwrap();
        assert!(!stored.contains("fast=yes"), "{stored}");
    }

    #[test]
    fn a_malformed_run_env_names_no_value() {
        let missing = request(&["--run", "--run-env", "NOVALUE", "x"], None)
            .err()
            .unwrap();
        let nameless = request(&["--run", "--run-env", "=hunter2", "x"], None)
            .err()
            .unwrap();

        assert!(missing.to_string().contains("NOVALUE"), "{missing}");
        assert!(!nameless.to_string().contains("hunter2"), "{nameless}");
    }

    #[test]
    fn durations_count_from_now() {
        assert_eq!(
            parse_delay("10m", noon()).unwrap(),
            noon() + TimeDelta::minutes(10)
        );
        assert_eq!(
            parse_delay("2h", noon()).unwrap(),
            noon() + TimeDelta::hours(2)
        );
        assert_eq!(
            parse_delay("30s", noon()).unwrap(),
            noon() + TimeDelta::seconds(30)
        );
        assert_eq!(
            parse_delay("1d", noon()).unwrap(),
            noon() + TimeDelta::days(1)
        );
    }

    #[test]
    fn a_clock_time_is_its_next_occurrence() {
        let tonight = parse_delay("22:00", noon()).unwrap();
        let tomorrow = parse_delay("09:30", noon()).unwrap();
        let now = parse_delay("12:00", noon()).unwrap();

        assert_eq!(
            tonight,
            Local.with_ymd_and_hms(2026, 6, 10, 22, 0, 0).unwrap()
        );
        assert_eq!(
            tomorrow,
            Local.with_ymd_and_hms(2026, 6, 11, 9, 30, 0).unwrap()
        );
        assert_eq!(now, Local.with_ymd_and_hms(2026, 6, 11, 12, 0, 0).unwrap());
    }

    #[test]
    fn a_date_and_time_is_local() {
        let at = parse_delay("2026-12-15T09:00", noon()).unwrap();
        let with_seconds = parse_delay("2026-12-15T09:00:30", noon()).unwrap();

        assert_eq!(at, Local.with_ymd_and_hms(2026, 12, 15, 9, 0, 0).unwrap());
        assert_eq!(with_seconds.second(), 30);
    }

    /// UTC+1 until 2026-03-29 01:00 UTC, then UTC+2, so local clocks jump
    /// from 02:00 to 03:00 that night.
    #[derive(Debug, Clone, Copy)]
    struct SpringForward;

    impl SpringForward {
        fn offsets() -> [FixedOffset; 2] {
            [
                FixedOffset::east_opt(3600).unwrap(),
                FixedOffset::east_opt(7200).unwrap(),
            ]
        }
    }

    impl TimeZone for SpringForward {
        type Offset = FixedOffset;

        fn from_offset(_offset: &FixedOffset) -> Self {
            Self
        }

        fn offset_from_local_date(
            &self,
            local: &chrono::NaiveDate,
        ) -> MappedLocalTime<FixedOffset> {
            self.offset_from_local_datetime(&local.and_time(NaiveTime::MIN))
        }

        fn offset_from_local_datetime(
            &self,
            local: &NaiveDateTime,
        ) -> MappedLocalTime<FixedOffset> {
            let fits: Vec<FixedOffset> = Self::offsets()
                .into_iter()
                .filter(|&offset| {
                    local
                        .checked_sub_offset(offset)
                        .is_some_and(|utc| self.offset_from_utc_datetime(&utc) == offset)
                })
                .collect();
            match fits[..] {
                [] => MappedLocalTime::None,
                [offset] => MappedLocalTime::Single(offset),
                [first, second, ..] => MappedLocalTime::Ambiguous(first, second),
            }
        }

        fn offset_from_utc_date(&self, utc: &chrono::NaiveDate) -> FixedOffset {
            self.offset_from_utc_datetime(&utc.and_time(NaiveTime::MIN))
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> FixedOffset {
            let switch =
                NaiveDateTime::parse_from_str("2026-03-29T01:00", "%Y-%m-%dT%H:%M").unwrap();
            let [before, after] = Self::offsets();
            if *utc < switch { before } else { after }
        }
    }

    #[test]
    fn a_time_the_clocks_skip_rolls_forward_by_the_skip() {
        let rolled = SpringForward
            .with_ymd_and_hms(2026, 3, 29, 3, 30, 0)
            .unwrap();
        let evening = SpringForward
            .with_ymd_and_hms(2026, 3, 28, 20, 0, 0)
            .unwrap();
        let past_midnight = SpringForward
            .with_ymd_and_hms(2026, 3, 29, 0, 30, 0)
            .unwrap();

        assert!(
            SpringForward
                .with_ymd_and_hms(2026, 3, 29, 2, 30, 0)
                .single()
                .is_none()
        );
        assert_eq!(parse_delay("02:30", evening).unwrap(), rolled);
        assert_eq!(parse_delay("02:30", past_midnight).unwrap(), rolled);
        assert_eq!(parse_delay("2026-03-29T02:30", evening).unwrap(), rolled);
        assert_eq!(
            parse_delay("01:30", past_midnight).unwrap(),
            SpringForward
                .with_ymd_and_hms(2026, 3, 29, 1, 30, 0)
                .unwrap()
        );
    }

    #[test]
    fn a_delay_that_is_no_time_is_refused() {
        for spec in [
            "",
            "soon",
            "10",
            "-5m",
            "10y",
            "4294967295d",
            "25:00",
            "2026-13-01T09:00",
        ] {
            let error = parse_delay(spec, noon()).err();
            assert!(error.is_some(), "{spec:?}");
        }
        let request = request(&["--run", "--run-delay", "2h", "x"], None).unwrap();
        assert_eq!(request.enqueue_at, Some(noon() + TimeDelta::hours(2)));
    }

    #[test]
    fn from_meta_round_trips_a_stored_meta() {
        let original = request(
            &[
                "--run",
                "--run-label",
                "pr 812",
                "--run-env",
                "GH_TOKEN=cmd:gh auth token",
                "--run-after",
                "3",
                "-f",
                "notes.md",
                "-a",
                "probe",
                "line one\n\"line two\"",
            ],
            Some(b"piped\n"),
        )
        .unwrap();
        let captured = CapturedEnv {
            stored: BTreeMap::from([("PATH".to_string(), "/bin".to_string())]),
            excluded_names: vec![SECRET_NAME.to_string()],
        };
        let meta = original.meta(&captured);

        let rebuilt = SubmitRequest::from_meta(&meta, original.stdin.clone());

        assert_eq!(rebuilt.argv, original.argv);
        assert_eq!(
            rebuilt.deferred_env,
            strings(&["GH_TOKEN=cmd:gh auth token"])
        );
        assert_eq!(rebuilt.cwd, cwd());
        assert_eq!(rebuilt.stdin.as_deref(), Some(&b"piped\n"[..]));
        assert_eq!(rebuilt.meta(&captured), meta);
    }

    #[test]
    fn a_cli_submit_inherits_the_submitter_env_and_carries_no_worker_tag() {
        let request = request(&["--run", "hi"], None).unwrap();
        let rebuilt = SubmitRequest::from_meta(&request.meta(&CapturedEnv::default()), None);

        assert_eq!(request.env_base, EnvBase::Submitter);
        assert_eq!(request.worker, None);
        assert_eq!(rebuilt.env_base, EnvBase::Submitter);
        assert_eq!(rebuilt.worker, None);
    }

    #[test]
    fn the_meta_carries_the_worker_tag() {
        let tag = WorkerRunTag {
            task: "task-7".to_string(),
            requester_label: "alice".to_string(),
        };
        let request = SubmitRequest {
            worker: Some(tag.clone()),
            ..request(&["--run", "hi"], None).unwrap()
        };

        assert_eq!(request.meta(&CapturedEnv::default()).worker, Some(tag));
    }

    #[test]
    fn from_meta_keeps_the_worker_tag() {
        let tag = WorkerRunTag {
            task: "task-7".to_string(),
            requester_label: "alice".to_string(),
        };
        let request = SubmitRequest {
            worker: Some(tag.clone()),
            ..request(&["--run", "hi"], None).unwrap()
        };

        let rebuilt = SubmitRequest::from_meta(&request.meta(&CapturedEnv::default()), None);

        assert_eq!(rebuilt.worker, Some(tag));
    }

    #[test]
    fn an_empty_base_meta_names_its_literals_and_a_resubmit_keeps_the_base() {
        let request = SubmitRequest {
            env_base: EnvBase::Empty,
            ..request(&["--run", "--run-env", "MODE=literal-value", "hi"], None).unwrap()
        };

        let meta = request.meta(&CapturedEnv::default());

        assert_eq!(meta.env_base, EnvBase::Empty);
        assert_eq!(meta.env.literal_names, strings(&["MODE"]));
        assert!(
            !serde_json::to_string(&meta)
                .unwrap()
                .contains("literal-value")
        );
        assert_eq!(
            SubmitRequest::from_meta(&meta, None).env_base,
            EnvBase::Empty
        );
    }

    #[test]
    fn from_submit_args_reads_the_flat_run_group_flag() {
        let request = SubmitRequest::from_submit_args(&strings(&[
            "--run-group",
            "reviews",
            "-a",
            "probe",
            "go",
        ]))
        .unwrap();

        assert_eq!(request.group, "reviews");
        assert_eq!(request.argv, strings(&["-a", "probe", "go"]));
        assert_eq!(request.stdin, None);
    }

    #[test]
    fn from_desugared_refuses_a_cli_that_was_not_desugared() {
        let flat = Cli::try_parse_from(["coyote", "--run", "go"]).unwrap();

        assert!(SubmitRequest::from_desugared(&flat, None).is_err());
    }

    #[test]
    fn from_desugared_reads_what_from_submit_args_reads() {
        let cli = Cli::try_parse_from([
            "coyote", "runs", "submit", "--group", "reviews", "--", "-a", "probe", "go",
        ])
        .unwrap()
        .desugar_command()
        .unwrap();

        let desugared = SubmitRequest::from_desugared(&cli, Some(b"piped".to_vec())).unwrap();
        let typed =
            SubmitRequest::from_submit_args(&strings(&["--group", "reviews", "-a", "probe", "go"]))
                .unwrap();

        assert_eq!(desugared.argv, strings(&["-a", "probe", "go"]));
        assert_eq!(desugared.argv, typed.argv);
        assert_eq!(desugared.group, typed.group);
        assert_eq!(desugared.prompt, typed.prompt);
        assert_eq!(desugared.agent, typed.agent);
        assert_eq!(desugared.cwd, typed.cwd);
        assert_eq!(desugared.stdin.as_deref(), Some(&b"piped"[..]));
    }

    #[test]
    fn from_submit_args_without_an_invocation_asks_for_a_prompt() {
        for args in [&[][..], &["--label", "x"]] {
            let error = SubmitRequest::from_submit_args(&strings(args))
                .err()
                .unwrap();

            assert_eq!(
                error.to_string(),
                "--run requires a prompt argument; REPL mode is not supported",
                "{args:?}"
            );
        }
    }

    #[test]
    fn from_submit_args_queues_the_invocation_with_its_options() {
        let request = SubmitRequest::from_submit_args(&strings(&[
            "--group", "reviews", "-a", "probe", "go now",
        ]))
        .unwrap();

        assert_eq!(request.group, "reviews");
        assert_eq!(request.agent.as_deref(), Some("probe"));
        assert_eq!(request.prompt.as_deref(), Some("go now"));
        assert_eq!(request.argv, strings(&["-a", "probe", "go now"]));
        assert_eq!(request.stdin, None);

        let aliased = SubmitRequest::from_submit_args(&strings(&[
            "--run-group",
            "reviews",
            "--run-label",
            "x",
            "go",
        ]))
        .unwrap();

        assert_eq!(aliased.group, "reviews");
        assert_eq!(aliased.label.as_deref(), Some("x"));
        assert_eq!(aliased.argv, strings(&["go"]));
    }

    #[test]
    fn from_submit_args_keeps_other_parse_errors_as_clap_errors() {
        let bad_value = SubmitRequest::from_submit_args(&strings(&["--priority", "high", "go"]))
            .err()
            .unwrap();
        assert!(bad_value.is::<clap::Error>(), "{bad_value:#}");

        let sandboxed = SubmitRequest::from_submit_args(&strings(&["--", "--sandbox", "go"]))
            .err()
            .unwrap();
        assert!(sandboxed.is::<clap::Error>(), "{sandboxed:#}");
        assert!(
            sandboxed
                .to_string()
                .contains("a queued run cannot launch a sandbox"),
            "{sandboxed:#}"
        );
    }

    #[test]
    fn a_submit_option_after_the_invocation_is_prompt_text() {
        let args = strings(&["-m", "x", "--group", "g", "hi"]);
        let request = SubmitRequest::from_submit_args(&args).unwrap();

        assert_eq!(request.group, "default");
        assert_eq!(request.prompt.as_deref(), Some("--group g hi"));
        assert_eq!(request.argv, args);
    }

    /// The request `from_cli` builds for `coyote <args>`, short of reading
    /// stdin and the working directory.
    fn desugared_request(args: &[&str]) -> SubmitRequest {
        let mut full = vec!["coyote"];
        full.extend_from_slice(args);
        let cli = Cli::try_parse_from(full)
            .unwrap()
            .desugar_command()
            .unwrap();
        let flat_args = cli.desugared_args.clone().unwrap();
        SubmitRequest::new(&cli, &flat_args, None, &cwd(), noon()).unwrap()
    }

    #[test]
    fn runs_submit_stores_what_the_flag_form_stores() {
        let flag_form =
            request(&["--run", "--run-label", "x", "-a", "reviewer", "p"], None).unwrap();

        for verb in [
            &["runs", "submit", "--label", "x", "-a", "reviewer", "p"][..],
            &[
                "runs", "submit", "--label", "x", "--", "-a", "reviewer", "p",
            ],
        ] {
            let desugared = desugared_request(verb);

            assert_eq!(
                desugared.argv,
                strings(&["-a", "reviewer", "p"]),
                "{verb:?}"
            );
            assert_eq!(desugared.argv, flag_form.argv, "{verb:?}");
            assert_eq!(desugared.label.as_deref(), Some("x"), "{verb:?}");
            assert_eq!(desugared.label, flag_form.label, "{verb:?}");
            assert_eq!(desugared.prompt, flag_form.prompt, "{verb:?}");
            assert_eq!(desugared.agent, flag_form.agent, "{verb:?}");
            for word in ["runs", "submit", "--label", "--"] {
                assert!(
                    !desugared.argv.iter().any(|arg| arg == word),
                    "{word} stored for {verb:?}"
                );
            }
        }
    }

    #[test]
    fn runs_submit_options_reach_the_request_like_their_flags() {
        let flag_form = request(
            &[
                "--run",
                "--run-group",
                "reviews",
                "--run-after",
                "3,4",
                "--run-delay",
                "2h",
                "--run-stashed",
                "--run-env",
                "MODE=fast",
                "--run-priority",
                "-2",
                "--json",
                "go",
            ],
            None,
        )
        .unwrap();

        let desugared = desugared_request(&[
            "runs",
            "submit",
            "--group",
            "reviews",
            "--after",
            "3",
            "--after",
            "4",
            "--delay",
            "2h",
            "--stashed",
            "--env",
            "MODE=fast",
            "--priority",
            "-2",
            "--json",
            "go",
        ]);

        assert_eq!(desugared.argv, strings(&["go"]));
        assert_eq!(desugared.argv, flag_form.argv);
        assert_eq!(desugared.group, flag_form.group);
        assert_eq!(desugared.after, flag_form.after);
        assert_eq!(desugared.enqueue_at, flag_form.enqueue_at);
        assert_eq!(desugared.stashed, flag_form.stashed);
        assert_eq!(desugared.literal_env, flag_form.literal_env);
        assert_eq!(desugared.priority, flag_form.priority);
    }
}
