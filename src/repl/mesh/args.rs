use super::*;
use crate::mesh::work::grant::UsdAmount;
use std::str::FromStr;

#[derive(Debug)]
pub(super) struct AttachArgs {
    pub(super) path: String,
    pub(super) force: bool,
}

/// `--attach <path>` and `--force` lifted out of `rest` from wherever they stand outside
/// the quoted message, with the message left as typed. `--force` lifts only the
/// built-in deny for an attached file, so alone it is refused rather than ignored.
pub(super) fn take_attach(
    rest: &str,
    group: &str,
    verb: &str,
) -> Result<(Option<AttachArgs>, String)> {
    let (path, rest) = take_option(rest, "--attach", group, verb)?;
    let (force, rest) = take_switch(&rest, "--force");
    match path {
        Some(path) => Ok((Some(AttachArgs { path, force }), rest)),
        None if force => bail!(
            "`--force` only lifts the built-in deny for an attached file; pass `--attach <path>` or drop it. {}",
            render_verb_help(group, verb)
        ),
        None => Ok((None, rest)),
    }
}

/// `flag` and the word after it taken out of `text`; `Ok(None)` when the flag is absent,
/// an error when it stands with no value, or another flag, after it.
fn take_option(
    text: &str,
    flag: &str,
    group: &str,
    verb: &str,
) -> Result<(Option<String>, String)> {
    let Some(index) = unquoted_word(text, flag) else {
        return Ok((None, text.to_string()));
    };
    let after = &text[index + flag.len()..];
    let value = after.trim_start();
    let value = &value[..value.find(char::is_whitespace).unwrap_or(value.len())];
    if value.is_empty() || value.starts_with("--") {
        bail!("'{flag}' needs a value. {}", render_verb_help(group, verb));
    }
    let end = text.len() - after.trim_start().len() + value.len();
    Ok((Some(value.to_string()), without(text, index, end)))
}

fn take_switch(text: &str, flag: &str) -> (bool, String) {
    match unquoted_word(text, flag) {
        Some(index) => (true, without(text, index, index + flag.len())),
        None => (false, text.to_string()),
    }
}

/// Where `word` stands whole in `text` outside double quotes: a flag after the quoted
/// message is read, one inside it stays words to send.
fn unquoted_word(text: &str, word: &str) -> Option<usize> {
    let mut in_quotes = false;
    let mut at_word_start = true;
    for (index, ch) in text.char_indices() {
        if ch == '"' {
            in_quotes = !in_quotes;
        } else if at_word_start && !in_quotes && text[index..].starts_with(word) {
            let after = &text[index + word.len()..];
            if after.is_empty() || after.starts_with(char::is_whitespace) {
                return Some(index);
            }
        }
        at_word_start = ch.is_whitespace();
    }
    None
}

