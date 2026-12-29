use super::*;

use crate::config::AppState;

pub(super) fn brief(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    let outcome = match classify_brief(rest) {
        BriefArg::Show => brief_apply(&cx),
        BriefArg::Note(text) => brief_note_apply(&cx, Some(text)),
        BriefArg::NoteClear => brief_note_apply(&cx, None),
        BriefArg::Mode(mode) => brief_mode_apply(ctx, mode),
        BriefArg::Retired(word) => bail!(
            "{}",
            ctx.render_hints(&format!(
                ".mesh envoy brief has no '{word}' argument. Set the note with `.mesh envoy brief note \"text\"` and remove it with `.mesh envoy brief note clear`."
            ))
        ),
        BriefArg::Help => {
            MeshOutput.usage("envoy", "brief");
            return Ok(());
        }
    };
    say_outcome_always(outcome);
    Ok(())
}

/// What the envoy answers other sessions from: the brief mode, its sections and the brief.
pub(crate) async fn brief_core(cx: &CoreCx<'_>, _consent: Consent) -> Result<CoreOutcome> {
    Ok(brief_apply(cx))
}

fn brief_apply(cx: &CoreCx<'_>) -> CoreOutcome {
    let mode = cx.app.config.mesh.brief;
    let text = match cx.app.mesh.brief() {
        Some(brief) => format!(
            "brief mode: {mode}\nsections: {}\n{}",
            brief_sections(&brief, mode),
            brief.render_for_human()
        ),
        None if mode == MeshBrief::Off => format!("brief mode: {mode}\n{BRIEF_OFF_BARE}"),
        None => format!("brief mode: {mode}\n{BRIEF_NOT_YET}"),
    };
    hinted_outcome(cx, &text)
}

/// Sets the note the envoy adds to the brief, or clears it with `None`.
pub(crate) async fn brief_note_core(
    cx: &CoreCx<'_>,
    note: Option<&str>,
    _consent: Consent,
) -> Result<CoreOutcome> {
    Ok(brief_note_apply(cx, note))
}

fn brief_note_apply(cx: &CoreCx<'_>, note: Option<&str>) -> CoreOutcome {
    cx.app.mesh.set_user_brief(note.map(str::to_string));
    let line = match note {
        None => NOTE_CLEARED_LINE,
        // Under off the bare verb shows no sections, so the next command is the mode
        // that will carry the note, not `.mesh envoy brief`.
        Some(_) if cx.app.config.mesh.brief != MeshBrief::Off => NOTE_SET_LINE,
        Some(_) => NOTE_HELD_LINE,
    };
    hinted_outcome(cx, line)
}

/// The brief mode lives in the session's in-memory config, which only the context can
/// rewrite.
pub(crate) fn brief_mode_apply(ctx: &mut RequestContext, mode: MeshBrief) -> CoreOutcome {
    ctx.set_mesh_brief_for_session(mode);
    CoreOutcome {
        text: ctx.render_hints(brief_mode_line(mode)).into_owned().into(),
        warnings: Vec::new(),
    }
}

/// `text` with its hints spelled in the session's configured prefix.
fn hinted_outcome(cx: &CoreCx<'_>, text: &str) -> CoreOutcome {
    CoreOutcome {
        text: cx
            .app
            .config
            .command_prefix
            .render_hints(text)
            .into_owned()
            .into(),
        warnings: Vec::new(),
    }
}

pub(crate) const BRIEF_OFF_BARE: &str = "No brief is assembled in off mode: your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card. .mesh envoy brief auto or .mesh envoy brief manual turns it back on.";
pub(crate) const BRIEF_NOT_YET: &str =
    "No brief is assembled yet: it is built at the first turn boundary after the mesh is on.";
