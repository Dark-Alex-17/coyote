//! The My shares view of the Files tab: the user's share rules, the file each
//! lives in, and the built-in denies no rule opens.

use super::super::MOVE;
use super::super::actions::{ActionSpec, Target};
use super::super::tree::{self, FlatRow, RowKey, Tone, Tree, printable};
use super::super::view::{
    MeshView, ShareKind, ShareLayer, ShareRule, ShareWith, Shares, UserId, WriteScope,
};
use super::inbox::{SEPARATOR, Sender, note};
use super::{Rows, TabSpec};
use crate::repl::mesh::{
    Consent, CoreCx, CoreOutcome, FilesAllowArgs, FilesDenyArgs, FilesListArgs, FilesUnshareArgs,
    MatchBound, ShareMatches, UnsharePartlyDone, Verb, allow_confirm, allow_core, asked_text,
    confirmed, deny_confirm, deny_core, list_core, quoted_pattern, unshare_confirm, unshare_core,
};
use crate::tui::popups::PopupCx;
use crate::tui::popups::kit::detail::{DetailPane, Section};
use crate::tui::popups::kit::frame::HintLadder;
use crate::utils::home_relative;
use anyhow::Result;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::time::SystemTime;

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::Tree(rules),
    hints: HINTS,
    detail,
    detail_key,
    after_result: |view| {
        view.share_matches.clear();
        true
    },
    empty: "Nothing shared yet.",
    ..TabSpec::EMPTY
};

const VIEWS_HINT: &str = "v/1-3 their files/downloaded/my shares";
const HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        VIEWS_HINT,
        "Space actions",
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "Space actions", "Esc close"],
];
/// The ellipsis marks the keys that ask before they act.
const RULE_FOOTER: &[&str] = &["a allow…", "D deny…", "u unshare", "w who can fetch what"]; // debris-exempt: the ellipsis is drawn
const BUILT_IN_FOOTER: &[&str] = &["a allow…", "D deny…", "w who can fetch what"]; // debris-exempt: the ellipsis is drawn
const RULE_MARK: &str = "▫"; // debris-exempt: the glyph is drawn
const MORE: &str = "…"; // debris-exempt: the ellipsis is drawn
const COUNTING: &str = "counting…"; // debris-exempt: the ellipsis is drawn
const PATTERN_PLACEHOLDER: &str = "\"…\""; // debris-exempt: the glyph is drawn
const ALLOW: &str = ".mesh files allow";
const DENY: &str = ".mesh files deny";
const UNSHARE: &str = ".mesh files unshare";
const WHO_CAN_FETCH: &str = ".mesh files list --effective";
const ALLOW_QUESTION: &str = "Allow every trusted session to fetch files matching:";
const DENY_QUESTION: &str = "Deny every session the files matching:";
const BUILT_IN: &str = "built in";
const NOT_A_RULE: &str = "Highlight one of your rules";
const BUILT_IN_STAYS: &str = "The built-in denies cannot be removed";
const REFUSED: &str = "A share file could not be read, so nothing can be written";
/// How many of the built-in patterns the list names before it stops.
const BUILT_IN_SHOWN: usize = 2;

static ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        verb: Some(Verb::FilesAllow),
        key: "a",
        label: "allow...",
        applies: writable,
        command: |_| Some(format!("{ALLOW} {PATTERN_PLACEHOLDER}")),
        job: |_| Some(Box::new(|cx| Box::pin(async move { allow(&cx).await }))),
        danger: false,
        core_confirms: true,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::FilesDeny),
        key: "D",
        label: "deny...",
        applies: writable,
        command: |_| Some(format!("{DENY} {PATTERN_PLACEHOLDER}")),
        job: |_| Some(Box::new(|cx| Box::pin(async move { deny(&cx).await }))),
        danger: false,
        core_confirms: true,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::FilesUnshare),
        key: "u",
        label: "unshare",
        applies: |target, _| unshare_args(target).map(drop),
        command: |target| unshare_line(&unshare_args(target).ok()?),
        job: |target| {
            let args = unshare_args(target).ok()?;
            Some(Box::new(move |cx| {
                Box::pin(async move { unshare(&cx, args).await })
            }))
        },
        danger: true,
        core_confirms: true,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::FilesList),
        key: "w",
        label: "who can fetch what",
        applies: |_, _| Ok(()),
        command: |target| {
            Some(match fetcher(target) {
                Some(peer) => format!("{WHO_CAN_FETCH} --peer {peer}"),
                None => WHO_CAN_FETCH.to_string(),
            })
        },
        job: |target| {
            let peer = fetcher(target);
            Some(Box::new(move |cx| {
                Box::pin(async move {
                    let args = FilesListArgs::Own {
                        peer,
                        effective: true,
                        all: false,
                    };
                    list_core(&cx, args, Consent::Yes).await
                })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
        opens: None,
    },
];

pub(crate) fn actions() -> &'static [ActionSpec] {
    ACTIONS
}

/// A refused share file stops every write, so nothing is asked that would fail.
fn writable(target: &Target<'_>, _: &PopupCx) -> Result<(), &'static str> {
    match target.view.shares.refusal {
        Some(_) => Err(REFUSED),
        None => Ok(()),
    }
}

fn rule<'a>(target: &Target<'a>) -> Result<&'a ShareRule, &'static str> {
    match target.key {
        Some(RowKey::Share(Some(index))) => target.view.shares.rules.get(*index).ok_or(NOT_A_RULE),
        Some(RowKey::Share(None)) => Err(BUILT_IN_STAYS),
        _ => Err(NOT_A_RULE),
    }
}

/// The text a rule is written under, which `.mesh files unshare` names it by.
fn pattern_of(kind: &ShareKind) -> &str {
    match kind {
        ShareKind::Allow { pattern, .. } | ShareKind::Deny { pattern } => pattern,
        ShareKind::Override { path } => path,
    }
}

/// The highlighted rule's own file. When the other file holds the same text
/// too, no file is named, which `.mesh files unshare` reads as both, listed in
/// one question.
fn unshare_args(target: &Target<'_>) -> Result<FilesUnshareArgs, &'static str> {
    let rule = rule(target)?;
    let pattern = pattern_of(&rule.kind);
    let in_both = target
        .view
        .shares
        .rules
        .iter()
        .any(|other| other.layer != rule.layer && pattern_of(&other.kind) == pattern);
    let scope = match (in_both, rule.layer) {
        (true, _) => WriteScope::Auto,
        (false, ShareLayer::Global) => WriteScope::Global,
        (false, ShareLayer::Workspace) => WriteScope::Workspace,
    };
    Ok(FilesUnshareArgs {
        pattern: pattern.to_string(),
        scope,
    })
}

/// `None` for a pattern no command line can spell; the action still runs.
fn unshare_line(args: &FilesUnshareArgs) -> Option<String> {
    let flag = match args.scope {
        WriteScope::Auto => "",
        WriteScope::Global => " --global",
        WriteScope::Workspace => " --workspace",
    };
    Some(format!(
        "{UNSHARE} {}{flag}",
        quoted_pattern(&args.pattern)?
    ))
}

/// Who the highlighted allow names, by the hash its file holds; anyone else
/// is asked about every trusted session.
fn fetcher(target: &Target<'_>) -> Option<String> {
    let rule = rule(target).ok()?;
    let ShareKind::Allow { with, .. } = &rule.kind else {
        return None;
    };
    match with {
        ShareWith::EveryTrusted => None,
        ShareWith::User(id) => Some(id.as_str().to_string()),
        ShareWith::Session(id) => Some(id.as_str().to_string()),
        ShareWith::Unknown(hash) => Some(hash.clone()),
    }
}

/// `.mesh files allow` with no flag: the preview it prints is the question,
/// and the core writes to the file that preview named.
async fn allow(cx: &CoreCx<'_>) -> Result<CoreOutcome> {
    let Some(pattern) = asked_text(cx, ALLOW_QUESTION)? else {
        return Ok(CoreOutcome::empty());
    };
    let args = FilesAllowArgs {
        pattern,
        scope: WriteScope::Auto,
        peer: None,
        force: false,
    };
    let preview = allow_confirm(cx.app, &args)?;
    let args = FilesAllowArgs {
        scope: preview.scope,
        ..args
    };
    confirmed(cx, preview.confirm, |consent| allow_core(cx, args, consent)).await
}

/// `.mesh files deny` with no flag, asked as `allow` is.
async fn deny(cx: &CoreCx<'_>) -> Result<CoreOutcome> {
    let Some(pattern) = asked_text(cx, DENY_QUESTION)? else {
        return Ok(CoreOutcome::empty());
    };
    let args = FilesDenyArgs {
        pattern,
        scope: WriteScope::Auto,
    };
    let preview = deny_confirm(cx.app, &args)?;
    let args = FilesDenyArgs {
        scope: preview.scope,
        ..args
    };
    confirmed(cx, preview.confirm, |consent| deny_core(cx, args, consent)).await
}

/// An unshare that removed the rule from one file and failed on the next
/// leads its error with the removals already written, since the banner shows
/// an error alone; the failure stays the cause under them.
async fn unshare(cx: &CoreCx<'_>, args: FilesUnshareArgs) -> Result<CoreOutcome> {
    let confirm = unshare_confirm(cx.app, &args)?.confirm;
    confirmed(cx, confirm, |consent| unshare_core(cx, args, consent))
        .await
        .map_err(|err| match err.downcast::<UnsharePartlyDone>() {
            Ok(partly) => partly.err.context(partly.removed.join("\n")),
            Err(err) => err,
        })
}

/// The rules of the workspace file, then the global file's, each in file
/// order, and last the built-in denies.
fn rules(view: &MeshView, _: SystemTime) -> Tree {
    let shares = &view.shares;
    let mut rows: Vec<FlatRow> = [ShareLayer::Workspace, ShareLayer::Global]
        .into_iter()
        .flat_map(|layer| {
            shares
                .rules
                .iter()
                .enumerate()
                .filter(move |(_, rule)| rule.layer == layer)
        })
        .map(|(index, rule)| rule_row(view, index, rule))
        .collect();
    rows.push(built_in_row(shares.builtin_deny));
    tree::flat(rows)
}

fn verb(kind: &ShareKind) -> &'static str {
    match kind {
        ShareKind::Allow { .. } => "allow",
        ShareKind::Deny { .. } => "deny",
        ShareKind::Override { .. } => "override",
    }
}

/// The verb padded so the patterns after `allow` and `deny` line up.
fn headline(verb: &str, pattern: &str) -> String {
    format!("{verb:<6} {pattern}")
}

fn layer_word(layer: ShareLayer) -> &'static str {
    match layer {
        ShareLayer::Global => "global",
        ShareLayer::Workspace => "workspace",
    }
}

fn rule_row(view: &MeshView, index: usize, rule: &ShareRule) -> FlatRow {
    let text = headline(verb(&rule.kind), &printable(pattern_of(&rule.kind)));
    let note = match &rule.kind {
        ShareKind::Allow { with, .. } => audience(view, with),
        ShareKind::Deny { .. } | ShareKind::Override { .. } => String::new(),
    };
    let scope_tone = match rule.kind {
        ShareKind::Deny { .. } => Tone::Danger,
        ShareKind::Allow { .. } | ShareKind::Override { .. } => Tone::Faded,
    };
    let scope = layer_word(rule.layer);
    FlatRow {
        key: RowKey::Share(Some(index)),
        label: format!("{text} {note} {scope} {index}"),
        lead: (RULE_MARK.to_string(), Tone::Faded),
        text,
        note,
        tag: vec![(scope.to_string(), scope_tone)],
    }
}

/// Who an allow lets fetch, in the few words a row has room for.
fn audience(view: &MeshView, with: &ShareWith) -> String {
    match with {
        ShareWith::EveryTrusted => "every trusted session".to_string(),
        ShareWith::User(id) => format!("only {}", user_name(view, id)),
        ShareWith::Session(id) => format!("only {}", Sender::of(view, id).session),
        ShareWith::Unknown(hash) => format!("only {}", printable(UserId::new(hash).short())),
    }
}

fn user_name(view: &MeshView, id: &UserId) -> String {
    view.people
        .iter()
        .find(|person| person.id == *id)
        .map_or_else(|| printable(id.short()), |person| printable(&person.name))
}

fn built_in_text(patterns: &[&str]) -> String {
    let shown = patterns.iter().take(BUILT_IN_SHOWN).copied();
    let mut parts: Vec<&str> = shown.collect();
    if patterns.len() > BUILT_IN_SHOWN {
        parts.push(MORE);
    }
    headline("deny", &parts.join(", "))
}