fn without(text: &str, from: usize, to: usize) -> String {
    format!("{} {}", text[..from].trim_end(), text[to..].trim_start())
        .trim()
        .to_string()
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct RequestArgs {
    pub(super) destination: String,
    pub(super) paths: Vec<String>,
    pub(super) reason: Option<String>,
    pub(super) yes: bool,
}

/// The destination, then the paths, each trimmed as the tool trims them, with
/// `--reason <text>` and `--yes` anywhere; `None` when the destination or every path is
/// missing, which the caller answers with the usage line. A reason with spaces is one
/// token only when quoted. Too many paths is refused here, before the peer is looked up.
pub(super) fn parse_request_args(rest: &str) -> Result<Option<RequestArgs>> {
    let mut positional = Vec::new();
    let mut reason = None;
    let mut yes = false;
    let mut tokens = split_tokens(rest).into_iter();
    while let Some(token) = tokens.next() {
        if token == "--reason" {
            match tokens.next() {
                Some(value) if !value.starts_with("--") => reason = Some(value),
                _ => bail!(
                    "'{token}' needs a value. {}",
                    render_verb_help("files", "request")
                ),
            }
        } else if token == "--yes" {
            yes = true;
        } else if token.starts_with("--") {
            return Err(unexpected(&token, "files", "request"));
        } else {
            positional.push(token);
        }
    }
    let mut positional = positional.into_iter();
    let Some(destination) = positional.next() else {
        return Ok(None);
    };
    let paths: Vec<String> = positional.map(|path| path.trim().to_string()).collect();
    if paths.is_empty() {
        return Ok(None);
    }
    if paths.len() > ACCESS_MAX_PATHS {
        bail!(
            "The access request was not sent: it names {} paths and a request carries at most {ACCESS_MAX_PATHS}. Ask for at most {ACCESS_MAX_PATHS} paths per request.",
            paths.len()
        );
    }
    Ok(Some(RequestArgs {
        destination,
        paths,
        reason,
        yes,
    }))
}

pub(super) struct FetchArgs {
    pub(super) destination: String,
    pub(super) path: String,
    pub(super) if_sha256: Option<[u8; 32]>,
}

/// Two positionals, destination then path, and `--if-sha256 <hex>` anywhere; `None`
/// when either positional is missing, which the caller answers with the usage line.
pub(super) fn parse_fetch_args(rest: &str) -> Result<Option<FetchArgs>> {
    parse_fetch_tokens(split_tokens(rest))
}

/// [`parse_fetch_args`] over tokens already split, so a path typed at a prompt stays one
/// token whatever quotes it holds.
pub(super) fn parse_fetch_tokens(tokens: Vec<String>) -> Result<Option<FetchArgs>> {
    let mut positional = Vec::new();
    let mut if_sha256 = None;
    let mut tokens = tokens.into_iter();
    while let Some(token) = tokens.next() {
        if token == "--if-sha256" {
            let value = match tokens.next() {
                Some(value) if !value.starts_with("--") => value,
                _ => bail!(
                    "'{token}' needs a value. {}",
                    render_verb_help("files", "fetch")
                ),
            };
            let hash = decode_hex(&value).and_then(|bytes| <[u8; 32]>::try_from(bytes).ok());
            let Some(hash) = hash else {
                bail!(
                    "`--if-sha256` takes the 64-hex sha256 `.mesh files fetch` printed last time; '{value}' is not one. {}",
                    render_verb_help("files", "fetch")
                );
            };
            if_sha256 = Some(hash);
        } else if token.starts_with("--") || positional.len() == 2 {
            return Err(unexpected(&token, "files", "fetch"));
        } else {
            positional.push(token);
        }
    }
    let mut positional = positional.into_iter();
    let (Some(destination), Some(path)) = (positional.next(), positional.next()) else {
        return Ok(None);
    };
    Ok(Some(FetchArgs {
        destination,
        path,
        if_sha256,
    }))
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TaskSendArgs {
    pub(super) destination: String,
    pub(super) text: String,
    pub(super) profile: Option<String>,
    /// In the order typed, each key once; the values are typed later against the card.
    pub(super) params: Vec<(String, String)>,
    pub(super) files: Vec<String>,
    pub(super) expires_in_secs: Option<u64>,
    pub(super) thread: Option<String>,
    pub(super) yes: bool,
}

/// The session, then the quoted text, with the flags anywhere; `--param` and `--file`
/// repeat, every other flag is taken once.
pub(super) fn parse_task_send_args(rest: &str) -> Result<TaskSendArgs> {
    let usage = || render_verb_help("task", "send");
    let mut args = TaskSendArgs::default();
    let mut positional = Vec::new();
    let mut tokens = split_tokens(rest).into_iter();
    while let Some(token) = tokens.next() {
        if !token.starts_with("--") {
            if positional.len() == 2 {
                bail!(
                    "Unexpected '{token}': quote the task text so it is one word. {}",
                    usage()
                );
            }
            positional.push(token);
            continue;
        }
        let mut value = || match tokens.next() {
            Some(value) if !value.starts_with("--") => Ok(value),
            _ => Err(anyhow!("'{token}' needs a value. {}", usage())),
        };
        let once = |taken: bool| {
            if taken {
                bail!("Pass `{token}` once. {}", usage());
            }
            Ok(())
        };
        match token.as_str() {
            "--yes" => args.yes = true,
            "--profile" => {
                let value = value()?;
                once(args.profile.is_some())?;
                args.profile = Some(value);
            }
            "--param" => {
                let value = value()?;
                let Some((key, text)) = value.split_once('=').filter(|(key, _)| !key.is_empty())
                else {
                    bail!(
                        "`--param` takes key=value, such as `--param repo=coyote`; '{value}' is not one. {}",
                        usage()
                    );
                };
                if args.params.iter().any(|(given, _)| given == key) {
                    bail!("Pass param \"{key}\" once. {}", usage());
                }
                args.params.push((key.to_string(), text.to_string()));
            }
            "--file" => args.files.push(value()?),
            "--expires-in" => {
                let value = value()?;
                once(args.expires_in_secs.is_some())?;
                let takes = "a whole number of seconds, at least 1";
                let secs: u64 = whole_number(&value, &token, takes, "task", "send")?;
                if secs == 0 {
                    bail!("`{token}` takes {takes}; '{value}' is not one. {}", usage());
                }
                args.expires_in_secs = Some(secs);
            }
            "--thread" => {
                let value = value()?;
                once(args.thread.is_some())?;
                args.thread = Some(value);
            }
            _ => return Err(unexpected(&token, "task", "send")),
        }
    }
    let mut positional = positional.into_iter();
    let destination = positional
        .next()
        .filter(|destination| !destination.is_empty());
    let text = positional
        .next()
        .map(|text| text.trim().to_string())
        .filter(|text| !text.is_empty());
    let (Some(destination), Some(text)) = (destination, text) else {
        bail!(
            "Name the session to send the task to, then its text in quotes. {}",
            usage()
        );
    };
    args.destination = destination;
    args.text = text;
    Ok(args)
}

/// Whether `rest` holds a word that is not a flag, `valued` naming the flags that take
/// the word after them.
pub(super) fn has_positional(rest: &str, valued: &[&str]) -> bool {
    let mut tokens = split_tokens(rest).into_iter();
    while let Some(token) = tokens.next() {
        if valued.contains(&token.as_str()) {
            tokens.next();
        } else if !token.starts_with("--") {
            return true;
        }
    }
    false
}

pub(crate) enum ForgetScope {
    All,
    Identity(String),
    Thread { identity: String, thread: String },
}

pub(super) struct ForgetArgs {
    pub(super) scope: ForgetScope,
    pub(super) yes: bool,
    pub(super) dry_run: bool,
}

/// `<identity|all>` then an optional `[thread]`, with `--yes` or `--dry-run` anywhere but
/// not both; `None` when the first positional is missing, which the caller answers with
/// the usage line. `all` takes no thread, an identity is a hash or a prefix of one the
/// node knows or `remembered` lists, and a thread a wire id, each refused with what was
/// expected. `remembered` is read only when a prefix has to be matched.
pub(super) fn parse_memory_forget_args(
    ctx: &RequestContext,
    rest: Option<&str>,
    remembered: &dyn Fn() -> Vec<String>,
) -> Result<Option<ForgetArgs>> {
    let Some(rest) = rest else {
        return Ok(None);
    };
    let mut positional = Vec::new();
    let mut yes = false;
    let mut dry_run = false;
    for token in split_tokens(rest) {
        match token.as_str() {
            "--yes" => yes = true,
            "--dry-run" => dry_run = true,
            _ if token.starts_with("--") || positional.len() == 2 => {
                return Err(unexpected(&token, "envoy", "memory"));
            }
            _ => positional.push(token),
        }
    }
    refuse_yes_with_dry_run(yes, dry_run, "envoy", "memory")?;
    let mut positional = positional.into_iter();
    let Some(target) = positional.next() else {
        return Ok(None);
    };
    let thread = positional.next();
    let scope = if target == "all" {
        if let Some(thread) = thread {
            return Err(unexpected(&thread, "envoy", "memory"));
        }
        ForgetScope::All
    } else {
        let identity = resolve_known(ctx, &target, HashKind::Identity, remembered)?;
        match thread {
            Some(thread) if !is_wire_id(&thread) => bail!(
                "'{thread}' is not a thread id: expected 1 to {PEER_ID_MAX_CHARS} characters from `[0-9A-Za-z_.:-]`, as `.mesh envoy memory forget <user> --dry-run` lists them. {}",
                render_verb_help("envoy", "memory")
            ),
            Some(thread) => ForgetScope::Thread { identity, thread },
            None => ForgetScope::Identity(identity),
        }
    };
    Ok(Some(ForgetArgs {
        scope,
        yes,
        dry_run,
    }))
}

pub(super) fn unexpected(token: &str, group: &str, verb: &str) -> anyhow::Error {
    anyhow!("Unexpected '{token}'. {}", render_verb_help(group, verb))
}

pub(super) fn refuse_yes_with_dry_run(
    yes: bool,
    dry_run: bool,
    group: &str,
    verb: &str,
) -> Result<()> {
    if yes && dry_run {
        return Err(unexpected("--yes", group, verb));
    }
    Ok(())
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct MutationArgs {
    pub(super) positional: Vec<String>,
    pub(super) yes: bool,
    pub(super) dry_run: bool,
    pub(super) stale: bool,
    pub(super) note: Option<String>,
    pub(super) intro: Option<String>,
    pub(super) older_than: Option<Duration>,
    pub(super) confirm: Option<String>,
    pub(super) peer: Option<String>,
    pub(super) force: bool,
    pub(super) global: bool,
    pub(super) workspace: bool,
    pub(super) effective: bool,
    pub(super) standing: bool,
    pub(super) for_: Option<Duration>,
    pub(super) purge_files: bool,
    pub(super) all: bool,
    pub(super) silent: bool,
    pub(super) prefix: Option<String>,
    pub(super) next: Option<String>,
    pub(super) profiles: Option<Vec<String>>,
    pub(super) all_profiles: bool,
    pub(super) concurrency: Option<u32>,
    pub(super) max_queued: Option<u32>,
    pub(super) max_tokens_per_day: Option<u64>,
    pub(super) max_cost_usd_per_day: Option<UsdAmount>,
    pub(super) run_timeout_secs: Option<u64>,
    pub(super) label: Option<String>,
    pub(super) user: bool,
    pub(super) session: bool,
    pub(super) expires: Option<Duration>,
    pub(super) uses: Option<u32>,
}

/// The trust verbs take one hash and valued flags, so every token is parsed and a flag may
/// sit anywhere; `messaging send` differs because the rest of its line is free text. The
/// flags read are the verb's `flags` and `refused_flags`.
pub(super) fn parse_mutation_args(rest: &str, group: &str, verb: &str) -> Result<MutationArgs> {
    let spec = verb_spec(group, verb);
    let allowed = |token: &str| {
        spec.is_some_and(|spec| spec.flags.contains(&token) || spec.refused_flags.contains(&token))
    };
    let mut args = MutationArgs::default();
    let mut tokens = split_tokens(rest).into_iter();
    while let Some(token) = tokens.next() {
        if !token.starts_with("--") {
            if !args.positional.is_empty() {
                return Err(unexpected(&token, group, verb));
            }
            args.positional.push(token);
            continue;
        }
        if !allowed(&token) {
            return Err(unexpected(&token, group, verb));
        }
        let mut value = || match tokens.next() {
            Some(value) if !value.starts_with("--") => Ok(value),
            _ => Err(anyhow!(
                "'{token}' needs a value. {}",
                render_verb_help(group, verb)
            )),
        };
        match token.as_str() {
            "--yes" => args.yes = true,
            "--dry-run" => args.dry_run = true,
            "--stale" => args.stale = true,
            "--note" => args.note = Some(value()?),
            "--intro" => args.intro = Some(value()?),
            "--older-than" => args.older_than = Some(parse_duration_text(&value()?)?),
            "--confirm" => args.confirm = Some(value()?),
            "--peer" => args.peer = Some(value()?),
            "--force" => args.force = true,
            "--global" => args.global = true,
            "--workspace" => args.workspace = true,
            "--effective" => args.effective = true,
            "--standing" => args.standing = true,
            "--for" => args.for_ = Some(parse_duration_text(&value()?)?),
            "--purge-files" => args.purge_files = true,
            "--all" => args.all = true,
            "--silent" => args.silent = true,
            "--prefix" => args.prefix = Some(value()?),
            "--next" => args.next = Some(value()?),
            "--profiles" => args.profiles = Some(profile_names(&value()?, group, verb)?),
            "--all-profiles" => args.all_profiles = true,
            "--concurrency" => {
                let takes = "a whole number, 0 for no limit";
                args.concurrency = Some(whole_number(&value()?, &token, takes, group, verb)?);
            }
            "--max-queued" => {
                let takes = "a whole number";
                args.max_queued = Some(whole_number(&value()?, &token, takes, group, verb)?);
            }
            "--max-tokens-per-day" => {
                let takes = "a whole number";
                args.max_tokens_per_day =
                    Some(whole_number(&value()?, &token, takes, group, verb)?);
            }
            "--max-cost-usd-per-day" => {
                args.max_cost_usd_per_day = Some(dollars(&value()?, group, verb)?);
            }
            "--run-timeout-secs" => {
                let takes = "a whole number of seconds";
                args.run_timeout_secs = Some(whole_number(&value()?, &token, takes, group, verb)?);
            }
            "--label" => args.label = Some(value()?),
            "--user" => args.user = true,
            "--session" => args.session = true,
            "--expires" => args.expires = Some(parse_invite_lifetime(&value()?)?),
            "--uses" => args.uses = Some(parse_invite_uses(&value()?)?),
            _ => return Err(unexpected(&token, group, verb)),
        }
    }
    Ok(args)
}

fn whole_number<T: FromStr>(
    text: &str,
    flag: &str,
    takes: &str,
    group: &str,
    verb: &str,
) -> Result<T> {
    text.parse().map_err(|_| {
        anyhow!(
            "`{flag}` takes {takes}; '{text}' is not one. {}",
            render_verb_help(group, verb)
        )
    })
}

fn dollars(text: &str, group: &str, verb: &str) -> Result<UsdAmount> {
    text.parse()
        .ok()
        .and_then(UsdAmount::new)
        .ok_or_else(|| {
            anyhow!(
                "`--max-cost-usd-per-day` takes an amount of US dollars, such as 2.50; '{text}' is not one. {}",
                render_verb_help(group, verb)
            )
        })
}

/// The comma-separated names `--profiles` takes, refused when none is named.
fn profile_names(text: &str, group: &str, verb: &str) -> Result<Vec<String>> {
    let names: Vec<String> = text
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    if names.is_empty() {
        bail!(
            "`--profiles` takes at least one profile name, such as `--profiles coding,review`; `--all-profiles` covers them all. {}",
            render_verb_help(group, verb)
        );
    }
    Ok(names)
}

/// Whitespace-separated tokens, a double-quoted run being one token with its quotes
/// stripped; an unclosed quote runs to the end of the line.
pub(super) fn split_tokens(rest: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut open = false;
    for c in rest.chars() {
        if c == '"' {
            in_quotes = !in_quotes;
            open = true;
        } else if c.is_whitespace() && !in_quotes {
            if open {
                tokens.push(std::mem::take(&mut current));
                open = false;
            }
        } else {
            current.push(c);
            open = true;
        }
    }
    if open {
        tokens.push(current);
    }
    tokens
}

/// `<N>d`, `<N>h` or `<N>m` (minutes), N a whole number above zero.
pub(crate) fn parse_duration_text(text: &str) -> Result<Duration> {
    let teaching = || {
        anyhow!(
            "'{text}' is not a duration: use a whole number of days, hours or minutes, such as 30d, 12h or 90m."
        )
    };
    let unit = text.chars().last().ok_or_else(teaching)?;
    let secs_per_unit = match unit {
        'd' => 86_400,
        'h' => 3_600,
        'm' => 60,
        _ => return Err(teaching()),
    };
    let count: u64 = text[..text.len() - unit.len_utf8()]
        .parse()
        .ok()
        .filter(|count| *count > 0)
        .ok_or_else(teaching)?;
    count
        .checked_mul(secs_per_unit)
        .map(Duration::from_secs)
        .ok_or_else(teaching)
}

/// A `parse_duration_text` duration no longer than `INVITE_MAX_LIFETIME`.
pub(crate) fn parse_invite_lifetime(text: &str) -> Result<Duration> {
    let lifetime = parse_duration_text(text)?;
    if lifetime > INVITE_MAX_LIFETIME {
        bail!(
            "'{text}' is too long: an invite lasts at most {}.",
            older_than_text(INVITE_MAX_LIFETIME)
        );
    }
    Ok(lifetime)
}

pub(crate) fn parse_invite_uses(text: &str) -> Result<u32> {
    text.parse()
        .ok()
        .filter(|uses| (1..=INVITE_MAX_USES).contains(uses))
        .ok_or_else(|| {
            anyhow!(
                "'{text}' is not a number of uses: use a whole number from 1 to {INVITE_MAX_USES}."
            )
        })
}

/// `parse_duration_text` in reverse, in the coarsest unit that divides it.
pub(super) fn older_than_text(duration: Duration) -> String {
    let secs = duration.as_secs();
    if secs.is_multiple_of(86_400) {
        format!("{}d", secs / 86_400)
    } else if secs.is_multiple_of(3_600) {
        format!("{}h", secs / 3_600)
    } else {
        format!("{}m", secs / 60)
    }
}

pub(super) fn prune_token_count(token: &str) -> Result<usize> {
    token
        .strip_prefix("prune-")
        .and_then(|count| count.parse().ok())
        .ok_or_else(|| {
            anyhow!(
                "'{token}' is not a prune token: run .mesh access revoke --stale for a dry run and pass the prune-<N> it prints."
            )
        })
}

pub(super) fn split_verb(args: Option<&str>) -> Option<(&str, Option<&str>)> {
    let args = args?.trim();
    if args.is_empty() {
        return None;
    }
    let mut parts = args.splitn(2, char::is_whitespace);
    let verb = parts.next()?;
    let rest = parts.next().map(str::trim).filter(|rest| !rest.is_empty());
    Some((verb, rest))
}

#[derive(Debug)]
pub(super) struct Flags<'a> {
    flags: Vec<&'a str>,
}

impl Flags<'_> {
    pub(super) fn has(&self, flag: &str) -> bool {
        self.flags.contains(&flag)
    }
}

pub(super) fn parse_args<'a>(
    rest: Option<&'a str>,
    allowed: &[&str],
    group: &str,
    verb: &str,
) -> Result<Flags<'a>> {
    let mut flags = Vec::new();
    for token in rest.unwrap_or("").split_whitespace() {
        if !allowed.contains(&token) {
            bail!("Unexpected '{token}'. {}", render_verb_help(group, verb));
        }
        flags.push(token);
    }
    Ok(Flags { flags })
}