pub(crate) const NOTE_SET_LINE: &str = "Note set; your envoy includes it the next time it answers another session (with the card and, in auto mode, the digest). Run `.mesh envoy brief` to see what your envoy answers from.";
pub(crate) const NOTE_HELD_LINE: &str = "Note set, but brief mode is off, so your envoy does not include it until `.mesh envoy brief auto` or `.mesh envoy brief manual`; then it goes with the card (and, in auto mode, the digest).";
pub(crate) const NOTE_CLEARED_LINE: &str = "Note cleared; your envoy answers other sessions without it from now on. `.mesh envoy brief note \"text\"` sets a new one.";

/// The confirmation for `.mesh envoy brief auto|manual|off`: what the envoy answers peers from
/// under the new mode, and the command that shows or reverses it.
fn brief_mode_line(mode: MeshBrief) -> &'static str {
    match mode {
        MeshBrief::Auto => BRIEF_MODE_AUTO_LINE,
        MeshBrief::Manual => BRIEF_MODE_MANUAL_LINE,
        MeshBrief::Off => BRIEF_MODE_OFF_LINE,
    }
}

pub(crate) const BRIEF_MODE_AUTO_LINE: &str = "Brief mode is auto for this session: your envoy answers other sessions from the status card, the session digest, your note and the todo list (the digest is model-written, so it spends tokens). config.yaml is not changed; the change applies at the next turn boundary. Run .mesh envoy brief to see the sections.";
pub(crate) const BRIEF_MODE_MANUAL_LINE: &str = "Brief mode is manual for this session: your envoy answers other sessions from the status card, your note and the todo list; no model spend. config.yaml is not changed; the change applies at the next turn boundary. Run .mesh envoy brief to see the sections.";
pub(crate) const BRIEF_MODE_OFF_LINE: &str = "Brief mode is off for this session: no brief is assembled, so your envoy answers other sessions with nothing about this session behind it; sessions that ask still get the status card. config.yaml is not changed; the change applies at the next turn boundary. .mesh envoy brief auto or .mesh envoy brief manual turns the brief back on.";

/// One label per section the brief is assembled from, present or not, so the user sees
/// what the envoy answers from and what `.mesh envoy brief note` would add. `mode` is the
/// session's brief mode; `sources` describe the brief actually assembled.
fn brief_sections(brief: &Brief, mode: MeshBrief) -> String {
    let has = |source| brief.sources.contains(&source);
    let card = if has(BriefSource::Card) {
        BRIEF_CARD_LABEL
    } else {
        BRIEF_CARD_EMPTY_LABEL
    };
    let digest = match brief.digest_generated_at {
        Some(generated_at) => format!(
            "{BRIEF_DIGEST_AS_OF_LEAD}{}{BRIEF_DIGEST_AS_OF_TAIL}",
            rfc3339_utc(generated_at)
        ),
        _ if mode == MeshBrief::Auto => BRIEF_DIGEST_NONE_YET_LABEL.to_string(),
        _ => format!("{BRIEF_DIGEST_UNUSED_LEAD}{mode}{BRIEF_DIGEST_UNUSED_TAIL}"),
    };
    let session_note = if has(BriefSource::SessionNote) {
        BRIEF_SESSION_NOTE_LABEL
    } else if mode == MeshBrief::Auto {
        BRIEF_SESSION_NOTE_NONE_LABEL
    } else {
        BRIEF_SESSION_NOTE_MANUAL_LABEL
    };
    let note = if has(BriefSource::UserBrief) {
        BRIEF_NOTE_LABEL
    } else {
        BRIEF_NOTE_NONE_LABEL
    };
    let todo = if has(BriefSource::Todo) {
        BRIEF_TODO_LABEL
    } else {
        BRIEF_TODO_EMPTY_LABEL
    };
    [card, &digest, session_note, note, todo].join(BRIEF_SECTION_SEPARATOR)
}