fn built_in_row(patterns: &[&str]) -> FlatRow {
    let text = built_in_text(patterns);
    FlatRow {
        key: RowKey::Share(None),
        label: format!("{text} {BUILT_IN}"),
        lead: (RULE_MARK.to_string(), Tone::Faded),
        text,
        note: BUILT_IN.to_string(),
        tag: vec![("always".to_string(), Tone::Danger)],
    }
}

/// The key `load_detail` counts a rule's matches under: its pattern, while
/// the view has not counted it.
fn detail_key(target: &Target<'_>) -> Option<String> {
    let rule = rule(target).ok()?;
    let pattern = pattern_of(&rule.kind);
    (!target.view.share_matches.contains_key(pattern)).then(|| pattern.to_string())
}

fn detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    match target.key? {
        RowKey::Share(None) => Some(built_in_pane(&target.view.shares, tone)),
        RowKey::Share(Some(_)) => Some(rule_pane(target.view, rule(target).ok()?, tone)),
        _ => None,
    }
}

/// A rule: what it reaches, who it lets in, the file it lives in and how many
/// files it matches, once they are counted.
fn rule_pane(view: &MeshView, rule: &ShareRule, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let pattern = printable(pattern_of(&rule.kind));
    let strong = tone(Tone::Name);
    let facts = match &rule.kind {
        ShareKind::Allow { with, .. } => Section::new("")
            .field_styled("Shares", format!("files matching {pattern}"), strong)
            .field_line("With", with_line(view, with, tone)),
        ShareKind::Deny { .. } => Section::new("")
            .field_styled("Denies", format!("files matching {pattern}"), strong)
            .field_styled("From", "every session, whatever an allow says", strong),
        ShareKind::Override { .. } => Section::new("").field_styled(
            "Lifts",
            format!("the built-in deny for {pattern}"),
            strong,
        ),
    };
    let file = match rule.layer {
        ShareLayer::Global => &view.shares.global_file,
        ShareLayer::Workspace => &view.shares.workspace_file,
    };
    let lives_in = file.as_deref().map_or_else(
        || layer_word(rule.layer).to_string(),
        |file| printable(&home_relative(file)),
    );
    let facts = facts
        .field_styled("Lives in", lives_in, strong)
        .field_line("Matches", matches_line(view, pattern_of(&rule.kind), tone));
    let removing = match rule.kind {
        ShareKind::Allow { .. } => {
            "Removing it stops new fetches; files already fetched stay with them."
        }
        ShareKind::Deny { .. } => "Removing it lets the allows that match reach these files.",
        ShareKind::Override { .. } => "Removing it puts the built-in deny back.",
    };
    DetailPane::new(headline(verb(&rule.kind), &pattern))
        .ruled()
        .title_style(strong.add_modifier(Modifier::BOLD))
        .status(Span::styled("rule", tone(Tone::Faded)))
        .footer(RULE_FOOTER)
        .section(facts)
        .section(note(Section::new("").rule(), removing, tone))
}

fn with_line(view: &MeshView, with: &ShareWith, tone: &dyn Fn(Tone) -> Style) -> Line<'static> {
    let (who, reach) = match with {
        ShareWith::EveryTrusted => ("every trusted session".to_string(), None),
        ShareWith::User(id) => (user_name(view, id), Some("every session")),
        ShareWith::Session(id) => {
            let sender = Sender::of(view, id);
            (
                format!("{} ({})", sender.session, sender.user),
                Some("this session only"),
            )
        }
        ShareWith::Unknown(hash) => (
            printable(UserId::new(hash).short()),
            Some("no one you know"),
        ),
    };
    let mut spans = vec![Span::styled(who, tone(Tone::Name))];
    spans.extend(reach.map(|reach| Span::styled(format!("{SEPARATOR}{reach}"), tone(Tone::Faded))));
    Line::from(spans)
}

/// How many files the pattern reaches and the first of them, as the detail
/// load counted them, or that it is still counting.
fn matches_line(view: &MeshView, pattern: &str, tone: &dyn Fn(Tone) -> Style) -> Line<'static> {
    match view.share_matches.get(pattern) {
        None => Line::from(Span::styled(COUNTING, tone(Tone::Faded))),
        Some(Err(why)) => Line::from(Span::styled(
            format!("could not count: {}", printable(why)),
            tone(Tone::Faded),
        )),
        Some(Ok(matches)) => {
            let mut spans = vec![Span::styled(match_count(matches), tone(Tone::Name))];
            if !matches.paths.is_empty() {
                spans.push(Span::styled(
                    format!("{SEPARATOR}{}", sample_paths(&matches.paths)),
                    tone(Tone::Faded),
                ));
            }
            Line::from(spans)
        }
    }
}

fn match_count(matches: &ShareMatches) -> String {
    let count = matches.count;
    let files = if count == 1 { "file" } else { "files" };
    match matches.bound {
        MatchBound::Exact => format!("{count} {files}"),
        MatchBound::AtLeast => format!("at least {count} {files}"),
        MatchBound::MoreThan => format!("more than {count} files"),
    }
}