/// The one optional word a listing verb takes, such as a user; any flag or a second word
/// is refused.
pub(super) fn optional_positional(
    rest: Option<&str>,
    group: &str,
    verb: &str,
) -> Result<Option<String>> {
    let mut tokens = split_tokens(rest.unwrap_or("")).into_iter();
    let first = tokens.next();
    if let Some(stray) = first
        .clone()
        .filter(|token| token.starts_with("--"))
        .or_else(|| tokens.next())
    {
        return Err(unexpected(&stray, group, verb));
    }
    Ok(first)
}

pub(super) enum StatusArg<'a> {
    Own,
    Set(&'a str),
    Clear,
    /// The token as typed, a hash or a name; the verb resolves it against what the node
    /// knows.
    Fetch(&'a str),
    Help,
}

pub(super) fn classify_status(rest: Option<&str>) -> StatusArg<'_> {
    let Some(rest) = rest else {
        return StatusArg::Own;
    };
    if rest == "clear" {
        return StatusArg::Clear;
    }
    if let Some(objective) = quoted(rest) {
        return match objective.trim() {
            "" => StatusArg::Clear,
            text => StatusArg::Set(text),
        };
    }
    if rest.contains(char::is_whitespace) {
        StatusArg::Help
    } else {
        StatusArg::Fetch(rest)
    }
}