pub(crate) const BRIEF_CARD_LABEL: &str = "card";
pub(crate) const BRIEF_CARD_EMPTY_LABEL: &str = "card (empty)";
pub(crate) const BRIEF_DIGEST_AS_OF_LEAD: &str = "digest (as of ";
pub(crate) const BRIEF_DIGEST_AS_OF_TAIL: &str = ")";
pub(crate) const BRIEF_DIGEST_NONE_YET_LABEL: &str = "digest (none yet)";
pub(crate) const BRIEF_DIGEST_UNUSED_LEAD: &str = "digest (not used in ";
pub(crate) const BRIEF_DIGEST_UNUSED_TAIL: &str = " mode)";
pub(crate) const BRIEF_SESSION_NOTE_LABEL: &str = "session notes";
pub(crate) const BRIEF_SESSION_NOTE_NONE_LABEL: &str =
    "session notes (none; the model writes them with mesh__envoy_note)";
pub(crate) const BRIEF_SESSION_NOTE_MANUAL_LABEL: &str =
    "session notes (not served in manual mode, which keeps model-written text out)";
pub(crate) const BRIEF_NOTE_LABEL: &str = "your note";
pub(crate) const BRIEF_NOTE_NONE_LABEL: &str =
    "your note (none; .mesh envoy brief note \"text\" sets it)";
pub(crate) const BRIEF_TODO_LABEL: &str = "todo";
pub(crate) const BRIEF_TODO_EMPTY_LABEL: &str = "todo (empty)";
pub(crate) const BRIEF_SECTION_SEPARATOR: &str = " . ";

/// `.mesh envoy memory forget <identity|all> [thread]`: forgets what the envoy remembers of a
/// peer's threads in every instance's store, the one this node serves and any fork's or
/// re-keyed predecessor's alike. What would go is listed first; nothing is asked or
/// written when the scope names nothing remembered. A conversation is counted once however
/// many instance stores hold a record of it; the record count is added when more went.
///
/// What is reported forgotten is read back from the stores after the sweep, so a store
/// that refused the delete is logged and what it still holds is named, with the command
/// that forgets it once the store can be written. A store whose index cannot be read is
/// counted as such in the listing and the result: `all` empties it unread, record files
/// and index alike; an identity or thread scope leaves it as it is and names
/// `.mesh envoy memory forget all` as the way to empty it. `all` also removes record files no
/// index names, and counts them. Runs with the mesh off and with
/// `mesh.envoy_memory.enabled` false, since the records may be on disk from when it was on.
pub(super) fn memory(ctx: &RequestContext, rest: Option<&str>) -> Result<()> {
    let Some((sub_verb, rest)) = split_verb(rest) else {
        MeshOutput.usage("envoy", "memory");
        return Ok(());
    };
    if sub_verb != "forget" {
        bail!(
            "'{sub_verb}' is not a `.mesh envoy memory` command; `forget` is the one it takes. {}",
            render_verb_help("envoy", "memory")
        );
    }
    let cache_dir = memory_cache_dir(&ctx.app);
    let config = &ctx.app.config.mesh.envoy_memory;
    // The stores are read again below with their errors kept; a prefix only needs the
    // identities, and an unreadable store then simply offers none.
    let remembered_identities = || {
        EnvoySessions::remembered_everywhere(&cache_dir, config)
            .map(|remembered| remembered.by_identity.keys().cloned().collect())
            .unwrap_or_default()
    };
    let args = match parse_memory_forget_args(ctx, rest, &remembered_identities)? {
        Some(args) => args,
        None => {
            // `all` stays typed only: a picker that offered it would empty every store
            // one keypress away from a user's entry.
            let Some(identity) = pick_missing(
                ctx,
                "envoy",
                "memory",
                "Forget what the envoy remembers of which user?",
                |runtime| {
                    let users = standings_of(runtime, remembered_identities());
                    user_choices(&runtime.namer(), &users, |_| true)
                },
            )?
            else {
                return Ok(());
            };
            let line = format!("{identity} {}", rest.unwrap_or(""));
            match parse_memory_forget_args(ctx, Some(&line), &remembered_identities)? {
                Some(args) => args,
                None => return Ok(()),
            }
        }
    };
    let abort = crate::utils::create_abort_signal();
    let cx = CoreCx {
        app: &ctx.app,
        abort: &abort,
        prompter: ctx.prompter.as_ref(),
    };
    let reach = ForgetReach::read(&cx, &args.scope)?;
    if let Some(text) = reach.nothing_text(&args.scope) {
        out_text(&text);
        return Ok(());
    }
    if args.dry_run {
        out_text(&reach.dry_run_text());
        return Ok(());
    }
    let shown = reach.shown_text().map(|text| out_text_shown(&text));
    if !confirm_or_flag_showing(
        ctx.prompter.as_ref(),
        &memory_forget_confirm(&reach).text().plain(),
        shown.as_deref(),
        "--yes",
        args.yes,
    )? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    say_outcome_always(memory_forget_apply(&cx, &args.scope, &reach)?);
    Ok(())
}

