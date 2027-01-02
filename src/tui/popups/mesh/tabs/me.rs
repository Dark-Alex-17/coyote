//! The Me tab: this session on the mesh, the card others see, the envoy that
//! answers for it, its steering, the mesh settings config.yaml holds and the
//! user ID.

use super::super::actions::{ActionSpec, Target};
use super::super::dialogs::invite::{accept_form, invite_form};
use super::super::dialogs::{Body, FlowBody, FlowStep, Modal, OpenModal};
use super::super::tree::{self, MeRow, RowKey, Tone, Tree, printable};
use super::super::view::{
    Activity, Card, EnvoyMemory, Invite, KeptOut, MeshView, Presence, SessionId, ThisSession,
    UserId,
};
use super::super::{MOVE, Tab, glyphs};
use super::{Enter, MenuSpec, Rows, TabSpec};
use crate::config::mesh_config::MeshBrief;
use crate::config::{RequestContext, SteeringSource};
use crate::repl::mesh::{
    Consent, CoreOutcome, ForgetReach, ForgetScope, INVITE_NO_LABEL, NO_OPEN_INVITES, Verb,
    asked_text, brief_core, brief_mode_apply, brief_note_core, confirmed, invite_cancel_core,
    invite_expires_text, invite_made_text, invite_trusts_text, meant_as_code,
    memory_forget_confirm, memory_forget_core, model_steering_hint_text, rotate_identity_confirm,
    rotate_identity_core, show_config_core, status_objective_core, steering_autonomous_apply,
    steering_switch_apply,
};
use crate::tui::cells::age_text;
use crate::tui::popups::kit::actions::command_line;
use crate::tui::popups::kit::detail::{DetailPane, Section};
use crate::tui::popups::kit::dialog::{Dialog, DialogAnswer, DialogOption, DialogView};
use crate::tui::popups::kit::form::{Field, FormDialog, FormDialogView, FormState, Ink};
use crate::tui::popups::kit::frame::HintLadder;
use crate::tui::popups::run::{CoreJob, TypedJob, core_job};
use crate::tui::popups::{PopupKey, PopupOutcome, RunResult};
use crate::tui::theme::Theme;
use anyhow::Result;
#[cfg(not(test))]
use chrono::Local;
use chrono::{DateTime, FixedOffset, Utc};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use std::time::SystemTime;

const HEADER: &str = "This session";
const ON_MESH: &str = "On the mesh";
const CARD: &str = "Your status card";
const ENVOY: &str = "Envoy";
const STEERING: &str = "Steering";
const INVITES: &str = "Invites";
const SETTINGS: &str = "Settings";
const KEY: &str = "User ID";
const TITLE_MARK: &str = "◆"; // debris-exempt: the glyph is drawn
const BETWEEN: &str = " · "; // debris-exempt: the glyph is drawn
const PLACEHOLDER: &str = "\"…\""; // debris-exempt: the glyph is drawn
const MENU_TITLE: &str = "actions";
/// The ellipsis marks a key that asks for more before it acts.
const CARD_FOOTER: &[&str] = &["o set objective…", "O clear objective", "Space more"]; // debris-exempt: the ellipsis is drawn
const ENVOY_FOOTER: &[&str] = &[
    "m mode…",     // debris-exempt: the ellipsis is drawn
    "N set note…", // debris-exempt: the ellipsis is drawn
    "X clear note",
    "F forget all memory…", // debris-exempt: the ellipsis is drawn
];
const LEAVE_FOOTER: &[&str] = &["l leave the mesh…"]; // debris-exempt: the ellipsis is drawn
const KEY_FOOTER: &[&str] = &["R new user ID…"]; // debris-exempt: the ellipsis is drawn
const INVITES_FOOTER: &[&str] = &[
    "a accept a reply code…", // debris-exempt: the ellipsis is drawn
    "n new invite…",          // debris-exempt: the ellipsis is drawn
    "x cancel…",              // debris-exempt: the ellipsis is drawn
    "c command",
];
const LOG_KEY: &str = "l full log";
const THIS_SESSIONS_SETTING: &str = "this session's setting";
const OPT_IN_KEY: &str = "mesh.steering.enabled in config.yaml (read-only here)";
/// What `model_steering_hint_text` puts before its words, which the pane's
/// own field name says instead.
const MODEL_HINT_LABEL: &str = "model: ";
const AUTONOMOUS_OFF_NOTE: &str =
    "Autonomous turns off: a waiting steer goes to your model at its next turn.";
const AUTONOMOUS_ON_NOTE: &str =
    "Autonomous turns on: a waiting steer may start a turn on its own.";
/// The REPL's words for a node that has not opted in to steering.
const NOT_OPTED_IN_NOTE: &str =
    "Steering is off on this Coyote: set mesh.steering.enabled: true in config.yaml.";
const INVITES_NOTE: &str = "Accepting a reply code trusts them and uses up one use. To undo it, revoke their trust from Contacts.";
const CANCEL_TITLE: &str = "Cancel this invite?";
const CANCEL_NOTE: &str =
    "Its code stops working. Someone who already answered it stays as they are.";
const CANCEL_LINE: &str = ".mesh invite cancel";
const SAME_AS: &str = "Same as ";
/// The columns the cancel box takes on a 120-column screen, kept as its
/// share of any other.
const CANCEL_SHARE: u16 = 76;
const NOTE_INDENT: u16 = 2;
/// Room for the longest setting's name, wider than a ruled pane's field names.
const SETTING_NAME_COLUMNS: usize = 15;
/// Room for `Autonomous` and `Your model` and two blanks before their values,
/// narrow enough that the Opt-in row's source fits a two-pane popup at 120x36.
const STEERING_NAME_COLUMNS: usize = 12;
/// How `mesh_settings_rows` shows a setting config.yaml leaves unset.
const UNSET: &str = "null";
/// The config section that names the mesh service, shown as written.
const SERVICE_KEY: &str = "mesh.rnsd";
const NOT_CARD: &str = "Highlight your status card";
const NOT_ENVOY: &str = "Highlight the envoy";
const NOT_STEERING: &str = "Highlight steering";
const ALREADY_ON: &str = "Steering is on in this session already";
const ALREADY_OFF: &str = "Steering is off in this session already";
const NOT_LEAVING: &str = "Highlight On the mesh or Settings";
const NOT_KEY: &str = "Highlight your user ID";
const NOT_INVITES: &str = "Highlight Invites";
const NO_NOTE: &str = "There is no note to clear";
const BRIEF_MODES: [MeshBrief; 3] = [MeshBrief::Auto, MeshBrief::Manual, MeshBrief::Off];
/// Narrower than the other tabs' lists: the rows are short and the panes
/// carry the reading.
const LIST_COLUMNS: u16 = 39;

pub(super) static SPEC: TabSpec = TabSpec {
    actions,
    rows: Rows::Tree(rows),
    hints: HINTS,
    row_hints,
    shows,
    detail,
    on_enter,
    menu: Some(MenuSpec {
        title: |_| MENU_TITLE.to_string(),
        shown: |target, spec, cx| (spec.applies)(target, cx).is_ok(),
        rule_above: |_| false,
    }),
    header: Some(HEADER),
    list_columns: LIST_COLUMNS,
    ..TabSpec::EMPTY
};

const HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "Enter open",
        "Space actions",
        "? keys",
        "Esc close",
    ],
    &["Tab next tab", "Enter open", "Space actions", "Esc close"],
];

const STEERING_HINTS: HintLadder = &[
    &[
        "Tab next tab",
        MOVE,
        "s steering on/off",
        "a autonomous on/off",
        "l log",
        "Space actions",
        "? keys",
        "Esc close",
    ],
    &[
        "Tab next tab",
        "s steering on/off",
        "a autonomous on/off",
        "l log",
        "Space actions",
        "Esc close",
    ],
    &[
        "Tab next tab",
        "s steering on/off",
        "a autonomous on/off",
        "l log",
        "Esc close",
    ],
];

const CANCEL_HINTS: HintLadder = &[
    &["y cancel it", "n keep it", "c command to composer"],
    &["y cancel it", "n keep it"],
];

const PICK_HINTS: HintLadder = &[
    &[
        "↑↓ choose", // debris-exempt: the arrows are the keys
        "Enter this one",
        "c command to composer",
        "Esc keep them",
    ],
    &["Enter this one", "Esc keep them"],
];

static ACTIONS: &[ActionSpec] = &[
    ActionSpec {
        verb: Some(Verb::Status),
        key: "o",
        label: "Set the objective...",
        applies: |target, _| card(target),
        command: |target| {
            card(target).ok()?;
            Some(format!(".mesh status {PLACEHOLDER}"))
        },
        job: |target| {
            card(target).ok()?;
            Some(Box::new(|cx| {
                Box::pin(async move {
                    match asked_text(&cx, "Objective for this session:")? {
                        Some(objective) => {
                            status_objective_core(&cx, Some(&objective), Consent::Yes).await
                        }
                        None => Ok(CoreOutcome::empty()),
                    }
                })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::Status),
        key: "O",
        label: "Clear the objective",
        applies: |target, _| card(target),
        command: |target| {
            card(target).ok()?;
            Some(".mesh status clear".to_string())
        },
        job: |target| {
            card(target).ok()?;
            Some(Box::new(|cx| {
                Box::pin(async move { status_objective_core(&cx, None, Consent::Yes).await })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyBrief),
        key: "m",
        label: "Switch the brief mode...",
        applies: |target, _| envoy(target),
        command: |target| {
            envoy(target).ok()?;
            let next = next_mode(target.view.me.envoy.brief_mode);
            Some(format!(".mesh envoy brief {next}"))
        },
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |target| {
            envoy(target).ok()?;
            let next = next_mode(target.view.me.envoy.brief_mode);
            Some(Box::new(move |ctx| {
                Box::pin(async move {
                    let outcome = brief_mode_apply(ctx, next);
                    Ok(outcome.text.render(ctx.command_prefix()))
                })
            }))
        },
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyBrief),
        key: "N",
        label: "Set the note...",
        applies: |target, _| envoy(target),
        command: |target| {
            envoy(target).ok()?;
            Some(format!(".mesh envoy brief note {PLACEHOLDER}"))
        },
        job: |target| {
            envoy(target).ok()?;
            Some(Box::new(|cx| {
                Box::pin(async move {
                    match asked_text(&cx, "Note for your envoy:")? {
                        Some(note) => brief_note_core(&cx, Some(&note), Consent::Yes).await,
                        None => Ok(CoreOutcome::empty()),
                    }
                })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyBrief),
        key: "X",
        label: "Clear the note",
        applies: |target, _| noted(target),
        command: |target| {
            noted(target).ok()?;
            Some(".mesh envoy brief note clear".to_string())
        },
        job: |target| {
            noted(target).ok()?;
            Some(Box::new(|cx| {
                Box::pin(async move { brief_note_core(&cx, None, Consent::Yes).await })
            }))
        },
        danger: false,
        core_confirms: false,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::EnvoyMemory),
        key: "F",
        label: "Forget all your envoy remembers...",
        applies: |target, _| envoy(target),
        command: |target| {
            envoy(target).ok()?;
            Some(".mesh envoy memory forget all".to_string())
        },
        job: |target| {
            envoy(target).ok()?;
            Some(forget_memory(ForgetScope::All))
        },
        danger: true,
        core_confirms: true,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::SteeringOn),
        key: "s",
        label: "Turn steering on in this session",
        applies: |target, _| turns_switch(target, true),
        command: |target| {
            turns_switch(target, true).ok()?;
            Some(".mesh steering on".to_string())
        },
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |target| {
            turns_switch(target, true).ok()?;
            Some(on_context(steering_switch_apply, true))
        },
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::SteeringOff),
        key: "s",
        label: "Turn steering off in this session",
        applies: |target, _| turns_switch(target, false),
        command: |target| {
            turns_switch(target, false).ok()?;
            Some(".mesh steering off".to_string())
        },
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |target| {
            turns_switch(target, false).ok()?;
            Some(on_context(steering_switch_apply, false))
        },
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::SteeringAutonomous),
        key: "a",
        label: "Turn autonomous turns on or off",
        applies: |target, _| steering(target),
        command: |target| {
            steering(target).ok()?;
            let next = !target.view.steering.session.autonomous;
            Some(format!(".mesh steering autonomous {}", on_off(next)))
        },
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |target| {
            steering(target).ok()?;
            let next = !target.view.steering.session.autonomous;
            Some(on_context(steering_autonomous_apply, next))
        },
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::Off),
        key: "l",
        label: "Leave the mesh...",
        applies: |target, _| leave(target),
        command: |target| {
            leave(target).ok()?;
            Some(".mesh off".to_string())
        },
        job: |_| None,
        danger: true,
        core_confirms: false,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::ConfigRotateIdentity),
        key: "R",
        label: "Get a new user ID...",
        applies: |target, _| key(target),
        command: |target| {
            key(target).ok()?;
            Some(".mesh config rotate-identity".to_string())
        },
        job: |target| {
            key(target).ok()?;
            Some(Box::new(|cx| {
                Box::pin(async move {
                    let confirm = rotate_identity_confirm(&cx)?;
                    confirmed(&cx, confirm, |consent| rotate_identity_core(&cx, consent)).await
                })
            }))
        },
        danger: true,
        core_confirms: true,
        call: |_| None,
        opens: None,
    },
    ActionSpec {
        verb: Some(Verb::InviteAccept),
        key: "a",
        label: "Accept a reply code...",
        applies: |target, _| invites(target),
        command: |target| {
            invites(target).ok()?;
            Some(".mesh invite accept".to_string())
        },
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
        opens: Some(|_| accept_form()),
    },
    ActionSpec {
        verb: Some(Verb::InviteCreate),
        key: "n",
        label: "Make a new invite...",
        applies: |target, _| invites(target),
        command: |target| {
            invites(target).ok()?;
            Some(".mesh invite create".to_string())
        },
        job: |_| None,
        danger: false,
        core_confirms: false,
        call: |_| None,
        opens: Some(|_| invite_form()),
    },
    ActionSpec {
        verb: Some(Verb::InviteCancel),
        key: "x",
        label: "Cancel an invite...",
        applies: |target, _| cancellable(target),
        command: |target| {
            cancellable(target).ok()?;
            let invites = &target.view.invites;
            Some(match invites.as_slice() {
                [only] => format!("{CANCEL_LINE} {}", cancel_word(only, invites)),
                _ => CANCEL_LINE.to_string(),
            })
        },
        job: |_| None,
        danger: true,
        core_confirms: false,
        call: |_| None,
        opens: Some(cancel_invite),
    },
];

pub(crate) fn actions() -> &'static [ActionSpec] {
    ACTIONS
}

/// Forgets what the envoy remembers in `scope` as `.mesh envoy memory forget`
/// does: nothing is asked when it remembers nothing there.
pub(super) fn forget_memory(scope: ForgetScope) -> CoreJob {
    Box::new(move |cx| {
        Box::pin(async move {
            let reach = ForgetReach::read(&cx, &scope)?;
            if let Some(text) = reach.nothing_text(&scope) {
                return Ok(CoreOutcome {
                    text: text.into(),
                    ..CoreOutcome::empty()
                });
            }
            confirmed(&cx, memory_forget_confirm(&reach), |consent| {
                memory_forget_core(&cx, &scope, &reach, consent)
            })
            .await
        })
    })
}

fn on_row(
    target: &Target<'_>,
    rows: &[MeRow],
    elsewhere: &'static str,
) -> Result<(), &'static str> {
    match target.key {
        Some(RowKey::Me(row)) if rows.contains(row) => Ok(()),
        _ => Err(elsewhere),
    }
}