pub(super) enum BriefArg<'a> {
    Show,
    Note(&'a str),
    NoteClear,
    /// A retired spelling, refused with the spelling to type instead.
    Retired(&'static str),
    Mode(MeshBrief),
    Help,
}

pub(super) fn classify_brief(rest: Option<&str>) -> BriefArg<'_> {
    let Some(rest) = rest else {
        return BriefArg::Show;
    };
    match rest {
        "auto" => return BriefArg::Mode(MeshBrief::Auto),
        "manual" => return BriefArg::Mode(MeshBrief::Manual),
        "off" => return BriefArg::Mode(MeshBrief::Off),
        _ => {}
    }
    if after_word(rest, "set").is_some() {
        return BriefArg::Retired("set");
    }
    if after_word(rest, "clear").is_some() {
        return BriefArg::Retired("clear");
    }
    let Some(text) = after_word(rest, "note") else {
        return BriefArg::Help;
    };
    let text = text.trim();
    if text == "clear" {
        return BriefArg::NoteClear;
    }
    let text = quoted(text).unwrap_or(text).trim();
    if text.is_empty() {
        BriefArg::Help
    } else {
        BriefArg::Note(text)
    }
}

/// What follows `word` when `rest` opens with it as a whole word: `Some("")` for the bare
/// word, `None` when `rest` merely starts with those letters.
fn after_word<'a>(rest: &'a str, word: &str) -> Option<&'a str> {
    let text = rest.strip_prefix(word)?;
    (text.is_empty() || text.starts_with(char::is_whitespace)).then_some(text)
}