fn memory_cache_dir(app: &AppState) -> PathBuf {
    app.mesh
        .get()
        .map(|runtime| runtime.cache_dir().to_path_buf())
        .unwrap_or_else(|| MeshPaths::from_env().cache_dir)
}

/// What a forget of a scope reaches, read from every instance's store before anything
/// is asked. The forget reports against it, so what the human agreed to is what the
/// result counts.
pub(crate) struct ForgetReach {
    preview: ForgetPreview,
    subject: String,
    note: Option<String>,
    unreadable: usize,
    in_reach: bool,
}

impl ForgetReach {
    pub(crate) fn read(cx: &CoreCx<'_>, scope: &ForgetScope) -> Result<Self> {
        let remembered = EnvoySessions::remembered_everywhere(
            &memory_cache_dir(cx.app),
            &cx.app.config.mesh.envoy_memory,
        )?;
        let preview = forget_preview(scope, &remembered.by_identity);
        let all = matches!(scope, ForgetScope::All);
        let unreadable = remembered.unreadable_stores;
        let orphans = if all { remembered.orphans } else { 0 };
        let note = if all {
            None
        } else {
            unreadable_note(unreadable)
        };
        let in_reach = if all {
            !remembered.is_empty()
        } else {
            preview.count > 0
        };
        let subject = match scope {
            ForgetScope::All => {
                let mut parts = Vec::new();
                if preview.count > 0 {
                    parts.push(format!(
                        "{} of {}",
                        conversations(preview.count),
                        plural(remembered.by_identity.len(), "user", "users")
                    ));
                }
                if orphans > 0 {
                    parts.push(orphan_files(orphans));
                }
                if unreadable > 0 {
                    parts.push(unreadable_stores(unreadable));
                }
                join_and(&parts)
            }
            ForgetScope::Identity(identity) => {
                format!(
                    "{} of user {}",
                    conversations(preview.count),
                    short(identity)
                )
            }
            ForgetScope::Thread { identity, thread } => {
                format!(
                    "the remembered thread '{thread}' of user {}",
                    short(identity)
                )
            }
        };
        Ok(Self {
            preview,
            subject,
            note,
            unreadable,
            in_reach,
        })
    }

    /// What is said when `scope` names nothing remembered; nothing is asked or written then.
    pub(crate) fn nothing_text(&self, scope: &ForgetScope) -> Option<String> {
        if self.in_reach {
            return None;
        }
        let reach = if self.unreadable > 0 {
            " in the stores that can be read"
        } else {
            ""
        };
        let mut lines = vec![match scope {
            ForgetScope::All => "The envoy remembers nothing.".to_string(),
            ForgetScope::Identity(identity) => format!(
                "The envoy remembers nothing of user {}{reach}.",
                short(identity)
            ),
            ForgetScope::Thread { identity, thread } => format!(
                "The envoy remembers no thread '{thread}' of user {}{reach}.",
                short(identity)
            ),
        }];
        lines.extend(self.note.clone());
        Some(lines.join("\n"))
    }

