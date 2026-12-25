use super::*;

pub(super) fn brief(ctx: &mut RequestContext, rest: Option<&str>) -> Result<()> {
    match classify_brief(rest) {
        BriefArg::Show => {
            let mode = ctx.app.config.mesh.brief;
            let text = match ctx.app.mesh.brief() {
                Some(brief) => format!(
                    "brief mode: {mode}\nsections: {}\n{}",
                    brief_sections(&brief, mode),
                    brief.render_for_human()
                ),
                None if mode == MeshBrief::Off => format!(
                    "brief mode: {mode}\n{BRIEF_OFF_BARE}"
                ),
                None => format!("brief mode: {mode}\n{BRIEF_NOT_YET}"),
            };
            out_text(&ctx.render_hints(&text));
        }
        BriefArg::Note(text) => {
            ctx.app.mesh.set_user_brief(Some(text.to_string()));
            // Under off the bare verb shows no sections, so the next command is the mode
            // that will carry the note, not `.mesh envoy brief`.
            let line = if ctx.app.config.mesh.brief != MeshBrief::Off {
                NOTE_SET_LINE
            } else {
                NOTE_HELD_LINE
            };
            out_text(&ctx.render_hints(line));
        }
        BriefArg::NoteClear => {
            ctx.app.mesh.set_user_brief(None);
            out_text(&ctx.render_hints(NOTE_CLEARED_LINE));
        }
        BriefArg::Mode(mode) => {
            ctx.set_mesh_brief_for_session(mode);
            out_text(&ctx.render_hints(brief_mode_line(mode)));
        }
        BriefArg::Retired(word) => bail!(
            "{}",
            ctx.render_hints(&format!(
                ".mesh envoy brief has no '{word}' argument. Set the note with `.mesh envoy brief note \"text\"` and remove it with `.mesh envoy brief note clear`."
            ))
        ),
        BriefArg::Help => MeshOutput.usage("envoy", "brief"),
    }
    Ok(())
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
    [card, &digest, note, todo].join(BRIEF_SECTION_SEPARATOR)
}

pub(crate) const BRIEF_CARD_LABEL: &str = "card";
pub(crate) const BRIEF_CARD_EMPTY_LABEL: &str = "card (empty)";
pub(crate) const BRIEF_DIGEST_AS_OF_LEAD: &str = "digest (as of ";
pub(crate) const BRIEF_DIGEST_AS_OF_TAIL: &str = ")";
pub(crate) const BRIEF_DIGEST_NONE_YET_LABEL: &str = "digest (none yet)";
pub(crate) const BRIEF_DIGEST_UNUSED_LEAD: &str = "digest (not used in ";
pub(crate) const BRIEF_DIGEST_UNUSED_TAIL: &str = " mode)";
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
    let cache_dir = ctx
        .app
        .mesh
        .get()
        .map(|runtime| runtime.cache_dir().to_path_buf())
        .unwrap_or_else(|| MeshPaths::from_env().cache_dir);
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
    let remembered = EnvoySessions::remembered_everywhere(&cache_dir, config)?;
    let preview = forget_preview(&args.scope, &remembered.by_identity);
    let all = matches!(args.scope, ForgetScope::All);
    let unreadable = remembered.unreadable_stores;
    let orphans = if all { remembered.orphans } else { 0 };
    let note = if all {
        None
    } else {
        unreadable_note(unreadable)
    };
    let nothing_in_reach = if all {
        remembered.is_empty()
    } else {
        preview.count == 0
    };
    if nothing_in_reach {
        let reach = if unreadable > 0 {
            " in the stores that can be read"
        } else {
            ""
        };
        let mut lines = vec![match &args.scope {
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
        lines.extend(note);
        out_text(&lines.join("\n"));
        return Ok(());
    }
    let conversations =
        |count| plural(count, "remembered conversation", "remembered conversations");
    let orphan_files = |count| {
        plural(
            count,
            "record file that no index names",
            "record files that no index names",
        )
    };
    let unreadable_stores = |count| {
        plural(
            count,
            "store whose index cannot be read",
            "stores whose index cannot be read",
        )
    };
    let subject = match &args.scope {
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
    if args.dry_run {
        let mut lines = vec![if preview.rows.is_empty() {
            format!("Would forget {subject}.")
        } else {
            format!("Would forget {subject}:")
        }];
        lines.extend(preview.rows);
        lines.extend(note);
        lines.push(DRY_RUN_NOTHING_CHANGED.to_string());
        out_text(&lines.join("\n"));
        return Ok(());
    }
    let shown = (!preview.rows.is_empty()).then(|| {
        let mut lines = vec![format!("Forgetting {subject}:")];
        lines.extend(preview.rows);
        out_text_shown(&lines.join("\n"))
    });
    let question = format!("Forget {subject}? This cannot be undone.");
    if !confirm_or_flag_showing(
        ctx.prompter.as_ref(),
        &question,
        shown.as_deref(),
        "--yes",
        args.yes,
    )? {
        out_text(NOTHING_CHANGED);
        return Ok(());
    }
    let forgotten = match &args.scope {
        ForgetScope::All => EnvoySessions::delete_all_everywhere(&cache_dir, config)?,
        ForgetScope::Identity(identity) => {
            EnvoySessions::delete_identity_everywhere(&cache_dir, config, identity)?
        }
        ForgetScope::Thread { identity, thread } => {
            EnvoySessions::delete_thread_everywhere(&cache_dir, config, identity, thread)?
        }
    };
    let after = EnvoySessions::remembered_everywhere(&cache_dir, config)?;
    let left = forget_preview(&args.scope, &after.by_identity).count;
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
        let remedy = match &args.scope {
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
        lines.extend(note);
        out_text(&lines.join("\n"));
        return Ok(());
    }
    let records = if forgotten.removed > preview.count {
        format!(
            " ({} across your sessions' stores)",
            plural(forgotten.removed, "record", "records")
        )
    } else {
        String::new()
    };
    let mut lines = vec![format!("Forgot {subject}{records}.")];
    lines.extend(note);
    out_text(&lines.join("\n"));
    Ok(())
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