fn card(target: &Target<'_>) -> Result<(), &'static str> {
    on_row(target, &[MeRow::Card], NOT_CARD)
}

fn envoy(target: &Target<'_>) -> Result<(), &'static str> {
    on_row(target, &[MeRow::Envoy], NOT_ENVOY)
}

fn steering(target: &Target<'_>) -> Result<(), &'static str> {
    on_row(target, &[MeRow::Steering], NOT_STEERING)
}

/// The Steering row while this session's switch is not `on` already.
fn turns_switch(target: &Target<'_>, on: bool) -> Result<(), &'static str> {
    steering(target)?;
    match (target.view.steering.session.switch_on, on) {
        (true, true) => Err(ALREADY_ON),
        (false, false) => Err(ALREADY_OFF),
        _ => Ok(()),
    }
}

/// Runs a steering setting's verb body on the context, which alone can save
/// the setting with the session, and says what the verb says.
fn on_context(apply: fn(&mut RequestContext, bool) -> Result<CoreOutcome>, on: bool) -> TypedJob {
    Box::new(move |ctx| {
        Box::pin(async move {
            let outcome = apply(ctx, on)?;
            Ok(outcome.text.render(ctx.command_prefix()))
        })
    })
}

fn on_off(on: bool) -> &'static str {
    if on { "on" } else { "off" }
}

fn noted(target: &Target<'_>) -> Result<(), &'static str> {
    envoy(target)?;
    match target.view.me.envoy.note {
        Some(_) => Ok(()),
        None => Err(NO_NOTE),
    }
}

fn leave(target: &Target<'_>) -> Result<(), &'static str> {
    on_row(target, &[MeRow::OnMesh, MeRow::Settings], NOT_LEAVING)
}

fn key(target: &Target<'_>) -> Result<(), &'static str> {
    on_row(target, &[MeRow::Key], NOT_KEY)
}

fn invites(target: &Target<'_>) -> Result<(), &'static str> {
    on_row(target, &[MeRow::Invites], NOT_INVITES)
}

fn cancellable(target: &Target<'_>) -> Result<(), &'static str> {
    invites(target)?;
    match target.view.invites.is_empty() {
        true => Err(NO_OPEN_INVITES),
        false => Ok(()),
    }
}

/// The mode `m` switches to, each in turn.
fn next_mode(mode: MeshBrief) -> MeshBrief {
    match mode {
        MeshBrief::Auto => MeshBrief::Manual,
        MeshBrief::Manual => MeshBrief::Off,
        MeshBrief::Off => MeshBrief::Auto,
    }
}

/// Enter on the envoy shows the brief it serves and on the settings what
/// `.mesh config show` lists; the other rows only give their pane the keys.
fn on_enter(target: &Target<'_>) -> Option<Enter> {
    match target.key? {
        RowKey::Me(MeRow::Envoy) => Some(Enter::Run(Box::new(|cx| {
            Box::pin(async move { brief_core(&cx, Consent::Yes).await })
        }))),
        RowKey::Me(MeRow::Settings) => Some(Enter::Run(Box::new(|cx| {
            Box::pin(async move { show_config_core(&cx, Consent::Yes).await })
        }))),
        _ => None,
    }
}

/// `l` on Steering opens the full log.
fn shows(target: &Target<'_>, key: char) -> Option<Tab> {
    (key == 'l' && steering(target).is_ok()).then_some(Tab::Steers)
}

fn row_hints(target: &Target<'_>) -> Option<HintLadder<'static>> {
    steering(target).is_ok().then_some(STEERING_HINTS)
}

fn rows(view: &MeshView, _now: SystemTime) -> Tree {
    let online = Tone::Presence(Presence::Online);
    let row = |key, text, tag| tree::leaf_row(RowKey::Me(key), Vec::new(), text, Tone::Name, tag);
    Tree::of(vec![
        tree::leaf_row(
            RowKey::Me(MeRow::OnMesh),
            vec![(glyphs::presence(Presence::Online).to_string(), online)],
            ON_MESH,
            Tone::Name,
            vec![(format!("{} online", view.online()), online)],
        ),
        row(MeRow::Card, CARD, Vec::new()),
        row(
            MeRow::Envoy,
            ENVOY,
            vec![(view.me.envoy.brief_mode.to_string(), Tone::Faded)],
        ),
        row(MeRow::Steering, STEERING, steering_tag(view)),
        row(MeRow::Invites, INVITES, tree::invites_tag(view)),
        row(MeRow::Settings, SETTINGS, Vec::new()),
        row(MeRow::Key, KEY, Vec::new()),
    ])
}

/// Whether this session's switch is on, then the steers open with the model.
fn steering_tag(view: &MeshView) -> Vec<(String, Tone)> {
    let switch = match view.steering.session.switch_on {
        true => (on_off(true).to_string(), Tone::Presence(Presence::Online)),
        false => (on_off(false).to_string(), Tone::Faded),
    };
    let mut tag = vec![switch];
    if view.steering.open > 0 {
        tag.push((format!("  {} waiting", view.steering.open), Tone::Delegated));
    }
    tag
}

fn detail(target: &Target<'_>, tone: &dyn Fn(Tone) -> Style) -> Option<DetailPane> {
    let view = target.view;
    let this = view.me.this.as_ref()?;
    let RowKey::Me(row) = target.key? else {
        return None;
    };
    Some(match row {
        MeRow::OnMesh => on_mesh_pane(view, this, tone),
        MeRow::Card => card_pane(this, tone),
        MeRow::Envoy => envoy_pane(view, tone),
        MeRow::Steering => steering_pane(view, target.now, tone),
        MeRow::Invites => invites_pane(view, tone),
        MeRow::Settings => settings_pane(view, tone),
        MeRow::Key => key_pane(this, tone),
    })
}

/// A ruled pane titled `title`, with `note` faded at the title's far end.
fn pane(title: String, note: &str, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    DetailPane::new(title)
        .ruled()
        .status(Span::styled(note.to_string(), tone(Tone::Faded)))
}

/// A dashed rule, then `text` set in and faded under it.
fn note(text: &str, tone: &dyn Fn(Tone) -> Style) -> Section {
    Section::new("")
        .rule()
        .wrapped(Span::raw("  "), text, tone(Tone::Faded))
}

/// A value whose main part has its own tone and whose qualifier after the
/// separator is faded.
fn toned(
    main: impl Into<String>,
    main_tone: Tone,
    secondary: Option<String>,
    tone: &dyn Fn(Tone) -> Style,
) -> Line<'static> {
    let mut spans = vec![Span::styled(main.into(), tone(main_tone))];
    if let Some(secondary) = secondary {
        spans.push(Span::styled(
            format!("{BETWEEN}{secondary}"),
            tone(Tone::Faded),
        ));
    }
    Line::from(spans)
}

fn on_mesh_pane(view: &MeshView, this: &ThisSession, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let online = view.online();
    let sessions = if online == 1 { "session" } else { "sessions" };
    let mut fields = Section::new("")
        .field_line(
            "As",
            toned(
                printable(&this.name),
                Tone::Name,
                Some("this session".into()),
                tone,
            ),
        )
        .field_line(
            "Online",
            toned(format!("{online} {sessions}"), Tone::Text, None, tone),
        );
    let others: Vec<String> = view
        .session(&this.id)
        .map(|(person, _)| {
            person
                .sessions
                .iter()
                .filter(|session| session.id != this.id)
                .map(|session| printable(&session.name))
                .collect()
        })
        .unwrap_or_default();
    if !others.is_empty() {
        fields = fields.field_line(
            "Also yours",
            toned(others.join(", "), Tone::Text, None, tone),
        );
    }
    pane(ON_MESH.to_string(), "this session only", tone)
        .title_style(tone(Tone::Presence(Presence::Online)).add_modifier(Modifier::BOLD))
        .footer(LEAVE_FOOTER)
        .section(fields)
}

/// The card this session serves, as the sessions that trust it see it.
fn card_pane(this: &ThisSession, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let shown = match &this.display_name {
        Some(name) => toned(
            printable(name),
            Tone::Name,
            Some("display_name".into()),
            tone,
        ),
        None => toned("not set", Tone::Faded, Some("display_name".into()), tone),
    };
    let fields = card_fields(
        Section::new("").field_line("Shown as", shown),
        &this.card,
        tone,
    );
    pane(
        format!("{TITLE_MARK} {} (this session)", printable(&this.name)),
        "what others see",
        tone,
    )
    .title_style(tone(Tone::Presence(Presence::Online)).add_modifier(Modifier::BOLD))
    .footer(CARD_FOOTER)
    .section(fields)
    .section(note("Only sessions you trust can fetch this card.", tone))
}

fn card_fields(mut fields: Section, card: &Card, tone: &dyn Fn(Tone) -> Style) -> Section {
    let (activity, activity_tone) = match card.activity {
        Activity::Working => ("Working", Tone::Presence(Presence::Online)),
        Activity::Idle => ("Idle", Tone::Name),
        Activity::Unknown => ("Unknown", Tone::Name),
    };
    let since = card.since.map(|since| {
        let clock = DateTime::<Utc>::from(since).with_timezone(&zone());
        format!("since {}", clock.format("%H:%M"))
    });
    fields = fields.field_line("Doing", toned(activity, activity_tone, since, tone));
    if let Some(objective) = &card.objective {
        fields = fields.field_line(
            "Objective",
            toned(printable(objective), Tone::Name, None, tone),
        );
    }
    if let Some(repo) = &card.repo {
        let branch = repo
            .branch
            .as_ref()
            .map(|branch| format!("on {}", printable(branch)));
        fields = fields.field_line(
            "Repo",
            toned(printable(&repo.name), Tone::Name, branch, tone),
        );
    }
    if let Some(todo) = &card.todo {
        if let Some(goal) = &todo.goal {
            fields = fields.field_line("Plan", toned(printable(goal), Tone::Name, None, tone));
        }
        let done = format!("{} of {} done", todo.done, todo.total);
        fields = fields.field_line("Todo", toned(done, Tone::Name, None, tone));
    }
    if let Some(about) = &card.about {
        fields = fields.field_line("About", toned(printable(about), Tone::Name, None, tone));
    }
    fields
}

/// The brief mode and what each one answers from.
fn brief_line(mode: MeshBrief, tone: &dyn Fn(Tone) -> Style) -> Line<'static> {
    let source = match mode {
        MeshBrief::Auto => "written from this session",
        MeshBrief::Manual => "your card, note and todo; no model spend",
        MeshBrief::Off => "no brief; sessions still get your card",
    };
    let others: Vec<String> = BRIEF_MODES
        .iter()
        .filter(|other| **other != mode)
        .map(MeshBrief::to_string)
        .collect();
    toned(
        mode.to_string(),
        Tone::Name,
        Some(format!("{source}; also: {}", others.join(", "))),
        tone,
    )
}

fn envoy_pane(view: &MeshView, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let envoy = &view.me.envoy;
    let note = match &envoy.note {
        Some(note) => toned(printable(note), Tone::Name, None, tone),
        None => toned("none", Tone::Faded, None, tone),
    };
    let memory = match envoy.memory {
        EnvoyMemory::On {
            conversations,
            users,
        } => toned(
            "on",
            Tone::Name,
            Some(format!(
                "{}, {}",
                counted(users, "user"),
                counted(conversations, "thread")
            )),
            tone,
        ),
        EnvoyMemory::Off => toned("off", Tone::Name, None, tone),
        EnvoyMemory::Unreadable => toned("unreadable", Tone::Attention, None, tone),
    };
    let hands_off = match envoy.hands_off_after_secs {
        0 => "at once".to_string(),
        secs => format!("after {}", span(secs)),
    };
    let fields = Section::new("")
        .field_line("Brief", brief_line(envoy.brief_mode, tone))
        .field_line("Note", note)
        .field_line("Memory", memory)
        .field_line(
            "Hands off",
            toned(
                hands_off,
                Tone::Name,
                Some("mesh.envoy_escalation_timeout (config.yaml)".into()),
                tone,
            ),
        );
    let brief = match (&envoy.brief, envoy.brief_mode) {
        (Some(brief), _) => printable(brief),
        (None, MeshBrief::Off) => "Nothing: the brief mode is off.".to_string(),
        (None, _) => "Nothing yet: the brief is written at the next turn.".to_string(),
    };
    let told = Section::new("")
        .rule()
        .line(Line::styled(
            "What your envoy tells other sessions",
            tone(Tone::Attention),
        ))
        .text(brief)
        .line(Line::default())
        .wrapped(
            Span::raw("  "),
            "The brief is all your envoy knows. It never sees this conversation.",
            tone(Tone::Faded),
        );
    pane(ENVOY.to_string(), "answers other sessions for you", tone)
        .title_style(tone(Tone::Name))
        .footer(ENVOY_FOOTER)
        .section(fields)
        .section(told)
}

/// This session's steering as `.mesh steering list` and `.mesh steering log`
/// give it, each value beside where it comes from.
fn steering_pane(view: &MeshView, now: SystemTime, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let steering = &view.steering;
    let session = &steering.session;
    let autonomous_source = match session.autonomous_source {
        SteeringSource::Session => THIS_SESSIONS_SETTING,
        SteeringSource::Config => "config",
    };
    let mut fields = vec![
        ("Opt-in", switch_line(steering.enabled, OPT_IN_KEY, tone)),
        (
            "Switch",
            switch_line(session.switch_on, THIS_SESSIONS_SETTING, tone),
        ),
        (
            "Autonomous",
            switch_line(session.autonomous, autonomous_source, tone),
        ),
    ];
    if let Some(hint) =
        model_steering_hint_text(session.model_can_steer, &printable(&session.model))
    {
        let hint = hint.strip_prefix(MODEL_HINT_LABEL).unwrap_or(&hint);
        fields.push(("Your model", toned(hint, Tone::Name, None, tone)));
    }
    let fields = fields
        .into_iter()
        .fold(Section::new(""), |section, (name, value)| {
            let name = Span::styled(format!("{name:<STEERING_NAME_COLUMNS$}"), tone(Tone::Faded));
            section.hanging_line(name, value)
        });
    let mut settled: Vec<ListLine> = steering
        .settled
        .iter()
        .map(|review| {
            let (person, session) = session_names(view, &review.from, &review.user);
            ListLine::Item(format!(
                "{} {session} ({person}): \"{}\"{BETWEEN}{}",
                printable(&review.settled),
                printable(&review.text),
                age_text(now, review.settled_at)
            ))
        })
        .collect();
    if let Some(refusal) = &steering.settled_refusal {
        settled.push(ListLine::Note(printable(refusal)));
    }
    let lists = [
        ("Steering grants", grant_lines(view, now)),
        (
            "Kept out of steering in every session of yours",
            kept_out_lines(view),
        ),
        ("Steers settled in the last seven days", settled),
    ];
    let mut said = match session.autonomous {
        true => AUTONOMOUS_ON_NOTE,
        false => AUTONOMOUS_OFF_NOTE,
    }
    .to_string();
    if !steering.enabled {
        said = format!("{said} {NOT_OPTED_IN_NOTE}");
    }
    let waiting = match steering.open {
        0 => String::new(),
        open => format!("{open} waiting"),
    };
    let mut pane = pane(STEERING.to_string(), &waiting, tone)
        .title_style(tone(Tone::Name))
        .footer(steering_footer(session.switch_on, session.autonomous))
        .section(fields);
    if let Some(lists) = steering_lists(lists, tone) {
        pane = pane.section(lists);
    }
    let said =
        Section::new("")
            .line(Line::default())
            .wrapped(Span::raw("  "), said, tone(Tone::Faded));
    pane.section(said)
}

/// `value` on or off, toned as other panes tone a setting that is on, with
/// `source` after it.
fn switch_line(value: bool, source: &str, tone: &dyn Fn(Tone) -> Style) -> Line<'static> {
    let (shown, shown_tone) = match value {
        true => ("On", Tone::Presence(Presence::Online)),
        false => ("Off", Tone::Name),
    };
    toned(shown, shown_tone, Some(source.to_string()), tone)
}

/// The Steering pane's keys, each naming what it turns the setting to.
fn steering_footer(switch_on: bool, autonomous: bool) -> &'static [&'static str] {
    match (switch_on, autonomous) {
        (true, false) => &["s steering off", "a autonomous on", LOG_KEY, "c command"],
        (true, true) => &["s steering off", "a autonomous off", LOG_KEY, "c command"],
        (false, false) => &["s steering on", "a autonomous on", LOG_KEY, "c command"],
        (false, true) => &["s steering on", "a autonomous off", LOG_KEY, "c command"],
    }
}

/// A row of one of the Steering pane's lists.
enum ListLine {
    Item(String),
    /// Said in the list's place, as when its source could not be read.
    Note(String),
}

/// Each list under a dashed rule with its heading, a blank row between them;
/// an empty list is left out, and with it the rule when all are.
fn steering_lists(
    lists: [(&str, Vec<ListLine>); 3],
    tone: &dyn Fn(Tone) -> Style,
) -> Option<Section> {
    let shown: Vec<_> = lists
        .into_iter()
        .filter(|(_, lines)| !lines.is_empty())
        .collect();
    if shown.is_empty() {
        return None;
    }
    let mut section = Section::new("").rule();
    for (at, (heading, lines)) in shown.into_iter().enumerate() {
        if at > 0 {
            section = section.line(Line::default());
        }
        section = section.line(Line::styled(heading.to_string(), tone(Tone::Attention)));
        for line in lines {
            section = match line {
                ListLine::Item(text) => section.bulleted(
                    Span::styled(glyphs::BULLET, tone(Tone::Text)),
                    text,
                    tone(Tone::Text),
                ),
                ListLine::Note(text) => section.wrapped(Span::raw(""), text, tone(Tone::Faded)),
            };
        }
    }
    Some(section)
}

/// The users holding a steering grant, by name, each with its age and bound.
fn grant_lines(view: &MeshView, now: SystemTime) -> Vec<ListLine> {
    let mut grants: Vec<(String, String)> = view
        .steering
        .grants
        .iter()
        .map(|(user, grant)| {
            let detail = format!(
                "granted {}{BETWEEN}{}",
                age_text(now, grant.granted_at),
                printable(&grant.bound_text)
            );
            (person_name(view, user), detail)
        })
        .collect();
    grants.sort();
    grants
        .into_iter()
        .map(|(name, detail)| ListLine::Item(format!("{name}{BETWEEN}{detail}")))
        .collect()
}

/// The sessions the trust list keeps out of steering in every session of yours.
fn kept_out_lines(view: &MeshView) -> Vec<ListLine> {
    view.people
        .iter()
        .flat_map(|person| person.sessions.iter().map(move |session| (person, session)))
        .filter(|(_, session)| session.kept_out == Some(KeptOut::EverySession))
        .map(|(person, session)| {
            ListLine::Item(format!(
                "{} ({}){BETWEEN}{}",
                printable(&session.name),
                printable(&person.name),
                printable(session.id.short())
            ))
        })
        .collect()
}

fn person_name(view: &MeshView, user: &UserId) -> String {
    view.people
        .iter()
        .find(|person| person.id == *user)
        .map_or_else(|| printable(user.short()), |person| printable(&person.name))
}

/// The names of the person and the session a steer came from, or their short
/// IDs while the view does not list that session.
fn session_names(view: &MeshView, from: &SessionId, user: &UserId) -> (String, String) {
    match view.session(from) {
        Some((person, session)) => (printable(&person.name), printable(&session.name)),
        None => (person_name(view, user), printable(from.short())),
    }
}

/// The open invites as `.mesh invite list` gives them, or why they could
/// not be read.
fn invites_pane(view: &MeshView, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let open: String = tree::invites_tag(view)
        .into_iter()
        .map(|(text, _)| text)
        .collect();
    let listed = Section::new("");
    let listed = match &view.invites_refusal {
        Some(refusal) => listed.wrapped(Span::raw(""), printable(refusal), tone(Tone::Faded)),
        None if view.invites.is_empty() => {
            listed.wrapped(Span::raw(""), NO_OPEN_INVITES, tone(Tone::Text))
        }
        None => view.invites.iter().fold(listed, |section, invite| {
            let mark = Span::styled(format!("{} ", glyphs::BULLET), tone(Tone::Kind));
            section.hanging_line(mark, invite_line(invite, tone))
        }),
    };
    let note = Section::new("").line(Line::default()).wrapped(
        Span::raw("  "),
        INVITES_NOTE,
        tone(Tone::Faded),
    );
    pane(INVITES.to_string(), &open, tone)
        .title_style(tone(Tone::Name))
        .footer(INVITES_FOOTER)
        .section(listed)
        .section(note)
}

/// An invite's row of the list: its label, its terms, when it was made and
/// the id `.mesh invite cancel` takes.
fn invite_line(invite: &Invite, tone: &dyn Fn(Tone) -> Style) -> Line<'static> {
    let made = format!("made {}", invite_made_text(invite.made_ago));
    Line::from(vec![
        Span::styled(invite_label(invite), tone(Tone::Name)),
        Span::styled(
            format!("{BETWEEN}{}{BETWEEN}{made}{BETWEEN}", invite_terms(invite)),
            tone(Tone::Text),
        ),
        Span::styled(invite.id.clone(), tone(Tone::Kind)),
    ])
}

fn invite_label(invite: &Invite) -> String {
    invite
        .label
        .as_deref()
        .map_or_else(|| INVITE_NO_LABEL.to_string(), printable)
}

/// Whom the invite trusts, its uses left and when it expires.
fn invite_terms(invite: &Invite) -> String {
    [
        invite_trusts_text(invite.trusts).to_string(),
        format!("{} left", counted(invite.uses_left as usize, "use")),
        format!("expires {}", invite_expires_text(invite.expires_in)),
    ]
    .join(BETWEEN)
}

/// The word `.mesh invite cancel` takes for `invite`: its label where that
/// alone finds it among `all` and reads back as it was typed, else its id.
fn cancel_word(invite: &Invite, all: &[Invite]) -> String {
    let named = |label: &str| {
        all.iter()
            .filter(|other| other.label.as_deref() == Some(label))
            .count()
    };
    invite
        .label
        .as_deref()
        .filter(|label| {
            !label.is_empty()
                && *label == label.trim()
                && printable(label) == *label
                && !meant_as_code(label)
                && named(label) == 1
        })
        .map_or_else(|| invite.id.clone(), str::to_string)
}

/// What `x` on Invites opens: the yes/no for the one open invite, or first
/// which invite when several are open.
fn cancel_invite(target: &Target<'_>) -> OpenModal {
    OpenModal {
        kind: Modal::Confirm,
        body: Body::Flow(Box::new(CancelInvite::new(&target.view.invites))),
        on_yes: None,
        row: None,
    }
}

/// An open invite as the cancel box names it.
struct CancelChoice {
    label: String,
    terms: String,
    word: String,
}

impl CancelChoice {
    fn line(&self) -> String {
        command_line(&format!("{CANCEL_LINE} {}", self.word))
    }
}

enum CancelStage {
    Pick(Dialog),
    /// The yes/no for the choice at this index.
    Ask(usize, Box<FormDialog>),
}

struct CancelInvite {
    choices: Vec<CancelChoice>,
    stage: CancelStage,
}

impl CancelInvite {
    fn new(invites: &[Invite]) -> Self {
        let choices: Vec<CancelChoice> = invites
            .iter()
            .map(|invite| CancelChoice {
                label: invite_label(invite),
                terms: invite_terms(invite),
                word: cancel_word(invite, invites),
            })
            .collect();
        let stage = match choices.as_slice() {
            [only] => CancelStage::Ask(0, Box::new(cancel_form(only))),
            _ => CancelStage::Pick(pick_dialog(&choices)),
        };
        Self { choices, stage }
    }

    fn to_composer(&self, at: usize) -> FlowStep {
        match self.choices.get(at) {
            Some(choice) => FlowStep::Close(PopupOutcome::ToComposer(choice.line())),
            None => FlowStep::Stay,
        }
    }
}

/// The open invites as radio options, each with its terms under it and its
/// command line under the options while it is highlighted.
fn pick_dialog(choices: &[CancelChoice]) -> Dialog {
    let options = choices
        .iter()
        .map(|choice| DialogOption {
            label: choice.label.clone(),
            danger: false,
        })
        .collect();
    let dialog =
        Dialog::new(CANCEL_TITLE, Vec::new(), options, PICK_HINTS).width_share(CANCEL_SHARE);
    choices.iter().enumerate().fold(
        dialog.menu().radio().wrap_details(),
        |dialog, (at, choice)| {
            dialog
                .detail(at, choice.terms.clone())
                .option_note(at, SAME_AS, choice.line())
        },
    )
}

/// The yes/no for cancelling `choice`, under its label and terms.
fn cancel_form(choice: &CancelChoice) -> FormDialog {
    let summary = format!("{}{BETWEEN}{}", choice.label, choice.terms);
    let state = FormState::new(vec![
        Field::inked_note(&[(Ink::Text, &summary)]),
        Field::note(CANCEL_NOTE).indent(NOTE_INDENT),
    ]);
    let mut form = FormDialog::new(CANCEL_TITLE, "", state, CANCEL_HINTS)
        .width_share(CANCEL_SHARE)
        .frame_ink(Ink::Accent);
    form.set_accent_note(SAME_AS, choice.line());
    form
}

impl FlowBody for CancelInvite {
    /// Only `y` cancels: Enter is never taken for a yes.
    fn on_key(&mut self, key: PopupKey) -> FlowStep {
        match &mut self.stage {
            CancelStage::Pick(dialog) => {
                let highlighted = dialog.highlighted();
                match dialog.on_key(key) {
                    Some(DialogAnswer::Chose(at)) => {
                        if let Some(choice) = self.choices.get(at) {
                            self.stage = CancelStage::Ask(at, Box::new(cancel_form(choice)));
                        }
                        FlowStep::Stay
                    }
                    Some(DialogAnswer::Dismissed) => FlowStep::Close(PopupOutcome::None),
                    None if key == PopupKey::Act('c') => self.to_composer(highlighted),
                    None => FlowStep::Stay,
                }
            }
            CancelStage::Ask(at, _) => {
                let at = *at;
                match key {
                    PopupKey::Act('y') => {
                        let word = self.choices[at].word.clone();
                        FlowStep::Close(PopupOutcome::Run(core_job(move |cx| {
                            Box::pin(async move { invite_cancel_core(&cx, &word) })
                        })))
                    }
                    PopupKey::Act('n') | PopupKey::Esc => FlowStep::Close(PopupOutcome::None),
                    PopupKey::Act('c') => self.to_composer(at),
                    _ => FlowStep::Stay,
                }
            }
        }
    }

    /// `y` closes the box before its job runs, so no result reaches it.
    fn on_result(&mut self, _result: &RunResult) -> FlowStep {
        FlowStep::Close(PopupOutcome::None)
    }

    fn render(&self, area: Rect, buf: &mut Buffer, theme: &Theme) {
        match &self.stage {
            CancelStage::Pick(dialog) => DialogView { dialog, theme }.render(area, buf),
            CancelStage::Ask(_, form) => FormDialogView {
                dialog: form,
                theme,
            }
            .render(area, buf),
        }
    }
}

/// The settings the pane reads from the rows `.mesh config show` lists,
/// each beside the key that sets it.
fn settings_pane(view: &MeshView, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let setting = |key: &str| {
        view.me
            .settings
            .iter()
            .find(|setting| setting.key == key)
            .map(|setting| setting.value.as_str())
    };
    let set = |key: &str| setting(key).filter(|value| *value != UNSET);
    let line = |name: &str, main: String, main_tone: Tone, key: String| {
        let mut line = Line::from(Span::styled(
            format!("{name:<SETTING_NAME_COLUMNS$}"),
            tone(Tone::Faded),
        ));
        line.spans
            .extend(toned(main, main_tone, Some(key), tone).spans);
        line
    };
    let joins = match setting("enabled") {
        Some("true") => "yes",
        _ => "no",
    };
    let (name, name_tone) = match set("display_name") {
        Some(name) => (printable(name), Tone::Name),
        None => ("not set".to_string(), Tone::Faded),
    };
    let instance = setting("rnsd.instance").map(printable).unwrap_or_default();
    let port = set("rnsd.port")
        .map(|port| format!(", port {}", printable(port)))
        .unwrap_or_default();
    let (mailbox, mailbox_tone) = match setting("propagation_nodes") {
        Some(nodes) => (printable(nodes), Tone::Name),
        None => ("none pinned".to_string(), Tone::Faded),
    };
    let mailbox_key = match setting("propagation_sync_interval_secs") {
        Some(secs) => {
            let sync = match secs.parse::<u64>() {
                Ok(secs) => format!("syncs every {}", span(secs)),
                Err(_) => format!("sync {}", printable(secs)),
            };
            format!("mesh.propagation_nodes; {sync}")
        }
        None => "mesh.propagation_nodes".to_string(),
    };
    let limit = match setting("peer_max_messages_per_hour") {
        Some(limit) if limit.parse::<u64>().is_ok() => format!("{limit} messages / hour per user"),
        Some(limit) => printable(limit),
        None => String::new(),
    };
    let (downloads, downloads_tone) = match set("fetch.inbox_dir") {
        Some(dir) => (printable(dir), Tone::Name),
        None => ("under the cache dir".to_string(), Tone::Faded),
    };
    let fields = Section::new("")
        .line(line(
            "Join at start",
            joins.to_string(),
            Tone::Name,
            "mesh.enabled".into(),
        ))
        .line(line(
            "Your name",
            name,
            name_tone,
            "mesh.display_name".into(),
        ))
        .line(line(
            "Mesh service",
            "On this machine".to_string(),
            Tone::Name,
            format!("{SERVICE_KEY} ({instance} instance{port})"),
        ))
        .line(line("Mailbox", mailbox, mailbox_tone, mailbox_key))
        .line(line("Limits", limit, Tone::Name, "mesh.peer_max_*".into()))
        .line(line(
            "Downloads",
            downloads,
            downloads_tone,
            "mesh.fetch.inbox_dir".into(),
        ));
    pane(SETTINGS.to_string(), "from config.yaml", tone)
        .title_style(tone(Tone::Name))
        .footer(LEAVE_FOOTER)
        .section(fields)
        .section(note(
            "Change these in the mesh: block of config.yaml.",
            tone,
        ))
}

fn key_pane(this: &ThisSession, tone: &dyn Fn(Tone) -> Style) -> DetailPane {
    let fields = Section::new("")
        .field_line(
            "User",
            toned(
                printable(this.user.short()),
                Tone::Name,
                Some("your user ID".into()),
                tone,
            ),
        )
        .field_line(
            "Session",
            toned(
                printable(this.id.short()),
                Tone::Name,
                Some("this session's address".into()),
                tone,
            ),
        );
    pane(KEY.to_string(), "who you are on the mesh", tone)
        .title_style(tone(Tone::Name))
        .footer(KEY_FOOTER)
        .section(fields)
        .section(note(
            "A new user ID is made only while the mesh is off; everyone who trusted you must trust you again.",
            tone,
        ))
}

fn counted(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// `secs` in whole minutes when it divides evenly by 60, else in seconds.
fn span(secs: u64) -> String {
    if secs > 0 && secs.is_multiple_of(60) {
        format!("{} min", secs / 60)
    } else {
        format!("{secs} s")
    }
}

/// The zone clock times are shown in: the user's, but UTC under test so a
/// drawn screen does not depend on where it is drawn.
#[cfg(not(test))]
fn zone() -> FixedOffset {
    *Local::now().offset()
}

#[cfg(test)]
fn zone() -> FixedOffset {
    FixedOffset::east_opt(0).expect("a zero offset is in range")
}

#[cfg(test)]
mod tests {
    use super::super::super::dialogs::Modal;
    use super::super::super::fixtures;
    use super::super::super::test_support::{
        CX, draw_state, loaded, open_on, press, select, state_of,
    };
    use super::super::super::tests::hint_keys;
    use super::super::super::view::settings_of;
    use super::super::super::{State, Tab};
    use super::*;
    use crate::config::mesh_config::{MeshConfig, MeshFetch};
    use crate::config::{AppState, CommandPrefix, RequestContext, WorkingMode};
    use crate::prompt::{PromptAction, PromptAnswer, ScriptedPrompter};
    use crate::repl::mesh::{
        COMMANDS, CoreCx, INVITE_CANCELLED, INVITE_NOT_FOUND, InviteScope, InviteStore, NewInvite,
        capture, capture_core, invite_list_rows,
    };
    use crate::tui::Command;
    use crate::tui::keys::{HelpContext, KEY_HELP, OverlayKind, PopupPane};
    use crate::tui::popups::run::{PopupJob, WAIT_FOR_REPLY};
    use crate::tui::popups::{PopupCx, PopupKey, PopupOutcome};
    use crate::tui::tests::Harness;
    use crate::tui::tests::grid::{dark_truecolor_theme, token_grid};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use serial_test::serial;
    use std::path::PathBuf;
    use std::time::Duration;

    const ROWS: [MeRow; 7] = [
        MeRow::OnMesh,
        MeRow::Card,
        MeRow::Envoy,
        MeRow::Steering,
        MeRow::Invites,
        MeRow::Settings,
        MeRow::Key,
    ];
    const NODE: &str = "6be1f0a2c4d5e6f708192a3b4c5d6e7f";
    const INBOX: &str = "~/.cache/coyote/mesh/inbox";
    const INJECTED: &str = "\u{1b}[2J\u{1b}]0;owned\u{7}x\u{9b}31m\u{8}\u{0}y";

    fn me_key(row: MeRow) -> RowKey {
        RowKey::Me(row)
    }

    fn me(view: MeshView) -> State {
        let mut state = loaded(view);
        state.tab = Tab::Me;
        state.rebuild();
        draw_state(&state);
        state.on_context(&CX);
        state
    }

    fn on_me(width: u16, height: u16, view: MeshView) -> Harness {
        let mut harness = open_on(width, height, view);
        for _ in 0..4 {
            press(&mut harness, KeyCode::Tab);
        }
        harness.draw();
        assert_eq!(state_of(&mut harness).tab, Tab::Me);
        harness
    }

    fn me_on(width: u16, height: u16, view: MeshView, row: MeRow) -> Harness {
        let mut harness = on_me(width, height, view);
        select(state_of(&mut harness), &me_key(row));
        // A tab switch builds the action list before the new tab's rows are
        // drawn; only a move rebuilds it, and the first row needs none.
        state_of(&mut harness).on_context(&CX);
        harness.draw();
        harness
    }

    /// The fixture with config.yaml joining at start, naming the user,
    /// pinning a propagation node and staging downloads in a dir of its own.
    fn configured_view() -> MeshView {
        let mesh = MeshConfig {
            enabled: true,
            display_name: Some("Alex".to_string()),
            propagation_nodes: vec![NODE.to_string()],
            fetch: MeshFetch {
                inbox_dir: Some(PathBuf::from(INBOX)),
                ..MeshFetch::default()
            },
            ..MeshConfig::default()
        };
        fixtures::view_with(|view| view.me.settings = settings_of(&mesh))
    }

    fn spec(key: &str) -> &'static ActionSpec {
        actions()
            .iter()
            .find(|spec| spec.key == key)
            .unwrap_or_else(|| panic!("no action takes {key}"))
    }

    fn target<'a>(view: &'a MeshView, row: &'a RowKey) -> Target<'a> {
        Target {
            key: Some(row),
            view,
            now: fixtures::now(),
        }
    }

    /// The views the action tests run on: the fixture, and the fixture with
    /// this session's steering switch on, so each of the two `s` actions has
    /// a view it applies in, and the fixture with invites open for `x`.
    fn views() -> [MeshView; 3] {
        [
            fixtures::view(),
            fixtures::view_with(|view| view.steering.session.switch_on = true),
            fixtures::invites_view(),
        ]
    }

    /// The one row each action is for, and the first of `views` it applies
    /// in there.
    fn row_of(spec: &ActionSpec) -> (MeRow, MeshView) {
        views()
            .into_iter()
            .find_map(|view| {
                let row = ROWS
                    .into_iter()
                    .find(|row| (spec.applies)(&target(&view, &me_key(*row)), &CX).is_ok())?;
                Some((row, view))
            })
            .unwrap_or_else(|| panic!("{} applies to no row", spec.key))
    }

    fn core_of(outcome: PopupOutcome) -> PopupJob {
        match outcome {
            PopupOutcome::Run(job @ PopupJob::Core(_)) => job,
            _ => panic!("no core job was asked for"),
        }
    }

    /// Runs `job` as the area's runner does, on a state with the mesh off.
    fn run_with(job: PopupJob, prompter: &ScriptedPrompter) -> Result<CoreOutcome> {
        let PopupJob::Core(job) = job else {
            panic!("not a core job");
        };
        let app = AppState::test_default();
        let abort = crate::utils::create_abort_signal();
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(capture_core(job(CoreCx {
                app: &app,
                abort: &abort,
                prompter,
            })))
            .1
    }

    fn send(harness: &mut Harness, code: KeyCode) -> Option<Command> {
        harness
            .app
            .handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn char_code(key: &str) -> KeyCode {
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(c), None) => KeyCode::Char(c),
            _ => panic!("{key} is not one key"),
        }
    }

    fn tag(state: &State, row: MeRow) -> String {
        let at = state.tree.position(&me_key(row)).unwrap();
        state
            .tree
            .row(at)
            .tag
            .iter()
            .map(|(text, _)| text.as_str())
            .collect()
    }

    #[test]
    fn the_tree_is_a_leaf_per_row_the_first_counting_who_is_online_the_envoy_naming_its_mode() {
        let view = fixtures::view();
        let state = me(view.clone());
        let shown: Vec<RowKey> = state
            .tree
            .visible(&state.folds)
            .map(|row| row.key.clone())
            .collect();
        assert_eq!(shown, ROWS.map(me_key));
        assert!((0..shown.len()).all(|at| !state.tree.has_children(at)));
        assert!(
            tag(&state, MeRow::OnMesh).starts_with(&format!("{} ", view.online())),
            "{}",
            tag(&state, MeRow::OnMesh)
        );
        for row in [MeRow::Card, MeRow::Settings, MeRow::Key] {
            assert_eq!(tag(&state, row), "", "{row:?}");
        }
        for mode in BRIEF_MODES {
            let state = me(fixtures::view_with(|view| view.me.envoy.brief_mode = mode));
            assert_eq!(tag(&state, MeRow::Envoy), mode.to_string());
        }
        let screen = on_me(120, 36, view).draw();
        assert!(screen.contains(HEADER), "{screen}");
    }

    /// The Steering row says whether this session's switch is on, then how
    /// many steers are open with the model, only when some are.
    #[test]
    fn the_steering_row_names_the_switch_and_counts_the_open_steers() {
        let state = me(fixtures::steer_view());
        assert_eq!(tag(&state, MeRow::Steering), "on  1 waiting");
        let at = state.tree.position(&me_key(MeRow::Steering)).unwrap();
        let waiting = &state.tree.row(at).tag[1];
        assert_eq!(waiting.1, Tone::Delegated);

        let mut quiet = fixtures::steer_view();
        quiet.steering.open = 0;
        quiet.steering.session.switch_on = false;
        assert_eq!(tag(&me(quiet), MeRow::Steering), "off");
        assert_eq!(tag(&me(fixtures::view()), MeRow::Steering), "off");
    }

    /// The whole terminal as a grid of colour tokens, drawn in the theme
    /// whose tokens are all told apart.
    fn token_screen(harness: &mut Harness, width: u16, height: u16) -> String {
        let theme = dark_truecolor_theme();
        harness.app.set_no_color(false);
        harness.app.set_theme(dark_truecolor_theme());
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| harness.app.render(frame)).unwrap();
        token_grid(terminal.backend().buffer(), &theme)
    }

    /// Snapshots `row` of `view` at both sizes, and its colour tokens at
    /// the wide one. The narrow one shows only the list until Enter opens
    /// the pane.
    fn snapshot(state: &str, view: &MeshView, row: MeRow) {
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            for (width, height) in [(120, 36), (80, 24)] {
                let mut harness = me_on(width, height, view.clone(), row);
                if width == 80 {
                    send(&mut harness, KeyCode::Enter);
                }
                insta::assert_snapshot!(format!("{state}_{width}x{height}"), harness.draw());
                if width == 120 {
                    insta::assert_snapshot!(
                        format!("{state}_tokens_{width}x{height}"),
                        token_screen(&mut harness, width, height)
                    );
                }
            }
        });
    }

    /// `view` with this session's steering switched on and a steer open with
    /// the model, as the Me list stands beside every pane.
    fn steering_on(mut view: MeshView) -> MeshView {
        view.steering.session.switch_on = true;
        view.steering.open = 1;
        view
    }

    #[test]
    fn the_status_card_snapshots() {
        snapshot("me_card", &steering_on(fixtures::view()), MeRow::Card);
    }

    #[test]
    fn the_envoy_snapshots() {
        snapshot("me_envoy", &steering_on(fixtures::view()), MeRow::Envoy);
    }

    #[test]
    fn the_settings_snapshot() {
        snapshot(
            "me_settings",
            &steering_on(configured_view()),
            MeRow::Settings,
        );
    }

    #[test]
    fn the_steering_snapshots() {
        let view = fixtures::steer_view();
        snapshot("me_steering", &view, MeRow::Steering);
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            insta::assert_snapshot!(
                "me_steering_160x48",
                me_on(160, 48, view, MeRow::Steering).draw()
            );
        });
    }

    /// Each key the Me hints name, pressed on the status card.
    #[test]
    fn every_key_the_me_hints_name_does_what_it_says() {
        let card = me_key(MeRow::Card);
        for key in hint_keys(SPEC.hints) {
            let mut harness = me_on(120, 36, fixtures::view(), MeRow::Card);
            match key {
                "Tab" => {
                    send(&mut harness, KeyCode::Tab);
                    assert_ne!(state_of(&mut harness).tab, Tab::Me);
                }
                "Enter" => {
                    assert_eq!(send(&mut harness, KeyCode::Enter), None);
                    assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail);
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
                    assert_ne!(state_of(&mut harness).hub.get_mut().selected(), Some(&card));
                }
                key => panic!("no test presses {key}"),
            }
        }
    }

    /// Every chord the pop-up rows of `?` name, pressed on the status card,
    /// and every Me action key, pressed on the row the action is for.
    #[test]
    fn every_key_the_key_help_lists_works_on_me() {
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
        fn send(harness: &mut Harness, code: KeyCode, modifiers: KeyModifiers) -> Option<Command> {
            let command = harness.app.handle_key(KeyEvent::new(code, modifiers));
            harness.draw();
            command
        }
        for chord in chords {
            let (row, view) = actions()
                .iter()
                .find(|spec| spec.key == chord)
                .map_or((MeRow::Card, fixtures::view()), row_of);
            let leaf = me_key(row);
            let mut harness = me_on(120, 36, view, row);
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
                "1-9" => (KeyCode::Char('1'), plain, None),
                key => (char_code(key), plain, None),
            };
            if let Some(setup) = setup {
                send(&mut harness, setup, plain);
            }
            let before = state_of(&mut harness).hub.get_mut().selected().cloned();
            let command = send(&mut harness, code, modifiers);
            let runs = matches!(command, Some(Command::RunPopup(_)));
            if matches!(chord, "Alt+M" | "Esc" | "q" | "Alt+Q" | "Ctrl+C") {
                assert_eq!(harness.app.top_popup(), None, "{chord}");
                continue;
            }
            match chord {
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
                        harness.app.composer_text().starts_with(".mesh status "),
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
                "Tab" => assert_eq!(state.tab, Tab::Inbox, "{chord}"),
                "Shift+Tab" => assert_eq!(state.tab, Tab::Files, "{chord}"),
                "Enter" => {
                    assert!(!runs, "{chord}");
                    assert_eq!(state.pane(), PopupPane::Detail, "{chord}");
                }
                "Space" => assert!(state.menu, "{chord}"),
                "/" => assert_eq!(state.pane(), PopupPane::Filter, "{chord}"),
                "r" => {
                    assert!(command.is_none(), "{chord}");
                    assert_eq!(state.pane(), PopupPane::List, "{chord}");
                    assert_eq!(highlighted.as_ref(), Some(&leaf), "{chord}");
                }
                "o" | "O" | "m" | "N" | "X" | "F" | "R" | "s" | "a" => assert!(runs, "{chord}"),
                "v" | "1-9" => {
                    assert!(command.is_none(), "{chord}");
                    assert_eq!(state.tab, Tab::Me, "{chord}");
                }
                "l" | "x" => {
                    assert!(command.is_none(), "{chord}");
                    assert_eq!(
                        state.modal.as_ref().map(|open| open.kind),
                        Some(Modal::Confirm),
                        "{chord}"
                    );
                }
                "n" => {
                    assert!(command.is_none(), "{chord}");
                    assert_eq!(
                        state.modal.as_ref().map(|open| open.kind),
                        Some(Modal::InviteCreate),
                        "{chord}"
                    );
                }
                key => panic!("nothing checks what {key} does"),
            }
        }
    }

    /// Each key a pane's footer names, pressed on that pane's row: each
    /// runs the action its table gives that key, or opens the menu.
    #[test]
    fn every_key_a_panes_footer_names_does_what_it_says() {
        let footers = [
            (MeRow::OnMesh, LEAVE_FOOTER, fixtures::view()),
            (MeRow::Card, CARD_FOOTER, fixtures::view()),
            (MeRow::Envoy, ENVOY_FOOTER, fixtures::view()),
            (
                MeRow::Steering,
                steering_footer(false, false),
                fixtures::view(),
            ),
            (MeRow::Invites, INVITES_FOOTER, fixtures::invites_view()),
            (MeRow::Settings, LEAVE_FOOTER, fixtures::view()),
            (MeRow::Key, KEY_FOOTER, fixtures::view()),
        ];
        for (row, footer, view) in footers {
            let shown = me_key(row);
            let screen = me_on(120, 36, view.clone(), row).draw();
            assert!(screen.contains(footer[0]), "{row:?}:\n{screen}");
            for entry in footer {
                let key = entry.split(' ').next().unwrap();
                let mut harness = me_on(120, 36, view.clone(), row);
                if key == "Space" {
                    send(&mut harness, KeyCode::Char(' '));
                    assert!(state_of(&mut harness).menu, "{row:?}");
                    continue;
                }
                if key == "c" {
                    let first = actions()
                        .iter()
                        .filter(|spec| (spec.applies)(&target(&view, &shown), &CX).is_ok())
                        .find_map(|spec| (spec.command)(&target(&view, &shown)))
                        .unwrap();
                    send(&mut harness, KeyCode::Char('c'));
                    assert_eq!(harness.app.top_popup(), None, "{row:?}");
                    assert_eq!(harness.app.composer_text(), first, "{row:?}");
                    continue;
                }
                if row == MeRow::Steering && key == "l" {
                    send(&mut harness, KeyCode::Char('l'));
                    assert_eq!(state_of(&mut harness).tab, Tab::Steers);
                    continue;
                }
                let spec = actions()
                    .iter()
                    .find(|spec| {
                        spec.key == key && (spec.applies)(&target(&view, &shown), &CX).is_ok()
                    })
                    .unwrap_or_else(|| panic!("{key} does nothing on {row:?}"));
                let command = send(&mut harness, char_code(key));
                let line = (spec.command)(&target(&view, &shown));
                let runs_a_job = (spec.job)(&target(&view, &shown)).is_some()
                    || (spec.call)(&target(&view, &shown)).is_some();
                match runs_a_job {
                    true => {
                        assert!(matches!(command, Some(Command::RunPopup(_))), "{key}");
                    }
                    false if spec.opens.is_some() => {
                        assert_eq!(command, None, "{key}");
                        assert!(state_of(&mut harness).modal.is_some(), "{key}");
                    }
                    false if spec.danger => {
                        assert_eq!(command, None, "{key}");
                        let state = state_of(&mut harness);
                        assert_eq!(
                            state.modal.as_ref().map(|open| open.kind),
                            Some(Modal::Confirm),
                            "{key}"
                        );
                    }
                    false => {
                        let line = line.expect("an action with no job runs its line");
                        assert_eq!(
                            command,
                            Some(Command::RunLine(CommandPrefix::canonical(&line))),
                            "{key}"
                        );
                        assert_eq!(harness.app.top_popup(), None, "{key}");
                    }
                }
            }
        }
    }

    /// Each action's key pressed on the row it is for, as the user would.
    #[test]
    fn every_me_action_key_does_what_it_says() {
        for spec in actions() {
            let (row, view) = row_of(spec);
            let row = me_key(row);
            let mut state = me(view);
            select(&mut state, &row);
            let outcome = state.on_key(PopupKey::Act(spec.key.chars().next().unwrap()), &CX);
            match spec.key {
                _ if spec.opens.is_some() => {
                    assert!(matches!(outcome, PopupOutcome::None), "{}", spec.key);
                    assert!(state.modal.is_some(), "{} opens nothing", spec.key);
                }
                "l" => {
                    assert!(matches!(outcome, PopupOutcome::None));
                    assert!(state.modal.is_some(), "l asks nothing first");
                }
                "m" | "s" | "a" => {
                    assert!(
                        matches!(outcome, PopupOutcome::Run(PopupJob::Call(_))),
                        "{}",
                        spec.key
                    );
                    assert!(state.modal.is_none(), "{}", spec.key);
                }
                key => {
                    core_of(outcome);
                    assert!(state.modal.is_none(), "{key}");
                }
            }
        }
    }

    #[test]
    fn m_switches_to_each_mode_in_turn() {
        let row = me_key(MeRow::Envoy);
        for (mode, next) in [
            (MeshBrief::Auto, MeshBrief::Manual),
            (MeshBrief::Manual, MeshBrief::Off),
            (MeshBrief::Off, MeshBrief::Auto),
        ] {
            let view = fixtures::view_with(|view| view.me.envoy.brief_mode = mode);
            let line = (spec("m").command)(&target(&view, &row)).unwrap();
            assert!(line.ends_with(&format!(" {next}")), "{line}");
        }
    }

    /// `m` hands the loop a job on the context rather than a line for the
    /// REPL, and the job runs the verb's own body: it says what `.mesh envoy
    /// brief` prints and leaves the session in the same mode.
    #[test]
    #[serial]
    fn m_runs_the_brief_verb_body_on_the_context() {
        let row = me_key(MeRow::Envoy);
        let mut state = me(fixtures::view_with(|view| {
            view.me.envoy.brief_mode = MeshBrief::Manual;
        }));
        select(&mut state, &row);
        let PopupOutcome::Run(PopupJob::Call(job)) = state.on_key(PopupKey::Act('m'), &CX) else {
            panic!("m runs no job on the context");
        };
        let session = || {
            RequestContext::new(
                AppState::test_with(|config| config.mesh.brief = MeshBrief::Manual),
                WorkingMode::Repl,
            )
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut ctx = session();
        let said = runtime.block_on(job(&mut ctx)).unwrap();
        assert_eq!(ctx.app.config.mesh.brief, MeshBrief::Off);

        let _capture = capture::install();
        let mut repl = session();
        runtime
            .block_on(crate::repl::mesh::run(
                &mut repl,
                crate::utils::create_abort_signal(),
                Some("envoy brief off"),
            ))
            .unwrap();
        assert_eq!(capture::stdout_lines().join("\n"), said);
        assert_eq!(repl.app.config.mesh.brief, MeshBrief::Off);
    }

    /// The context `m` rewrites is away while a turn runs, so the switch waits
    /// for the reply as a typed `.mesh envoy brief` would.
    #[test]
    fn m_waits_for_the_reply_to_finish() {
        let row = me_key(MeRow::Envoy);
        let mut state = me(fixtures::view());
        select(&mut state, &row);
        let PopupOutcome::Run(job) = state.on_key(PopupKey::Act('m'), &CX) else {
            panic!("m runs nothing");
        };
        let turn = PopupCx {
            turn_running: true,
            ..CX
        };
        assert_eq!(job.blocked(&turn), Some(WAIT_FOR_REPLY));
        assert_eq!(job.blocked(&CX), None);
    }

    #[test]
    fn an_action_does_nothing_on_a_row_it_is_not_for() {
        for (spec, view) in actions()
            .iter()
            .flat_map(|spec| views().map(|view| (spec, view)))
        {
            let c = spec.key.chars().next().unwrap();
            for row in ROWS {
                let view = view.clone();
                let key = me_key(row);
                if (spec.applies)(&target(&view, &key), &CX).is_ok() {
                    continue;
                }
                assert_eq!((spec.command)(&target(&view, &key)), None, "{c} {row:?}");
                assert!((spec.job)(&target(&view, &key)).is_none(), "{c} {row:?}");
                assert!((spec.call)(&target(&view, &key)).is_none(), "{c} {row:?}");
                // The row takes the other action under the same key instead.
                let shadowed = actions().iter().any(|other| {
                    other.key == spec.key && (other.applies)(&target(&view, &key), &CX).is_ok()
                });
                if shadowed {
                    continue;
                }
                let mut state = me(view);
                select(&mut state, &key);
                assert!(matches!(
                    state.on_key(PopupKey::Act(c), &CX),
                    PopupOutcome::None
                ));
                assert!(state.modal.is_none(), "{c} {row:?}");
            }
        }
    }

    #[test]
    fn x_clears_only_a_note_there_is() {
        let row = me_key(MeRow::Envoy);
        let view = fixtures::view_with(|view| view.me.envoy.note = None);
        assert!(
            spec("X")
                .to_action(&target(&view, &row), &CX)
                .disabled
                .is_some()
        );
        let mut state = me(view);
        select(&mut state, &row);
        assert!(matches!(
            state.on_key(PopupKey::Act('X'), &CX),
            PopupOutcome::None
        ));
    }

    #[test]
    fn l_on_settings_asks_first_on_cancel_and_leaves_on_yes() {
        let settings = me_key(MeRow::Settings);
        let mut state = me(fixtures::view());
        select(&mut state, &settings);
        assert!(matches!(
            state.on_key(PopupKey::Act('l'), &CX),
            PopupOutcome::None
        ));
        assert_eq!(
            state.modal.as_ref().map(|open| open.kind),
            Some(Modal::Confirm)
        );
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::None
        ));
        assert!(state.modal.is_none(), "Enter straight away is Cancel");

        state.on_key(PopupKey::Act('l'), &CX);
        state.on_key(PopupKey::Up, &CX);
        match state.on_key(PopupKey::Enter, &CX) {
            PopupOutcome::Leave(line) => {
                assert_eq!(
                    Some(line),
                    (spec("l").command)(&target(&fixtures::view(), &settings))
                );
            }
            _ => panic!("yes does not leave the mesh"),
        }
    }

    #[test]
    fn l_on_steering_shows_the_full_log() {
        let mut state = me(fixtures::steer_view());
        select(&mut state, &me_key(MeRow::Steering));
        state.on_key(PopupKey::Act('l'), &CX);
        assert_eq!(state.tab, Tab::Steers);
        assert!(state.modal.is_none());
    }

    /// The frame's foot names the Steering row's own keys, the action keys
    /// kept on a small screen; the other rows keep the tab's hints.
    #[test]
    fn the_steering_row_hints_name_its_keys_and_the_other_rows_keep_enter() {
        let foot = |screen: String| {
            screen
                .lines()
                .find(|row| row.contains('└')) // debris-exempt: the drawn corner
                .unwrap_or_default()
                .to_string()
        };
        for (width, height, shown) in [
            (
                120,
                36,
                &["s steering on/off", "a autonomous on/off", "l log"][..],
            ),
            (
                80,
                24,
                &[
                    "s steering on/off",
                    "a autonomous on/off",
                    "l log",
                    "Esc close",
                ][..],
            ),
        ] {
            let row = foot(me_on(width, height, fixtures::steer_view(), MeRow::Steering).draw());
            for hint in shown {
                assert!(row.contains(hint), "{width}x{height} {hint}: {row}");
            }
            assert!(!row.contains("Enter open"), "{row}");
        }
        for row in ROWS.into_iter().filter(|row| *row != MeRow::Steering) {
            let shown = foot(me_on(120, 36, fixtures::steer_view(), row).draw());
            assert!(shown.contains("Enter open"), "{row:?}: {shown}");
            assert!(!shown.contains("l log"), "{row:?}: {shown}");
        }
    }

    /// Enter on the envoy and the settings runs the core that shows them
    /// and gives the pane the keys; on the other rows it only gives the keys.
    #[test]
    fn enter_runs_the_envoy_and_settings_cores_and_focuses_the_rest() {
        for row in ROWS {
            let mut harness = me_on(120, 36, fixtures::view(), row);
            let command = send(&mut harness, KeyCode::Enter);
            let runs = matches!(row, MeRow::Envoy | MeRow::Settings);
            assert_eq!(
                matches!(command, Some(Command::RunPopup(_))),
                runs,
                "{row:?}"
            );
            assert_eq!(state_of(&mut harness).pane(), PopupPane::Detail, "{row:?}");
        }
    }

    /// Each command line is the usage of a `.mesh` verb.
    #[test]
    fn each_command_is_spelled_as_its_verbs_usage() {
        for spec in actions() {
            let (row, view) = row_of(spec);
            let row = me_key(row);
            let line = (spec.command)(&target(&view, &row)).expect("each action names its command");
            let verb = COMMANDS
                .iter()
                .filter(|verb| {
                    let head = [".mesh", verb.group, verb.verb]
                        .into_iter()
                        .filter(|word| !word.is_empty())
                        .collect::<Vec<_>>()
                        .join(" ");
                    line == head || line.starts_with(&format!("{head} "))
                })
                .max_by_key(|verb| verb.group.len() + verb.verb.len())
                .unwrap_or_else(|| panic!("no verb runs {line}"));
            let words: Vec<&str> = line.split_whitespace().collect();
            let head_words = 1 + usize::from(!verb.group.is_empty()) + 1;
            for word in &words[head_words..] {
                let word = if *word == PLACEHOLDER { "\"" } else { word };
                assert!(verb.usage.contains(word), "{line}: {}", verb.usage);
            }
        }
    }

    /// A blank answer to the question `o` or `N` asks changes nothing.
    #[test]
    fn o_and_n_ask_for_their_text_and_a_blank_answer_changes_nothing() {
        for (key, row) in [('o', MeRow::Card), ('N', MeRow::Envoy)] {
            let mut state = me(fixtures::view());
            select(&mut state, &me_key(row));
            let job = core_of(state.on_key(PopupKey::Act(key), &CX));
            let prompter = ScriptedPrompter::new(vec![PromptAnswer::Text("  ".to_string())]);
            assert_eq!(run_with(job, &prompter).unwrap().text, Default::default());
            let asked = prompter.requests();
            assert_eq!(asked.len(), 1, "{key}");
            assert_eq!(asked[0].action, PromptAction::Input, "{key}");
        }
    }

    #[test]
    fn the_card_pane_shows_the_card_this_session_serves() {
        let view = fixtures::view();
        let this = view.me.this.as_ref().unwrap();
        let screen = me_on(120, 36, view.clone(), MeRow::Card).draw();
        let repo = this.card.repo.as_ref().unwrap();
        for shown in [
            this.name.as_str(),
            this.display_name.as_deref().unwrap(),
            this.card.objective.as_deref().unwrap(),
            repo.name.as_str(),
            repo.branch.as_deref().unwrap(),
        ] {
            assert!(screen.contains(shown), "{shown}:\n{screen}");
        }
    }

    #[test]
    fn the_envoy_pane_shows_the_note_the_memory_and_the_brief() {
        let view = fixtures::view();
        let envoy = &view.me.envoy;
        let screen = me_on(120, 36, view.clone(), MeRow::Envoy).draw();
        let EnvoyMemory::On {
            conversations,
            users,
        } = envoy.memory
        else {
            panic!("the fixture's envoy remembers");
        };
        let brief = envoy.brief.as_deref().unwrap();
        let opening: String = brief.split(' ').take(4).collect::<Vec<_>>().join(" ");
        for shown in [
            envoy.note.clone().unwrap(),
            counted(users, "user"),
            counted(conversations, "thread"),
            opening,
        ] {
            assert!(screen.contains(&shown), "{shown}:\n{screen}");
        }
    }

    #[test]
    fn settings_shows_only_what_config_yaml_holds() {
        let unset = me_on(120, 36, fixtures::view(), MeRow::Settings).draw();
        let set = me_on(120, 36, configured_view(), MeRow::Settings).draw();
        for configured in [&NODE[..8], INBOX, "Alex"] {
            assert!(set.contains(configured), "{configured}:\n{set}");
            assert!(!unset.contains(configured), "{configured}:\n{unset}");
        }
    }

    #[test]
    fn settings_of_lists_the_propagation_nodes_only_when_some_are_configured() {
        let nodes = |settings: &[super::super::super::view::Setting]| {
            settings
                .iter()
                .filter(|setting| setting.key == "propagation_nodes")
                .map(|setting| setting.value.clone())
                .collect::<Vec<_>>()
        };
        assert!(nodes(&settings_of(&MeshConfig::default())).is_empty());
        let mesh = MeshConfig {
            propagation_nodes: vec![NODE.to_string(), NODE.to_ascii_uppercase()],
            ..MeshConfig::default()
        };
        assert_eq!(nodes(&settings_of(&mesh)), [NODE[..8].to_string()]);
    }

    #[test]
    fn the_mailbox_key_names_the_sync_only_when_its_row_is_there() {
        let mailbox = |view: MeshView| {
            let screen = me_on(120, 36, view, MeRow::Settings).draw();
            screen
                .lines()
                .find(|line| line.contains("mesh.propagation_nodes"))
                .unwrap_or_else(|| panic!("no mailbox key:\n{screen}"))
                .to_string()
        };
        let synced = mailbox(configured_view());
        assert!(
            synced.contains("mesh.propagation_nodes; syncs every"),
            "{synced}"
        );
        let mut view = configured_view();
        view.me
            .settings
            .retain(|setting| setting.key != "propagation_sync_interval_secs");
        let unsynced = mailbox(view);
        assert!(!unsynced.contains(';'), "{unsynced}");
        assert!(!unsynced.contains("sync"), "{unsynced}");
    }

    #[test]
    fn the_on_the_mesh_pane_counts_who_is_online_and_names_your_other_sessions() {
        let view = fixtures::view();
        let this = view.me.this.as_ref().unwrap();
        let (person, _) = view.session(&this.id).unwrap();
        let screen = me_on(120, 36, view.clone(), MeRow::OnMesh).draw();
        for session in person
            .sessions
            .iter()
            .filter(|session| session.id != this.id)
        {
            assert!(
                screen.contains(&session.name),
                "{}:\n{screen}",
                session.name
            );
        }
        assert!(
            screen.contains(&format!("{} sessions", view.online())),
            "{screen}"
        );
    }

    #[test]
    fn the_mesh_key_pane_shows_the_short_ids() {
        let view = fixtures::view();
        let this = view.me.this.as_ref().unwrap();
        let screen = me_on(120, 36, view.clone(), MeRow::Key).draw();
        for id in [this.user.short(), this.id.short()] {
            assert!(screen.contains(id), "{id}:\n{screen}");
        }
    }

    #[test]
    fn peer_and_user_text_never_reaches_the_screen_unescaped() {
        let view = fixtures::view_with(|view| {
            let this = view.me.this.as_mut().unwrap();
            this.display_name = Some(INJECTED.to_string());
            this.card.objective = Some(INJECTED.to_string());
            view.me.envoy.note = Some(INJECTED.to_string());
            view.me.envoy.brief = Some(INJECTED.to_string());
        });
        for row in ROWS {
            let screen = me_on(120, 36, view.clone(), row).draw();
            assert!(!screen.contains('\u{1b}'), "{row:?}: {screen:?}");
            assert!(!screen.contains('\u{9b}'), "{row:?}: {screen:?}");
            assert!(!screen.contains('\u{7}'), "{row:?}: {screen:?}");
        }
    }

    /// The Steering pane at `width` by `height`; the narrow layout shows only
    /// the list until Enter opens the pane.
    fn steering_screen(width: u16, height: u16, view: MeshView) -> String {
        let mut harness = me_on(width, height, view, MeRow::Steering);
        if width == 80 {
            send(&mut harness, KeyCode::Enter);
        }
        harness.draw()
    }

    /// The screen's row naming `field`, for the value beside it.
    fn field_row<'a>(screen: &'a str, field: &str) -> &'a str {
        screen
            .lines()
            .find(|line| line.contains(&format!("{field} ")))
            .unwrap_or_else(|| panic!("no {field} row:\n{screen}"))
    }

    /// The value beside `field`, the rows it wraps to joined into one line.
    fn field_value(screen: &str, field: &str) -> String {
        let rows: Vec<&str> = screen.lines().collect();
        let named = format!("{field} ");
        let at = rows
            .iter()
            .position(|row| row.contains(&named))
            .unwrap_or_else(|| panic!("no {field} row:\n{screen}"));
        let column = rows[at][..rows[at].find(&named).unwrap()].chars().count();
        let is_border =
            |c: char| c == '"' || c.is_whitespace() || ('\u{2500}'..='\u{257f}').contains(&c);
        let mut pieces = Vec::new();
        for (index, row) in rows[at..].iter().enumerate() {
            let name: String = row
                .chars()
                .skip(column)
                .take(STEERING_NAME_COLUMNS)
                .collect();
            let value: String = row.chars().skip(column + STEERING_NAME_COLUMNS).collect();
            let value = value.trim_end_matches(is_border).trim_start();
            if index > 0 && (!name.trim().is_empty() || value.is_empty()) {
                break;
            }
            pieces.push(value.to_string());
        }
        pieces.join(" ")
    }

    #[test]
    fn the_steering_pane_keeps_its_fields_note_and_keys_at_every_size() {
        for (width, height) in [(120, 36), (80, 24), (160, 48)] {
            let screen = steering_screen(width, height, fixtures::steer_view());
            for shown in [
                "1 waiting",
                "Steering grants",
                "s steering off",
                "a autonomous on",
                "l full log",
                "c command",
            ] {
                assert!(
                    screen.contains(shown),
                    "{width}x{height} {shown}:\n{screen}"
                );
            }
            for (field, value) in [
                (
                    "Opt-in",
                    format!("On{BETWEEN}mesh.steering.enabled in config.yaml (read-only here)"),
                ),
                ("Switch", format!("On{BETWEEN}this session's setting")),
                ("Autonomous", format!("Off{BETWEEN}config")),
            ] {
                let shown = field_value(&screen, field);
                assert_eq!(shown, value, "{width}x{height}:\n{screen}");
            }
        }
        for (width, height) in [(120, 36), (160, 48)] {
            let screen = steering_screen(width, height, fixtures::steer_view());
            assert!(
                screen.contains("Autonomous turns off:"),
                "{width}x{height}:\n{screen}"
            );
        }
        let mut narrow = me_on(80, 24, fixtures::steer_view(), MeRow::Steering);
        send(&mut narrow, KeyCode::Enter);
        let first = narrow.draw();
        assert!(!first.contains("Autonomous turns off:"), "{first}");
        let mut scrolled = first;
        for _ in 0..5 {
            if scrolled.contains("Autonomous turns off:") {
                break;
            }
            send(&mut narrow, KeyCode::PageDown);
            scrolled = narrow.draw();
        }
        for shown in ["Autonomous turns off:", "s steering off", "c command"] {
            assert!(scrolled.contains(shown), "{shown}:\n{scrolled}");
        }
        let wide = steering_screen(120, 36, fixtures::steer_view());
        let bullet = glyphs::BULLET;
        for shown in [
            "Steering grants".to_string(),
            format!("{bullet} Maki{BETWEEN}granted 2d ago{BETWEEN}6 per hour (your default)"),
            "Kept out of steering in every session of yours".to_string(),
            format!("{bullet} review (Maki){BETWEEN}"),
            "Steers settled in the last seven days".to_string(),
            format!("{bullet} answered by your model ephemeris (Maki): \"Pin the CI image?\""),
            format!(
                "{bullet} answered by you ephemeris (Maki): \"Skip the flaky test?\"{BETWEEN}1d ago"
            ),
        ] {
            assert!(wide.contains(&shown), "{shown}:\n{wide}");
        }
    }

    #[test]
    fn your_model_is_named_only_when_it_cannot_take_a_steer() {
        let capable = steering_screen(120, 36, fixtures::steer_view());
        assert!(!capable.contains("Your model"), "{capable}");
        let mut view = fixtures::steer_view();
        view.steering.session.model_can_steer = false;
        let screen = steering_screen(120, 36, view);
        let row = field_row(&screen, "Your model");
        assert!(
            row.contains("not steering-capable (openai:gpt-4o)"),
            "{row}"
        );
        assert!(!row.contains(MODEL_HINT_LABEL), "{row}");
    }

    /// Only a session kept out in every session of yours is listed: one kept
    /// out of this session alone, or kept out nowhere, is not.
    #[test]
    fn the_kept_out_list_names_only_the_sessions_kept_out_everywhere() {
        let mut view = fixtures::steer_view();
        let this = view.me.this.as_ref().map(|this| this.id.clone());
        let mut others = view
            .people
            .iter_mut()
            .flat_map(|person| person.sessions.iter_mut())
            .filter(|session| session.kept_out.is_none() && Some(&session.id) != this.as_ref());
        let here_only = others.next().expect("a second session to keep out here");
        here_only.kept_out = Some(KeptOut::ThisSession);
        let here_only = here_only.name.clone();
        let nowhere = others.next().expect("a third session kept out nowhere");
        let nowhere = nowhere.name.clone();
        let everywhere: Vec<String> = view
            .people
            .iter()
            .flat_map(|person| &person.sessions)
            .filter(|session| session.kept_out == Some(KeptOut::EverySession))
            .map(|session| session.name.clone())
            .collect();
        assert_eq!(everywhere, ["review"]);
        let screen = steering_screen(160, 48, view);
        let list: Vec<&str> = screen
            .lines()
            .skip_while(|line| !line.contains("Kept out of steering in every session of yours"))
            .skip(1)
            .take_while(|line| !line.contains("Steers settled in the last seven days"))
            .filter(|line| line.contains(glyphs::BULLET))
            .collect();
        assert_eq!(list.len(), 1, "{screen}");
        assert!(
            list[0].contains(&format!("{} review (Maki)", glyphs::BULLET)),
            "{screen}"
        );
        for absent in [&here_only, &nowhere] {
            assert!(
                !list.iter().any(|line| line.contains(absent.as_str())),
                "{absent}:\n{screen}"
            );
        }
    }

    /// A pane too narrow for the Opt-in row's source wraps it under the
    /// value rather than cutting it at the edge.
    #[test]
    fn the_opt_in_row_keeps_its_whole_source_as_the_pane_narrows() {
        for (width, height) in [(120, 36), (100, 30), (80, 24)] {
            let screen = steering_screen(width, height, fixtures::steer_view());
            assert_eq!(
                field_value(&screen, "Opt-in"),
                format!("On{BETWEEN}{OPT_IN_KEY}"),
                "{width}x{height}:\n{screen}"
            );
        }
    }

    #[test]
    fn the_note_says_what_autonomous_turns_do_and_when_the_node_has_not_opted_in() {
        let mut view = fixtures::steer_view();
        view.steering.session.autonomous = true;
        view.steering.session.autonomous_source = SteeringSource::Session;
        view.steering.enabled = false;
        let screen = steering_screen(160, 48, view);
        for shown in [
            "Autonomous turns on:",
            "Steering is off on this Coyote",
            "mesh.steering.enabled: true in config.yaml",
            "s steering off",
            "a autonomous off",
        ] {
            assert!(screen.contains(shown), "{shown}:\n{screen}");
        }
        assert!(field_row(&screen, "Opt-in").contains(&format!("Off{BETWEEN}")));
        let autonomous = field_row(&screen, "Autonomous");
        assert!(
            autonomous.contains(&format!("On{BETWEEN}{THIS_SESSIONS_SETTING}")),
            "{autonomous}"
        );
    }

    /// The action `key` takes on the Steering row of `view`.
    fn steering_action(view: &MeshView, key: &str) -> &'static ActionSpec {
        let row = me_key(MeRow::Steering);
        actions()
            .iter()
            .find(|spec| spec.key == key && (spec.applies)(&target(view, &row), &CX).is_ok())
            .unwrap_or_else(|| panic!("no {key} on the Steering row"))
    }

    /// `s` turns the switch the other way and `a` the autonomous turns, each
    /// as a job on the context standing for its `.mesh steering` line.
    #[test]
    fn s_and_a_turn_the_setting_the_other_way() {
        let row = me_key(MeRow::Steering);
        for (switch_on, autonomous, switch_line, autonomous_line) in [
            (
                true,
                false,
                ".mesh steering off",
                ".mesh steering autonomous on",
            ),
            (
                false,
                true,
                ".mesh steering on",
                ".mesh steering autonomous off",
            ),
        ] {
            let mut view = fixtures::steer_view();
            view.steering.session.switch_on = switch_on;
            view.steering.session.autonomous = autonomous;
            for (key, line) in [("s", switch_line), ("a", autonomous_line)] {
                let spec = steering_action(&view, key);
                assert_eq!((spec.command)(&target(&view, &row)).as_deref(), Some(line));
                let mut state = me(view.clone());
                select(&mut state, &row);
                let c = key.chars().next().unwrap();
                assert!(
                    matches!(
                        state.on_key(PopupKey::Act(c), &CX),
                        PopupOutcome::Run(PopupJob::Call(_))
                    ),
                    "{key}"
                );
            }
        }
    }

    /// The invites fixture with Sam's invite alone open, beside the Me list
    /// as the other panes' snapshots stand.
    fn one_invite() -> MeshView {
        let mut view = steering_on(fixtures::invites_view());
        view.invites.truncate(1);
        view
    }

    /// `view` at `width` by `height` with `x` pressed on Invites.
    fn cancelling(width: u16, height: u16, view: MeshView) -> Harness {
        let mut harness = me_on(width, height, view, MeRow::Invites);
        send(&mut harness, KeyCode::Char('x'));
        harness.draw();
        harness
    }

    /// The area on Invites of `view` with the box `x` opens.
    fn cancel_open(view: MeshView) -> State {
        let mut state = me(view);
        select(&mut state, &me_key(MeRow::Invites));
        let outcome = state.on_key(PopupKey::Act('x'), &CX);
        assert!(matches!(outcome, PopupOutcome::None));
        assert_eq!(
            state.modal.as_ref().map(|open| open.kind),
            Some(Modal::Confirm)
        );
        state
    }

    fn composed(outcome: PopupOutcome) -> String {
        match outcome {
            PopupOutcome::ToComposer(line) => line,
            _ => panic!("nothing went to the composer"),
        }
    }

    /// The mark before each listed invite; the transcript under the pop-up
    /// draws bare bullets of its own.
    fn listed_mark() -> String {
        format!("{} ", glyphs::BULLET)
    }

    #[test]
    fn the_invites_row_follows_steering_and_counts_the_open_invites() {
        let state = me(fixtures::invites_view());
        let shown: Vec<RowKey> = state
            .tree
            .visible(&state.folds)
            .map(|row| row.key.clone())
            .collect();
        let steering = shown
            .iter()
            .position(|row| *row == me_key(MeRow::Steering))
            .unwrap();
        assert_eq!(shown[steering + 1], me_key(MeRow::Invites));
        assert_eq!(tag(&state, MeRow::Invites), "2 open");
        assert_eq!(tag(&me(fixtures::view()), MeRow::Invites), "");
        let mut refused = fixtures::invites_view();
        refused.invites_refusal = fixtures::refused_view().invites_refusal;
        assert_eq!(tag(&me(refused), MeRow::Invites), "");
    }

    #[test]
    fn the_invites_snapshots() {
        let view = steering_on(fixtures::invites_view());
        snapshot("me_invites", &view, MeRow::Invites);
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            insta::assert_snapshot!(
                "me_invites_160x48",
                me_on(160, 48, view, MeRow::Invites).draw()
            );
        });
    }

    #[test]
    fn the_cancel_box_snapshots() {
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            for (width, height) in [(120, 36), (80, 24), (160, 48)] {
                let mut harness = cancelling(width, height, one_invite());
                insta::assert_snapshot!(
                    format!("me_invites_cancel_{width}x{height}"),
                    harness.draw()
                );
                if width == 120 {
                    insta::assert_snapshot!(
                        format!("me_invites_cancel_tokens_{width}x{height}"),
                        token_screen(&mut harness, width, height)
                    );
                }
            }
        });
    }

    #[test]
    fn the_pick_box_snapshots() {
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            for (width, height) in [(120, 36), (80, 24), (160, 48)] {
                let view = steering_on(fixtures::invites_view());
                insta::assert_snapshot!(
                    format!("me_invites_pick_{width}x{height}"),
                    cancelling(width, height, view).draw()
                );
            }
        });
    }

    #[test]
    fn the_pick_box_keeps_its_question_options_same_as_and_keys_at_every_size() {
        for (width, height) in [(80, 24), (120, 36), (160, 48)] {
            let view = steering_on(fixtures::invites_view());
            let screen = cancelling(width, height, view).draw();
            let mut shown = vec![
                CANCEL_TITLE,
                "Sam",
                INVITE_NO_LABEL,
                SAME_AS,
                ".mesh invite cancel Sam",
            ];
            shown.extend(PICK_HINTS[0]);
            for shown in shown {
                assert!(
                    screen.contains(shown),
                    "{width}x{height} {shown}:\n{screen}"
                );
            }
        }
    }

    #[test]
    fn the_invites_pane_lists_each_open_invite_and_keeps_its_keys_at_every_size() {
        for (width, height) in [(120, 36), (80, 24), (160, 48)] {
            let mut harness = me_on(width, height, fixtures::invites_view(), MeRow::Invites);
            if width == 80 {
                send(&mut harness, KeyCode::Enter);
            }
            let screen = harness.draw();
            for shown in [
                "2 open",
                "Sam",
                "3fa9c1",
                INVITE_NO_LABEL,
                "b27e04",
                "a accept a reply code",
                "x cancel",
                "c command",
            ] {
                assert!(
                    screen.contains(shown),
                    "{width}x{height} {shown}:\n{screen}"
                );
            }
            let bullets = screen.matches(&listed_mark()).count();
            assert_eq!(bullets, 2, "{width}x{height}:\n{screen}");
        }
    }

    #[test]
    fn the_cancel_box_keeps_its_question_note_line_and_keys_at_every_size() {
        for (width, height) in [(80, 24), (120, 36), (160, 48)] {
            let screen = cancelling(width, height, one_invite()).draw();
            let mut shown = vec![
                CANCEL_TITLE,
                "Same as",
                ".mesh invite cancel Sam",
                "y cancel it",
                "n keep it",
            ];
            shown.extend(CANCEL_NOTE.split_whitespace());
            for shown in shown {
                assert!(
                    screen.contains(shown),
                    "{width}x{height} {shown}:\n{screen}"
                );
            }
        }
    }

    #[test]
    fn with_no_invites_to_show_the_pane_says_why_and_x_is_refused() {
        let refused = fixtures::refused_view();
        let refusal = printable(refused.invites_refusal.as_deref().unwrap());
        let row = me_key(MeRow::Invites);
        for (view, said) in [
            (fixtures::view(), NO_OPEN_INVITES.to_string()),
            (refused, refusal),
        ] {
            let screen = me_on(120, 36, view.clone(), MeRow::Invites).draw();
            assert!(screen.contains(&said), "{said}:\n{screen}");
            assert!(!screen.contains(&listed_mark()), "{screen}");
            let action = spec("x").to_action(&target(&view, &row), &CX);
            assert_eq!(action.disabled.as_deref(), Some(NO_OPEN_INVITES));
            let mut state = me(view);
            select(&mut state, &row);
            assert!(matches!(
                state.on_key(PopupKey::Act('x'), &CX),
                PopupOutcome::None
            ));
            assert!(state.modal.is_none());
        }
    }

    #[test]
    fn a_label_is_drawn_printable_and_one_that_is_not_cancels_by_its_id() {
        let mut view = one_invite();
        view.invites[0].label = Some(INJECTED.to_string());
        let row = me_key(MeRow::Invites);
        let line = (spec("x").command)(&target(&view, &row));
        assert_eq!(line.as_deref(), Some(".mesh invite cancel 3fa9c1"));
        let pane = me_on(120, 36, view.clone(), MeRow::Invites).draw();
        let asked = cancelling(120, 36, view).draw();
        assert!(asked.contains(".mesh invite cancel 3fa9c1"), "{asked}");
        for screen in [pane, asked] {
            for raw in ['\u{1b}', '\u{9b}', '\u{7}'] {
                assert!(!screen.contains(raw), "{screen:?}");
            }
        }
    }

    #[test]
    fn the_cancel_word_is_a_label_that_alone_finds_the_invite_else_its_id() {
        let invites = fixtures::invites_view().invites;
        assert_eq!(cancel_word(&invites[0], &invites), "Sam");
        assert_eq!(cancel_word(&invites[1], &invites), "b27e04");
        let labelled = |label: &str| {
            let mut all = invites.clone();
            all[0].label = Some(label.to_string());
            all
        };
        let mut twice = invites.clone();
        twice[1].label = Some("Sam".to_string());
        assert_eq!(cancel_word(&twice[0], &twice), "3fa9c1");
        for label in ["mesh-laptop", "MESH-laptop", " Sam", "Sam ", "", "Sam\u{7}"] {
            let all = labelled(label);
            assert_eq!(cancel_word(&all[0], &all), "3fa9c1", "{label:?}");
        }
    }

    #[test]
    fn a_and_n_on_invites_open_the_accept_and_invite_dialogs_and_a_on_steering_still_switches() {
        for (key, modal) in [('a', Modal::InviteAccept), ('n', Modal::InviteCreate)] {
            let mut state = me(fixtures::invites_view());
            select(&mut state, &me_key(MeRow::Invites));
            let outcome = state.on_key(PopupKey::Act(key), &CX);
            assert!(matches!(outcome, PopupOutcome::None), "{key}");
            assert_eq!(state.modal.as_ref().map(|open| open.kind), Some(modal));
        }
        let mut state = me(fixtures::invites_view());
        select(&mut state, &me_key(MeRow::Steering));
        assert!(matches!(
            state.on_key(PopupKey::Act('a'), &CX),
            PopupOutcome::Run(PopupJob::Call(_))
        ));
        assert!(state.modal.is_none());
    }

    #[test]
    fn a_n_and_x_off_the_invites_row_are_refused_with_highlight_invites() {
        let view = fixtures::invites_view();
        let row = me_key(MeRow::Card);
        for verb in [Verb::InviteAccept, Verb::InviteCreate, Verb::InviteCancel] {
            let spec = actions()
                .iter()
                .find(|spec| spec.verb == Some(verb))
                .unwrap_or_else(|| panic!("no action runs {verb:?}"));
            let action = spec.to_action(&target(&view, &row), &CX);
            assert_eq!(action.disabled.as_deref(), Some(NOT_INVITES), "{verb:?}");
        }
    }

    #[test]
    fn x_on_one_invite_asks_yes_or_no_and_only_y_cancels() {
        for key in [PopupKey::Act('n'), PopupKey::Esc] {
            let mut state = cancel_open(one_invite());
            assert!(matches!(state.on_key(key, &CX), PopupOutcome::None));
            assert!(state.modal.is_none(), "{key:?}");
        }
        let mut state = cancel_open(one_invite());
        assert!(matches!(
            state.on_key(PopupKey::Enter, &CX),
            PopupOutcome::None
        ));
        assert!(state.modal.is_some(), "Enter is no yes");
        let line = composed(state.on_key(PopupKey::Act('c'), &CX));
        assert_eq!(line, ".mesh invite cancel Sam");
        let mut state = cancel_open(one_invite());
        core_of(state.on_key(PopupKey::Act('y'), &CX));
        assert!(state.modal.is_none());
    }

    #[test]
    fn x_on_several_invites_asks_which_first() {
        let mut state = cancel_open(fixtures::invites_view());
        assert!(matches!(
            state.on_key(PopupKey::Act('y'), &CX),
            PopupOutcome::None
        ));
        assert!(state.modal.is_some(), "y chooses no invite");
        let line = composed(state.on_key(PopupKey::Act('c'), &CX));
        assert_eq!(line, ".mesh invite cancel Sam");

        let mut state = cancel_open(fixtures::invites_view());
        state.on_key(PopupKey::Down, &CX);
        state.on_key(PopupKey::Enter, &CX);
        let line = composed(state.on_key(PopupKey::Act('c'), &CX));
        assert!(line.ends_with("b27e04"), "{line}");

        let mut state = cancel_open(fixtures::invites_view());
        state.on_key(PopupKey::Down, &CX);
        state.on_key(PopupKey::Enter, &CX);
        core_of(state.on_key(PopupKey::Act('y'), &CX));

        let mut state = cancel_open(fixtures::invites_view());
        state.on_key(PopupKey::Esc, &CX);
        assert!(state.modal.is_none());
    }

    #[test]
    fn past_nine_invites_the_pick_keeps_its_radio_look_and_same_as_line() {
        let view = fixtures::view_with(|view| {
            let sam = fixtures::invites_view().invites.remove(0);
            view.invites = (0..12)
                .map(|at| Invite {
                    label: Some(format!("guest{at}")),
                    id: format!("{at:06}"),
                    ..sam.clone()
                })
                .collect();
        });
        insta::with_settings!({ snapshot_path => "../snapshots" }, {
            for (width, height) in [(80, 24), (120, 36)] {
                let mut harness = cancelling(width, height, view.clone());
                let screen = harness.draw();
                let radio = ["●  guest0", "○  guest1"]; // debris-exempt: the radio marks are drawn
                for shown in radio.into_iter().chain([".mesh invite cancel guest0"]) {
                    assert!(screen.contains(shown), "{width}x{height} {shown}:\n{screen}");
                }
                insta::assert_snapshot!(
                    format!("me_invites_pick_past_nine_{width}x{height}"),
                    screen
                );
                for _ in 0..10 {
                    send(&mut harness, KeyCode::Down);
                }
                let screen = harness.draw();
                let highlighted = "●  guest10"; // debris-exempt: the radio mark is drawn
                for shown in [highlighted, ".mesh invite cancel guest10"] {
                    assert!(screen.contains(shown), "{width}x{height} {shown}:\n{screen}");
                }
            }
        });
        let mut state = cancel_open(view);
        for _ in 0..10 {
            state.on_key(PopupKey::Down, &CX);
        }
        state.on_key(PopupKey::Enter, &CX);
        let line = composed(state.on_key(PopupKey::Act('c'), &CX));
        assert_eq!(line, ".mesh invite cancel guest10");
    }

    #[test]
    #[serial]
    fn y_gives_the_cores_refusal_when_no_open_invite_matches() {
        let _guard = crate::testing::TestConfigDirGuard::new("tui-me-invite-cancel-none");
        let mut state = cancel_open(one_invite());
        let job = core_of(state.on_key(PopupKey::Act('y'), &CX));
        let refused = run_with(job, &ScriptedPrompter::refusing()).map(|said| said.text.plain());
        assert_eq!(
            refused.map_err(|err| err.to_string()),
            Err(INVITE_NOT_FOUND.into())
        );
    }

    #[test]
    #[serial]
    fn y_cancels_one_of_two_invites_sharing_a_label_by_its_id() {
        let _guard = crate::testing::TestConfigDirGuard::new("tui-me-invite-cancel-twin");
        let app = AppState::test_default();
        let store = InviteStore::new(&crate::config::paths::cache_dir());
        for _ in 0..2 {
            let invite = NewInvite {
                scope: InviteScope::Session,
                lifetime: Duration::from_secs(3_600),
                uses: 1,
                label: Some("Bob".to_string()),
            };
            store.create([7; 16], invite, SystemTime::now()).unwrap();
        }
        let open = || invite_list_rows(&app, SystemTime::now()).unwrap();
        let rows = open();
        let view = fixtures::view_with(|view| {
            view.invites = rows
                .iter()
                .map(|row| Invite {
                    label: row.label.clone(),
                    trusts: row.trusts,
                    uses_left: row.uses_left,
                    expires_in: row.expires_in,
                    made_ago: row.made_ago,
                    id: row.id.clone(),
                })
                .collect();
        });
        let mut state = cancel_open(view);
        state.on_key(PopupKey::Down, &CX);
        state.on_key(PopupKey::Enter, &CX);
        let job = core_of(state.on_key(PopupKey::Act('y'), &CX));
        let said = run_with(job, &ScriptedPrompter::refusing()).unwrap();
        assert_eq!(said.text.plain(), INVITE_CANCELLED);
        let left: Vec<String> = open().into_iter().map(|row| row.id).collect();
        assert_eq!(left, [rows[0].id.clone()]);
    }

    #[cfg(unix)]
    mod live {
        use super::super::super::super::view::{self, started_runtime};
        use super::*;
        use crate::config::{Session, refresh_mesh_snapshot};
        use crate::testing::TestConfigDirGuard;

        /// `s` and `a` run the verbs' bodies on the context, which flips this
        /// session's switch and its autonomous turns, and the view read
        /// afterwards shows the new values in the pane.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[serial]
        async fn s_and_a_flip_the_sessions_steering_and_the_reloaded_pane_shows_it() {
            let tag = "tui-me-steering-flip";
            let _guard = TestConfigDirGuard::new(tag);
            let started = started_runtime(tag).await;
            let mut ctx = RequestContext::new(
                AppState::test_with(|config| config.mesh.steering.enabled = true),
                WorkingMode::Repl,
            );
            ctx.app.mesh.install(started.runtime.clone()).unwrap();
            ctx.session = Some(Session::default());
            refresh_mesh_snapshot(&ctx);
            let before = view::load(&ctx.app).await.unwrap().steering.session;

            for key in ['s', 'a'] {
                let mut state = me(view::load(&ctx.app).await.unwrap());
                select(&mut state, &me_key(MeRow::Steering));
                let PopupOutcome::Run(PopupJob::Call(job)) = state.on_key(PopupKey::Act(key), &CX)
                else {
                    panic!("{key} runs no job on the context");
                };
                job(&mut ctx).await.unwrap();
            }

            let after = view::load(&ctx.app).await.unwrap();
            let session = &after.steering.session;
            assert_eq!(session.switch_on, !before.switch_on);
            assert_eq!(session.autonomous, !before.autonomous);
            assert_eq!(session.autonomous_source, SteeringSource::Session);
            let shown = |on: bool| format!("{}{BETWEEN}", if on { "On" } else { "Off" });
            let screen = steering_screen(120, 36, after.clone());
            let switch = field_row(&screen, "Switch");
            assert!(switch.contains(&shown(session.switch_on)), "{switch}");
            let autonomous = field_row(&screen, "Autonomous");
            assert!(
                autonomous.contains(&format!(
                    "{}{THIS_SESSIONS_SETTING}",
                    shown(session.autonomous)
                )),
                "{autonomous}"
            );

            assert!(ctx.app.mesh.stop().await.unwrap());
            started.relay_handle.abort();
        }
    }
}