    fn dry_run_text(&self) -> String {
        let subject = &self.subject;
        let mut lines = vec![if self.preview.rows.is_empty() {
            format!("Would forget {subject}.")
        } else {
            format!("Would forget {subject}:")
        }];
        lines.extend(self.preview.rows.iter().cloned());
        lines.extend(self.note.clone());
        lines.push(DRY_RUN_NOTHING_CHANGED.to_string());
        lines.join("\n")
    }

    /// The listing shown above the question; `None` for a single thread, which has no rows.
    fn shown_text(&self) -> Option<String> {
        (!self.preview.rows.is_empty()).then(|| {
            let mut lines = vec![format!("Forgetting {}:", self.subject)];
            lines.extend(self.preview.rows.iter().cloned());
            lines.join("\n")
        })
    }
}

pub(crate) fn memory_forget_confirm(reach: &ForgetReach) -> Confirm {
    Confirm::YesNo(NoticeText::from(format!(
        "Forget {}? This cannot be undone.",
        reach.subject
    )))
}

/// Forgets what `scope` names in every instance's store, then reads the stores back to
/// report what went against `reach`, naming anything a store refused to let go. When
/// `reach` holds nothing it says so and writes nothing.
pub(crate) async fn memory_forget_core(
    cx: &CoreCx<'_>,
    scope: &ForgetScope,
    reach: &ForgetReach,
    _consent: Consent,
) -> Result<CoreOutcome> {
    if let Some(text) = reach.nothing_text(scope) {
        return Ok(CoreOutcome {
            text: text.into(),
            warnings: Vec::new(),
        });
    }
    memory_forget_apply(cx, scope, reach)
}

fn memory_forget_apply(
    cx: &CoreCx<'_>,
    scope: &ForgetScope,
    reach: &ForgetReach,
) -> Result<CoreOutcome> {
    let cache_dir = memory_cache_dir(cx.app);
    let config = &cx.app.config.mesh.envoy_memory;
    let all = matches!(scope, ForgetScope::All);
    let forgotten = match scope {
        ForgetScope::All => EnvoySessions::delete_all_everywhere(&cache_dir, config)?,
        ForgetScope::Identity(identity) => {
            EnvoySessions::delete_identity_everywhere(&cache_dir, config, identity)?
        }
        ForgetScope::Thread { identity, thread } => {
            EnvoySessions::delete_thread_everywhere(&cache_dir, config, identity, thread)?
        }
    };
    let after = EnvoySessions::remembered_everywhere(&cache_dir, config)?;
    let left = forget_preview(scope, &after.by_identity).count;
    let (left_orphans, left_unreadable) = if all {
        (after.orphans, after.unreadable_stores)
    } else {
        (0, 0)
    };
    let mut residue = Vec::new();
    if left > 0 {
        residue.push(conversations(left));
    }
    if left_orphans > 0 {
        residue.push(orphan_files(left_orphans));
    }
    if left_unreadable > 0 {
        residue.push(unreadable_stores(left_unreadable));
    }
    if !residue.is_empty() {
        let remedy = match scope {
            ForgetScope::All => ".mesh envoy memory forget all".to_string(),
            ForgetScope::Identity(identity) => format!(".mesh envoy memory forget {identity}"),
            ForgetScope::Thread { identity, thread } => {
                format!(".mesh envoy memory forget {identity} {thread}")
            }
        };
        let forgot = if forgotten.removed > 0 {
            format!(
                "Forgot {}, but ",
                plural(forgotten.removed, "record", "records")
            )
        } else {
            String::new()
        };
        let mut lines = vec![format!(
            "{forgot}{} could not be forgotten; see the log for the store that refused, then run {remedy} again.",
            join_and(&residue)
        )];
        lines.extend(reach.note.clone());
        return Ok(CoreOutcome {
            text: lines.join("\n").into(),
            warnings: Vec::new(),
        });
    }
    let records = if forgotten.removed > reach.preview.count {
        format!(
            " ({} across your sessions' stores)",
            plural(forgotten.removed, "record", "records")
        )
    } else {
        String::new()
    };
    let mut lines = vec![format!("Forgot {}{records}.", reach.subject)];
    lines.extend(reach.note.clone());
    Ok(CoreOutcome {
        text: lines.join("\n").into(),
        warnings: Vec::new(),
    })
}