fn quoted(text: &str) -> Option<&str> {
    let inner = text.strip_prefix('"')?.strip_suffix('"')?;
    Some(inner)
}

pub(super) fn message_text(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = quoted(text).unwrap_or(text).trim();
    (!text.is_empty()).then_some(text)
}

/// `flag` counts only as the first word of `text`; anywhere else it is text to send,
/// unless `take_trailing_flag` finds it after a quoted text.
pub(super) fn take_flag<'a>(text: &'a str, flag: &str) -> (bool, &'a str) {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix(flag)
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return (true, rest.trim());
    }
    (false, text)
}

/// `flag` as the last word of `text`, standing after the closing quote of a wholly
/// quoted text, the way `--attach` is found outside the quotes. Unquoted text has no
/// quote to stand after, so there a trailing `flag` stays text to send.
fn take_trailing_flag<'a>(text: &'a str, flag: &str) -> (bool, &'a str) {
    let text = text.trim();
    if let Some(index) = unquoted_word(text, flag)
        && text[index + flag.len()..].trim().is_empty()
        && quoted(text[..index].trim_end()).is_some()
    {
        return (true, text[..index].trim_end());
    }
    (false, text)
}

pub(super) struct Outgoing<'a> {
    pub(super) yes: bool,
    pub(super) text: &'a str,
}

pub(super) fn parse_outgoing(rest: &str) -> Option<Outgoing<'_>> {
    let (leading, rest) = take_flag(rest, "--yes");
    let (trailing, rest) = take_trailing_flag(rest, "--yes");
    let text = message_text(rest)?;
    Some(Outgoing {
        yes: leading || trailing,
        text,
    })
}

#[cfg(test)]
mod tests;