/// The first path in full and each later one without the directory it shares
/// with the first, so a few siblings fit the pane's line.
fn sample_paths(paths: &[String]) -> String {
    let Some((first, rest)) = paths.split_first() else {
        return String::new();
    };
    let dir = first.rfind('/').map_or("", |at| &first[..=at]);
    let rest = rest
        .iter()
        .map(|path| printable(path.strip_prefix(dir).unwrap_or(path)));
    std::iter::once(printable(first))
        .chain(rest)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The patterns coyote denies whatever the share files say, and why nothing
/// is shared when a share file was refused.
fn built_in_pane(shares: &Shares, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let strong = tone(Tone::Name);
    let facts = Section::new("")
        .field_styled("Denies", shares.builtin_deny.join(", "), strong)
        .field_styled("Applies", "always, whatever the share files say", strong);
    let said = match &shares.refusal {
        Some(refusal) => format!(
            "A share file could not be read, so nothing is shared: {}",
            printable(refusal)
        ),
        None => "No allow reaches these files unless an override in a share file lifts the deny."
            .to_string(),
    };
    DetailPane::new(built_in_text(shares.builtin_deny))
        .ruled()
        .title_style(strong.add_modifier(Modifier::BOLD))
        .status(Span::styled(BUILT_IN, tone(Tone::Faded)))
        .footer(BUILT_IN_FOOTER)
        .section(facts)
        .section(note(Section::new("").rule(), &said, tone))
}

#[cfg(test)]
mod tests {
    use super::super::super::test_support::{
        CX, draw_state, loaded, open_on, press, select, state_of,
    };
    use super::super::super::tests::hint_keys;
    use super::super::super::{Detail, Tab, fixtures, view};
    use super::*;
    use crate::config::AppState;
    use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
    use crate::repl::mesh::{COMMANDS, Confirm, ShareMatches};
    use crate::tui::Command;
    use crate::tui::keys::{HelpContext, KEY_HELP, OverlayKind, PopupPane};
    use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crate::utils::create_abort_signal;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use std::sync::mpsc;

    const INJECTED: &str = "\u{1b}[2J\u{1b}]0;owned\u{7}x\u{9b}31m\u{8}\u{0}y";
    /// The keys the frame keeps for itself, and the one that opens the details.
    const FRAME_KEYS: [&str; 6] = ["h", "l", "v", "c", "j", "d"];
    const PARSER: &str = "src/parser/**";

    /// The fixture's rules, by their place in the view's rules.
    fn parser() -> RowKey {
        RowKey::Share(Some(0))
    }

    fn vault() -> RowKey {
        RowKey::Share(Some(1))
    }

    fn docs() -> RowKey {
        RowKey::Share(Some(2))
    }

    fn built_in() -> RowKey {
        RowKey::Share(None)
    }

    /// The fixture with the global file under the home directory, where the
    /// pane names it from `~`.
    fn shares_view() -> MeshView {
        fixtures::view_with(|view| {
            if let Some(home) = dirs::home_dir() {
                view.shares.global_file = Some(home.join(".config/coyote/mesh/shares.yaml"));
            }
        })
    }

    fn counted(count: usize, bound: MatchBound, paths: &[&str]) -> Detail {
        Detail {
            matches: Ok(ShareMatches {
                count,
                bound,
                paths: paths.iter().map(|path| path.to_string()).collect(),
            }),
        }
    }

    fn parser_counted() -> Detail {
        counted(
            3,
            MatchBound::Exact,
            &[
                "src/parser/mod.rs",
                "src/parser/lexer.rs",
                "src/parser/tests.rs",
            ],
        )
    }

    fn target<'a>(view: &'a MeshView, key: &'a RowKey) -> Target<'a> {
        Target {
            key: Some(key),
            view,
            now: fixtures::now(),
        }
    }

    fn spec(key: &str) -> &'static ActionSpec {
        actions()
            .iter()
            .find(|spec| spec.key == key)
            .unwrap_or_else(|| panic!("no action is keyed {key}"))
    }

    /// The area open on My shares, the parser rule's matches loaded and `key`
    /// highlighted.
    fn my_shares_on(width: u16, height: u16, view: MeshView, key: &RowKey) -> Harness {
        let mut harness = open_on(width, height, view);
        for _ in 0..3 {
            press(&mut harness, KeyCode::Tab);
        }
        for _ in 0..2 {
            press(&mut harness, KeyCode::Char('v'));
        }
        harness.draw();
        let state = state_of(&mut harness);
        assert_eq!(state.tab, Tab::Shares);
        state.set_detail(PARSER, parser_counted());
        select(state, key);
        harness.draw();
        harness
    }

    fn token_screen(harness: &mut Harness, width: u16, height: u16) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    fn send(harness: &mut Harness, code: KeyCode) -> Option<Command> {
        harness
            .app
            .handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    #[test]
    fn my_shares_snapshots() {
        let mut harness = my_shares_on(120, 36, shares_view(), &parser());
        insta::assert_snapshot!("shares_rules_120x36", harness.draw());
        insta::assert_snapshot!(
            "shares_rules_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );

        let mut harness = my_shares_on(80, 24, shares_view(), &parser());
        insta::assert_snapshot!("shares_rules_80x24", harness.draw());

        let mut harness = my_shares_on(120, 36, shares_view(), &built_in());
        insta::assert_snapshot!("shares_builtin_deny_120x36", harness.draw());
        insta::assert_snapshot!(
            "shares_builtin_deny_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );
        let mut harness = my_shares_on(80, 24, shares_view(), &built_in());
        insta::assert_snapshot!("shares_builtin_deny_80x24", harness.draw());

        let refused = || {
            fixtures::view_with(|view| {
                view.shares.rules.clear();
                view.shares.refusal = Some("the global share file is not valid YAML".to_string());
            })
        };
        let mut harness = my_shares_on(120, 36, refused(), &built_in());
        insta::assert_snapshot!("shares_refused_file_120x36", harness.draw());
        insta::assert_snapshot!(
            "shares_refused_file_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );
        let mut harness = my_shares_on(80, 24, refused(), &built_in());
        insta::assert_snapshot!("shares_refused_file_80x24", harness.draw());
    }

    /// The area on My shares with the preview the allow core asks with open
    /// over it.
    fn allow_preview_on(width: u16, height: u16) -> Harness {
        let mut harness = my_shares_on(width, height, shares_view(), &parser());
        assert!(matches!(
            send(&mut harness, KeyCode::Char('a')),
            Some(Command::RunPopup(_))
        ));
        let confirm = Confirm::Preview {
            token: "f".repeat(64),
            text: "`docs/*.md` matches 2 file(s) under ~/src/coyote.\nWould allow `docs/*.md` for every trusted session; written to ~/.config/coyote/mesh/shares.yaml."
                .into(),
        };
        let (reply, _answer) = mpsc::channel();
        let state = state_of(&mut harness);
        assert!(
            state
                .take_question(Box::new(confirm.prompt_request()), reply)
                .is_ok()
        );
        assert_eq!(state.pane(), PopupPane::Dialog);
        harness
    }

    #[test]
    fn the_allow_preview_shows_over_my_shares() {
        let mut harness = allow_preview_on(120, 36);
        insta::assert_snapshot!("shares_allow_preview_over_tab_120x36", harness.draw());
        insta::assert_snapshot!(
            "shares_allow_preview_over_tab_tokens_120x36",
            token_screen(&mut harness, 120, 36)
        );
        let mut harness = allow_preview_on(80, 24);
        insta::assert_snapshot!("shares_allow_preview_over_tab_80x24", harness.draw());
    }

    #[test]
    fn the_list_holds_each_rule_then_the_built_in_denies() {
        let shown: Vec<RowKey> = rules(&fixtures::view(), fixtures::now())
            .visible(&Default::default())
            .map(|row| row.key.clone())
            .collect();
        assert_eq!(shown, [docs(), parser(), vault(), built_in()]);

        let refused = fixtures::view_with(|view| {
            view.shares.rules.clear();
            view.shares.refusal = Some("unreadable".to_string());
        });
        let shown: Vec<RowKey> = rules(&refused, fixtures::now())
            .visible(&Default::default())
            .map(|row| row.key.clone())
            .collect();
        assert_eq!(shown, [built_in()]);
    }

    #[test]
    fn a_deny_and_the_built_in_denies_carry_the_danger_tone() {
        let view = fixtures::view();
        let tree = rules(&view, fixtures::now());
        let tones = |key: &RowKey| -> Vec<Tone> {
            let at = tree.position(key).unwrap();
            tree.row(at).tag.iter().map(|(_, tone)| *tone).collect()
        };
        assert_eq!(tones(&vault()), [Tone::Danger]);
        assert_eq!(tones(&built_in()), [Tone::Danger]);
        assert_eq!(tones(&parser()), [Tone::Faded]);
        assert_eq!(tones(&docs()), [Tone::Faded]);
    }

    #[test]
    fn matches_come_from_the_detail_load_and_never_from_the_view() {
        let mut state = loaded(fixtures::view());
        assert!(state.view.as_ref().unwrap().view.share_matches.is_empty());
        for _ in 0..3 {
            state.on_key(PopupKey::Tab, &CX);
        }
        state.on_key(PopupKey::Act('v'), &CX);
        assert!(matches!(
            state.on_key(PopupKey::Act('v'), &CX),
            PopupOutcome::LoadDetail(key) if key == "docs/**"
        ));
        draw_state(&state);
        assert!(matches!(
            state.on_key(PopupKey::Down, &CX),
            PopupOutcome::LoadDetail(key) if key == PARSER
        ));

        state.set_detail(PARSER, parser_counted());
        let held = &state.view.as_ref().unwrap().view.share_matches;
        assert_eq!(held.get(PARSER), Some(&parser_counted().matches));
        draw_state(&state);
        state.on_key(PopupKey::Up, &CX);
        draw_state(&state);
        assert!(matches!(
            state.on_key(PopupKey::Down, &CX),
            PopupOutcome::None
        ));

        select(&mut state, &built_in());
        let key = built_in();
        let data = state.view.as_ref().unwrap();
        assert_eq!(detail_key(&target(&data.view, &key)), None);
    }

    #[tokio::test]
    async fn the_load_leaves_the_matches_uncounted() {
        let view = view::load(&AppState::test_default()).await.unwrap();
        assert!(view.share_matches.is_empty());
    }

    #[test]
    fn a_reload_keeps_the_counts_already_loaded() {
        let mut state = loaded(fixtures::view());
        state.set_detail(PARSER, parser_counted());
        state.set_data(super::super::super::Data {
            view: Box::new(fixtures::view()),
            read_at: fixtures::now(),
            app: None,
        });
        let held = &state.view.as_ref().unwrap().view.share_matches;
        assert!(held.contains_key(PARSER));
    }

    #[test]
    fn a_reload_drops_a_count_that_failed_so_it_is_asked_again() {
        let mut state = loaded(fixtures::view());
        state.set_detail(PARSER, parser_counted());
        let failed = Detail {
            matches: Err("no share root".to_string()),
        };
        state.set_detail("docs/**", failed);
        state.set_data(super::super::super::Data {
            view: Box::new(fixtures::view()),
            read_at: fixtures::now(),
            app: None,
        });
        let held = &state.view.as_ref().unwrap().view.share_matches;
        assert!(held.contains_key(PARSER));
        assert!(!held.contains_key("docs/**"));
    }

    fn ran() -> RunResult {
        RunResult {
            output: String::new(),
            error: None,
            cancelled: false,
        }
    }

    /// A job's result on My shares drops every count, and the next tick asks
    /// once for the highlighted rule's.
    #[test]
    fn a_result_on_my_shares_drops_the_counts_and_asks_again() {
        let mut harness = my_shares_on(120, 36, shares_view(), &parser());
        let state = state_of(&mut harness);
        state.set_detail("docs/**", parser_counted());
        state.on_result(ran());
        assert!(state.view.as_ref().unwrap().view.share_matches.is_empty());
        assert!(matches!(
            state.on_tick(&CX),
            PopupOutcome::LoadDetail(key) if key == PARSER
        ));
        assert!(matches!(state.on_tick(&CX), PopupOutcome::None));
    }

    #[test]
    fn a_result_on_another_tab_keeps_the_counts() {
        let mut state = loaded(fixtures::view());
        state.set_detail(PARSER, parser_counted());
        state.on_result(ran());
        assert!(
            state
                .view
                .as_ref()
                .unwrap()
                .view
                .share_matches
                .contains_key(PARSER)
        );
        assert!(matches!(state.on_tick(&CX), PopupOutcome::None));
    }

    /// Each bound reads differently, and a count of one reads apart from the
    /// bound that may hide more.
    #[test]
    fn the_count_is_worded_from_its_bound() {
        let line = |count, bound| {
            let Detail { matches } = counted(count, bound, &[]);
            match_count(&matches.unwrap())
        };
        let exact = line(1, MatchBound::Exact);
        let at_least = line(1, MatchBound::AtLeast);
        let more_than = line(100, MatchBound::MoreThan);
        assert!(
            exact.contains('1') && at_least.contains('1'),
            "{exact} {at_least}"
        );
        assert!(more_than.contains("100"), "{more_than}");
        assert_ne!(exact, at_least);
        assert_ne!(line(2, MatchBound::Exact), line(2, MatchBound::AtLeast));
        assert_ne!(line(100, MatchBound::Exact), more_than);
    }

    fn pane_text(view: &MeshView, key: &RowKey) -> String {
        let mut pane = detail(&target(view, key), &|_| Style::new()).expect("the row has a pane");
        let area = ratatui::layout::Rect::new(0, 0, 160, 30);
        let mut buf = ratatui::buffer::Buffer::empty(area);
        ratatui::widgets::Widget::render(
            crate::tui::popups::kit::detail::DetailView {
                pane: &mut pane,
                actions: None,
                theme: &crate::tui::theme::Theme::fallback(false),
            },
            area,
            &mut buf,
        );
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn a_rule_pane_counts_once_the_detail_lands() {
        let waiting = pane_text(&fixtures::view(), &parser());
        assert!(waiting.contains(COUNTING), "{waiting}");
        let view = fixtures::view_with(|view| {
            view.share_matches
                .insert(PARSER.to_string(), parser_counted().matches);
        });
        let counted = pane_text(&view, &parser());
        assert!(!counted.contains(COUNTING), "{counted}");
        assert!(counted.contains("src/parser/mod.rs"), "{counted}");
        assert!(counted.contains("Maki"), "{counted}");
        let refused = fixtures::view_with(|view| {
            view.share_matches
                .insert(PARSER.to_string(), Err("no share root".to_string()));
        });
        let refused = pane_text(&refused, &parser());
        assert!(refused.contains("no share root"), "{refused}");
    }

    #[test]
    fn a_refused_file_is_said_on_the_built_in_pane_and_stops_the_writes() {
        let reason = "the global share file is not valid YAML";
        let view = fixtures::view_with(|view| {
            view.shares.rules.clear();
            view.shares.refusal = Some(reason.to_string());
        });
        assert!(pane_text(&view, &built_in()).contains(reason));
        assert!(!pane_text(&fixtures::view(), &built_in()).contains(reason));
        let key = built_in();
        for key_name in ["a", "D"] {
            assert!((spec(key_name).applies)(&target(&view, &key), &CX).is_err());
            assert!((spec(key_name).applies)(&target(&fixtures::view(), &key), &CX).is_ok());
        }
    }

    #[test]
    fn each_action_reads_its_table() {
        let keys: Vec<&str> = actions().iter().map(|spec| spec.key).collect();
        assert_eq!(keys, ["a", "D", "u", "w"]);
        for key in ["a", "D", "u"] {
            assert!(spec(key).core_confirms, "{key}");
        }
        assert!(spec("u").danger);
        assert!(!spec("w").core_confirms);

        let view = fixtures::view();
        let unshare = spec("u");
        for key in [parser(), vault(), docs()] {
            assert_eq!((unshare.applies)(&target(&view, &key), &CX), Ok(()));
            assert!((unshare.job)(&target(&view, &key)).is_some());
        }
        assert_eq!(
            (unshare.applies)(&target(&view, &built_in()), &CX),
            Err(BUILT_IN_STAYS)
        );
        assert!((unshare.job)(&target(&view, &built_in())).is_none());
        let scope = |view: &MeshView, key: &RowKey| unshare_args(&target(view, key)).unwrap().scope;
        assert_eq!(scope(&view, &parser()), WriteScope::Global);
        assert_eq!(scope(&view, &docs()), WriteScope::Workspace);
        let in_both = fixtures::view_with(|view| {
            view.shares.rules.push(ShareRule {
                layer: ShareLayer::Workspace,
                kind: ShareKind::Deny {
                    pattern: PARSER.to_string(),
                },
            });
        });
        assert_eq!(scope(&in_both, &parser()), WriteScope::Auto);

        let maki = fixtures::user_id("Maki");
        assert_eq!(
            fetcher(&target(&view, &parser())).as_deref(),
            Some(maki.as_str())
        );
        assert_eq!(fetcher(&target(&view, &docs())), None);
        assert_eq!(fetcher(&target(&view, &built_in())), None);
    }

    #[test]
    fn each_command_is_spelled_as_its_verbs_usage() {
        let view = fixtures::view();
        for key in [parser(), vault(), docs()] {
            for spec in actions() {
                let line =
                    (spec.command)(&target(&view, &key)).expect("each action names its command");
                let verb = COMMANDS
                    .iter()
                    .find(|verb| line.starts_with(&format!(".mesh {} {}", verb.group, verb.verb)))
                    .unwrap_or_else(|| panic!("no verb runs {line}"));
                for flag in line
                    .split_whitespace()
                    .filter(|word| word.starts_with("--"))
                {
                    assert!(verb.usage.contains(flag), "{line}: {}", verb.usage);
                }
            }
        }
    }

    /// The unshare line carries the pattern as the parser reads it back; a
    /// pattern it cannot spell gets no line and still unshares.
    #[test]
    fn the_unshare_line_quotes_the_pattern_and_skips_one_it_cannot_spell() {
        let with = |pattern: &str| {
            fixtures::view_with(|view| {
                view.shares.rules[0].kind = ShareKind::Deny {
                    pattern: pattern.to_string(),
                };
            })
        };
        let spaced = with("my notes/*.md");
        let line = (spec("u").command)(&target(&spaced, &parser())).expect("a line");
        assert!(
            line.contains(&quoted_pattern("my notes/*.md").unwrap()),
            "{line}"
        );

        let quoted = with("say \"hi\" there/*");
        assert_eq!((spec("u").command)(&target(&quoted, &parser())), None);
        assert!((spec("u").job)(&target(&quoted, &parser())).is_some());
    }

    #[test]
    fn no_action_claims_a_key_the_frame_keeps() {
        for spec in actions() {
            assert!(!FRAME_KEYS.contains(&spec.key), "{}", spec.key);
        }
    }

    fn cx<'a>(
        app: &'a AppState,
        prompter: &'a ScriptedPrompter,
        abort: &'a crate::utils::AbortSignal,
    ) -> CoreCx<'a> {
        CoreCx {
            app,
            abort,
            prompter,
        }
    }

    /// The pattern is asked first, through the pop-up's prompter; a blank
    /// answer changes nothing and asks no more.
    #[tokio::test]
    async fn allow_and_deny_ask_the_pattern_and_a_blank_one_asks_no_more() {
        let view = fixtures::view();
        let key = parser();
        let app = AppState::test_with(|_| {});
        let abort = create_abort_signal();
        for name in ["a", "D"] {
            let job = (spec(name).job)(&target(&view, &key)).expect("the action has a job");
            let prompter = ScriptedPrompter::new(vec![PromptAnswer::Text("  ".to_string())]);
            assert!(job(cx(&app, &prompter, &abort)).await.is_ok(), "{name}");
            let asked = prompter.requests();
            assert_eq!(asked.len(), 1, "{name}");
            assert_eq!(asked[0].action, PromptAction::Input, "{name}");

            let job = (spec(name).job)(&target(&view, &key)).expect("the action has a job");
            let prompter = ScriptedPrompter::new(vec![PromptAnswer::Text("docs/*.md".to_string())]);
            assert!(job(cx(&app, &prompter, &abort)).await.is_err(), "{name}");
            assert_eq!(prompter.requests().len(), 1, "{name}: no mesh, no preview");
        }
    }

    #[test]
    fn every_key_the_hints_name_does_what_it_says() {
        let keys = hint_keys(SPEC.hints);
        assert!(keys.contains(&"v/1-3"), "{keys:?}");
        for key in keys {
            let mut harness = my_shares_on(120, 36, shares_view(), &parser());
            match key {
                "Tab" => {
                    send(&mut harness, KeyCode::Tab);
                    assert_eq!(state_of(&mut harness).tab, Tab::Me);
                }
                "v/1-3" => {
                    send(&mut harness, KeyCode::Char('v'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Files);
                    send(&mut harness, KeyCode::Char('3'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Shares);
                }
                "Space" => {
                    send(&mut harness, KeyCode::Char(' '));
                    assert!(state_of(&mut harness).menu);
                }
                "?" => {
                    send(&mut harness, KeyCode::Char('?'));
                    assert!(matches!(
                        harness.app.overlay_kind(),
                        Some(OverlayKind::Help)
                    ));
                }
                "Esc" => {
                    send(&mut harness, KeyCode::Esc);
                    assert_eq!(harness.app.top_popup(), None);
                }
                _ if MOVE.starts_with(key) => {
                    send(&mut harness, KeyCode::Down);
                    harness.draw();
                    assert_eq!(
                        state_of(&mut harness).hub.get_mut().selected(),
                        Some(&vault())
                    );
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// The 80-column hint row has no room for `? keys`; the key still works.
    #[test]
    fn the_question_mark_opens_the_key_help_at_80x24() {
        let mut harness = my_shares_on(80, 24, shares_view(), &parser());
        press(&mut harness, KeyCode::Char('?'));
        assert!(matches!(
            harness.app.overlay_kind(),
            Some(OverlayKind::Help)
        ));
    }

    fn footer_key(entry: &str) -> KeyCode {
        KeyCode::Char(entry.chars().next().unwrap())
    }

    /// Each key a pane's footer names, pressed once the pane has the keys;
    /// `u` stays off the built-in denies' footer and does nothing there.
    #[test]
    fn every_key_the_pane_footers_name_does_what_it_says() {
        for (key, footer) in [(parser(), RULE_FOOTER), (built_in(), BUILT_IN_FOOTER)] {
            for entry in footer {
                let mut harness = my_shares_on(120, 36, shares_view(), &key);
                send(&mut harness, KeyCode::Enter);
                let screen = harness.draw();
                assert!(screen.contains(entry), "{entry}:\n{screen}");
                assert!(
                    matches!(
                        send(&mut harness, footer_key(entry)),
                        Some(Command::RunPopup(_))
                    ),
                    "{entry}"
                );
            }
        }
        let mut harness = my_shares_on(120, 36, shares_view(), &built_in());
        assert_eq!(send(&mut harness, KeyCode::Char('u')), None);
    }

    /// Every chord the pop-up rows of `?` name and every action key, pressed
    /// with the parser rule highlighted.
    #[test]
    fn every_key_the_key_help_lists_works_on_my_shares() {
        let chords: Vec<&str> = KEY_HELP
            .iter()
            .filter(|row| row.context == HelpContext::Popups)
            .flat_map(|row| row.keys.split(" / "))
            .flat_map(|keys| match keys {
                "v/1-9" => vec!["v", "1-9"],
                keys => vec![keys],
            })
            .chain(actions().iter().map(|spec| spec.key))
            .collect();
        fn press_chord(
            harness: &mut Harness,
            code: KeyCode,
            modifiers: KeyModifiers,
        ) -> Option<Command> {
            let command = harness.app.handle_key(KeyEvent::new(code, modifiers));
            harness.draw();
            command
        }
        for chord in chords {
            let mut harness = my_shares_on(120, 36, shares_view(), &parser());
            let plain = KeyModifiers::NONE;
            let (code, modifiers, setup) = match chord {
                "j" => (KeyCode::Char('j'), plain, None),
                "k" => (KeyCode::Char('k'), plain, Some(KeyCode::Down)),
                "Down" => (KeyCode::Down, plain, None),
                "Up" => (KeyCode::Up, plain, Some(KeyCode::Down)),
                "PgDn" => (KeyCode::PageDown, plain, None),
                "PgUp" => (KeyCode::PageUp, plain, Some(KeyCode::PageDown)),
                "Right" => (KeyCode::Right, plain, None),
                "Left" => (KeyCode::Left, plain, Some(KeyCode::Right)),
                "Tab" => (KeyCode::Tab, plain, None),
                "Shift+Tab" => (KeyCode::BackTab, KeyModifiers::SHIFT, None),
                "Enter" => (KeyCode::Enter, plain, None),
                "Space" => (KeyCode::Char(' '), plain, None),
                "Alt+M" => (KeyCode::Char('m'), KeyModifiers::ALT, None),
                "Alt+Q" => (KeyCode::Char('q'), KeyModifiers::ALT, None),
                "Ctrl+C" => (KeyCode::Char('c'), KeyModifiers::CONTROL, None),
                "Esc" => (KeyCode::Esc, plain, None),
                "1-9" => (KeyCode::Char('2'), plain, None),
                key => {
                    let mut chars = key.chars();
                    let (Some(c), None) = (chars.next(), chars.next()) else {
                        panic!("no test presses {key}");
                    };
                    (KeyCode::Char(c), plain, None)
                }
            };
            if let Some(setup) = setup {
                press_chord(&mut harness, setup, plain);
            }
            let before = state_of(&mut harness).hub.get_mut().selected().cloned();
            let command = press_chord(&mut harness, code, modifiers);
            let runs = matches!(command, Some(Command::RunPopup(_)));
            match chord {
                "Alt+M" | "Esc" | "q" | "Alt+Q" | "Ctrl+C" => {
                    assert_eq!(harness.app.top_popup(), None, "{chord}");
                    continue;
                }
                "?" => {
                    assert!(
                        matches!(harness.app.overlay_kind(), Some(OverlayKind::Help)),
                        "{chord}"
                    );
                    continue;
                }
                "c" => {
                    assert_eq!(harness.app.top_popup(), None, "{chord}");
                    assert!(
                        harness.app.composer_text().starts_with(ALLOW),
                        "{chord}: {}",
                        harness.app.composer_text()
                    );
                    continue;
                }
                _ => {}
            }
            let state = state_of(&mut harness);
            let highlighted = state.hub.get_mut().selected().cloned();
            match chord {
                "j" | "k" | "Down" | "Up" | "PgDn" | "PgUp" => {
                    assert_ne!(highlighted, before, "{chord}");
                }
                "Right" => assert_eq!(state.pane(), PopupPane::Detail, "{chord}"),
                "Left" => assert_eq!(state.pane(), PopupPane::List, "{chord}"),
                "Tab" => assert_eq!(state.tab, Tab::Me, "{chord}"),
                "Shift+Tab" => assert_eq!(state.tab, Tab::Contacts, "{chord}"),
                "Enter" => {
                    assert!(!runs, "{chord}");
                    assert_eq!(state.pane(), PopupPane::Detail, "{chord}");
                }
                "Space" => assert!(state.menu, "{chord}"),
                "/" => assert_eq!(state.pane(), PopupPane::Filter, "{chord}"),
                "r" => {
                    assert!(command.is_none(), "{chord}");
                    assert_eq!(state.pane(), PopupPane::List, "{chord}");
                    assert_eq!(highlighted, Some(parser()), "{chord}");
                }
                "a" | "D" | "u" | "w" => assert!(runs, "{chord}"),
                "v" => assert_eq!(state.tab, Tab::Files, "{chord}"),
                "1-9" => assert_eq!(state.tab, Tab::Downloaded, "{chord}"),
                key => panic!("nothing checks what {key} does"),
            }
        }
    }

    #[test]
    fn peer_text_never_reaches_the_screen_unescaped() {
        let view = fixtures::view_with(|view| {
            for person in &mut view.people {
                person.name.push_str(INJECTED);
            }
            view.shares.rules.push(ShareRule {
                layer: ShareLayer::Global,
                kind: ShareKind::Allow {
                    pattern: format!("notes{INJECTED}/**"),
                    with: ShareWith::Unknown(format!("ab{INJECTED}")),
                },
            });
            view.share_matches.insert(
                PARSER.to_string(),
                Ok(ShareMatches {
                    count: 1,
                    bound: MatchBound::Exact,
                    paths: vec![format!("src/parser/{INJECTED}.rs")],
                }),
            );
        });
        for key in [parser(), RowKey::Share(Some(3))] {
            let mut harness = my_shares_on(120, 36, view.clone(), &key);
            let screen = harness.draw();
            assert!(
                !screen.chars().any(|c| c.is_control() && c != '\n'),
                "{screen:?}"
            );
        }
    }

    #[cfg(unix)]
    mod live {
        use super::super::super::super::view::{
            TempDir, command_error_text, snapshot_fixture, started_runtime,
        };
        use super::*;
        use crate::config::{CommandPrefix, RequestContext, WorkingMode};
        use crate::testing::TestConfigDirGuard;
        use crate::tui::popups::run::result_banner;
        use serial_test::serial;
        use std::fs;
        use std::sync::Arc;

        /// The error a job's run hands the banner, as the run spells it.
        fn banner_text(err: &anyhow::Error) -> Vec<String> {
            let result = RunResult {
                output: String::new(),
                error: Some(command_error_text(err, CommandPrefix::Dot)),
                cancelled: false,
            };
            result_banner(&result)
                .expect("an error shows a banner")
                .paragraphs
        }

        const DOCS: &str = "version: 1\nallow:\n- pattern: docs/**\n";

        /// Both share files hold `docs/**`; the workspace file sits in a
        /// directory nothing may write to, so the second removal fails after
        /// the first was written.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn a_partly_done_unshare_shows_what_was_removed_and_why_it_stopped() {
            let tag = "tui-shares-partly";
            let _guard = TestConfigDirGuard::new(tag);
            let root = TempDir::new(&format!("{tag}-root"));
            fs::create_dir_all(root.path.join("docs")).unwrap();
            fs::write(root.path.join("docs/a.md"), "a").unwrap();
            let started = started_runtime(tag).await;
            let app = Arc::new(AppState::test_with(|_| {}));
            app.mesh.install(started.runtime.clone()).unwrap();
            let mut snapshot = snapshot_fixture();
            snapshot.cwd = root.path.clone();
            app.mesh.publish(snapshot);
            let (_, locations) = app
                .mesh
                .share_locations(
                    || app.config.mesh.fetch.inbox_dir(),
                    |cache_dir| app.config.mesh.worker.work_root_in(cache_dir),
                )
                .unwrap();
            for file in [&locations.global, &locations.workspace] {
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, DOCS).unwrap();
            }

            let loaded = view::load(&app).await.unwrap();
            assert_eq!(loaded.shares.rules.len(), 2);
            assert!(loaded.share_matches.is_empty());
            let ctx = RequestContext::new(Arc::clone(&app), WorkingMode::Repl);
            let Detail { matches } = super::super::super::super::load_detail(&ctx, "docs/**")
                .await
                .unwrap();
            let matches = matches.unwrap();
            assert_eq!(matches.paths, ["docs/a.md"]);

            let workspace_dir = locations.workspace.parent().unwrap().to_path_buf();
            let writable = fs::metadata(&workspace_dir).unwrap().permissions();
            let mut read_only = writable.clone();
            read_only.set_readonly(true);
            fs::set_permissions(&workspace_dir, read_only).unwrap();

            let global = RowKey::Share(Some(0));
            let job = (spec("u").job)(&target(&loaded, &global)).expect("the rule unshares");
            let prompter = ScriptedPrompter::new(vec![PromptAnswer::Confirmed(true)]);
            let abort = create_abort_signal();
            let Err(err) = job(cx(&app, &prompter, &abort)).await else {
                panic!("the second removal fails");
            };
            fs::set_permissions(&workspace_dir, writable).unwrap();

            assert_eq!(fs::read_to_string(&locations.workspace).unwrap(), DOCS);
            assert!(
                !fs::read_to_string(&locations.global)
                    .unwrap()
                    .contains("docs/**")
            );
            let cause = err
                .chain()
                .nth(1)
                .expect("the write's error stays the cause");
            let shown = banner_text(&err).join("\n");
            let global_file = locations.global.display().to_string();
            let removed_at = shown.find(&global_file).expect("the removal is shown");
            let cause_at = shown.find(&cause.to_string()).expect("the error is kept");
            assert!(removed_at < cause_at, "{shown}");

            assert!(app.mesh.stop().await.unwrap());
            started.relay_handle.abort();
        }
    }
}