fn conversations(count: usize) -> String {
    plural(count, "remembered conversation", "remembered conversations")
}

fn orphan_files(count: usize) -> String {
    plural(
        count,
        "record file that no index names",
        "record files that no index names",
    )
}

fn unreadable_stores(count: usize) -> String {
    plural(
        count,
        "store whose index cannot be read",
        "stores whose index cannot be read",
    )
}

/// What `scope` names of `remembered`: how many conversations go and the listing rows
/// shown before anything is asked. Rows name every identity in full so one can be pasted
/// back into `.mesh envoy memory forget <identity>`; a single thread needs no rows.
struct ForgetPreview {
    count: usize,
    rows: Vec<String>,
}

fn forget_preview(
    scope: &ForgetScope,
    remembered: &BTreeMap<String, Vec<String>>,
) -> ForgetPreview {
    match scope {
        ForgetScope::All => ForgetPreview {
            count: remembered.values().map(Vec::len).sum(),
            rows: remembered
                .iter()
                .map(|(identity, threads)| {
                    format!(
                        "  {identity}  {}",
                        plural(threads.len(), "conversation", "conversations")
                    )
                })
                .collect(),
        },
        ForgetScope::Identity(identity) => {
            let threads = remembered
                .get(identity)
                .map(Vec::as_slice)
                .unwrap_or_default();
            ForgetPreview {
                count: threads.len(),
                rows: threads.iter().map(|thread| format!("  {thread}")).collect(),
            }
        }
        ForgetScope::Thread { identity, thread } => ForgetPreview {
            count: usize::from(
                remembered
                    .get(identity)
                    .is_some_and(|threads| threads.contains(thread)),
            ),
            rows: Vec::new(),
        },
    }
}

/// What an identity or thread scope cannot reach: the stores whose index cannot be read
/// are left as they are; only `all` empties them unread.
fn unreadable_note(stores: usize) -> Option<String> {
    match stores {
        0 => None,
        1 => Some(
            "1 store whose index cannot be read is left as it is and may hold more; run .mesh envoy memory forget all to empty it."
                .to_string(),
        ),
        n => Some(format!(
            "{n} stores whose index cannot be read are left as they are and may hold more; run .mesh envoy memory forget all to empty them."
        )),
    }
}

/// `off` while `mesh.envoy_memory` is off, else how many conversations of how many
/// identities the store the node serves holds.
pub(crate) fn envoy_memory_text(runtime: &MeshRuntime) -> String {
    let Some(store) = runtime.envoy_memory() else {
        return "off".to_string();
    };
    match store.stats() {
        Ok((conversations, identities)) => format!(
            "{}, {}",
            plural(conversations, "conversation", "conversations"),
            plural(identities, "user", "users")
        ),
        Err(err) => format!("unreadable: {}", redact_hashes(&err.to_string())),
    }
}

#[cfg(test)]
mod core_fit_tests {
    use super::*;
    use crate::repl::mesh::test_support::fits_a_screen_job;

    #[test]
    fn the_envoy_cores_fit_a_screen_job() {
        fits_a_screen_job(|cx| Box::pin(async move { brief_core(&cx, Consent::Yes).await }));
        fits_a_screen_job(|cx| {
            Box::pin(async move { brief_note_core(&cx, Some("back at 3"), Consent::Yes).await })
        });
        fits_a_screen_job(|cx| {
            Box::pin(async move { brief_note_core(&cx, None, Consent::Yes).await })
        });
        fits_a_screen_job(|cx| {
            Box::pin(async move {
                let scope = ForgetScope::All;
                let reach = ForgetReach::read(&cx, &scope)?;
                memory_forget_core(&cx, &scope, &reach, Consent::Yes).await
            })
        });
    }
}

#[cfg(test)]
mod core_outcome_tests;
