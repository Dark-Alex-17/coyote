use super::*;

/// The session picture a slot serves to peers: the snapshot, the live values overlaid on
/// it, the brief derived from them, and the progress-point deferral that feeds the
/// snapshot inside a long turn.
///
/// The snapshot, objective override, digest, session note, user brief and brief live in
/// lock-free slots: the REPL holds the session context write-locked for a whole turn, so
/// anything that serves peers must be readable without it.
///
/// `snapshot()` is the picture taken at the last turn boundary, or at the last progress
/// point inside a long turn. `objective_override()`,
/// `digest()`, `session_note()` and `user_brief()` are live and may be newer than it.
/// Consumers overlay `objective_override()` on `snapshot().objective` when it is `Some`.
/// `brief()` is derived: `reassemble` rebuilds it from the snapshot, the digest and the
/// two notes whenever any of them changes. The live `brief()` is authoritative, including
/// `None`: a cleared brief must not fall back to `snapshot().brief`, which is the value
/// at capture, kept so a snapshot is self-describing.
///
/// `digest_epoch` counts the clears made by `clear_digest_for_new_epoch`. A generation
/// records the epoch it started under and publishes through `publish_digest_at`, which
/// refuses once the epoch has moved on, so a digest of one session cannot land after the
/// switch to another. Both run under `reassembly`, so the check and the store are one step.
///
/// `pending_progress` is the latest snapshot a progress point captured too soon after
/// the last one. While it is set, `trailing_armed` marks the one timer task that will
/// publish it once the interval has passed. Every `publish` clears it under the same
/// lock, so a turn boundary is never overwritten by an older progress snapshot.
///
/// The card inputs the rebuild needs beyond these values, and the hooks a brief change
/// fires, belong to the owning slot and are passed in by it.
#[derive(Default)]
pub(super) struct BriefBoard {
    snapshot: ArcSwapOption<MeshSnapshot>,
    objective_override: ArcSwapOption<String>,
    digest: ArcSwapOption<Digest>,
    digest_epoch: AtomicU64,
    session_note: ArcSwapOption<String>,
    user_brief: ArcSwapOption<String>,
    brief: ArcSwapOption<Brief>,
    reassembly: parking_lot::Mutex<()>,
    last_progress_capture: parking_lot::Mutex<Option<tokio::time::Instant>>,
    pending_progress: parking_lot::Mutex<Option<MeshSnapshot>>,
    trailing_armed: AtomicBool,
}

impl BriefBoard {
    pub(super) fn publish(&self, snapshot: MeshSnapshot, card: &dyn CardSource) {
        {
            let mut pending = self.pending_progress.lock();
            *pending = None;
            self.snapshot.store(Some(Arc::new(snapshot)));
        }
        self.reassemble(card);
    }

    pub(super) fn snapshot(&self) -> Option<Arc<MeshSnapshot>> {
        self.snapshot.load_full()
    }

    /// Claims the next progress-point capture: `true`, and `now` recorded, when none was
    /// made in the `MESH_PROGRESS_MIN_INTERVAL` before `now`. A claim already being
    /// decided elsewhere counts as too soon, so this never waits.
    pub(super) fn progress_capture_due_at(&self, now: tokio::time::Instant) -> bool {
        let Some(mut last) = self.last_progress_capture.try_lock() else {
            return false;
        };
        if last.is_some_and(|prev| now.saturating_duration_since(prev) < MESH_PROGRESS_MIN_INTERVAL)
        {
            return false;
        }
        *last = Some(now);
        true
    }

    /// Keeps `snapshot` for the timer task to publish. `true` means no timer was armed
    /// and this call armed one: the caller must start it, running
    /// `publish_deferred_progress`, or call `disarm_progress_timer` if it cannot.
    pub(super) fn defer_progress(&self, snapshot: MeshSnapshot) -> bool {
        *self.pending_progress.lock() = Some(snapshot);
        !self.trailing_armed.swap(true, Ordering::SeqCst)
    }

    pub(super) fn disarm_progress_timer(&self) {
        self.trailing_armed.store(false, Ordering::SeqCst);
    }

    /// The armed timer: waits out the interval since the last capture, which a capture
    /// made meanwhile pushes back, then publishes whatever is still pending. It has no
    /// context, so it never runs the digest hook.
    pub(super) async fn publish_deferred_progress(&self, card: &dyn CardSource) {
        loop {
            let due = self
                .last_progress_capture
                .lock()
                .map(|prev| prev + MESH_PROGRESS_MIN_INTERVAL);
            match due {
                Some(due) if due > tokio::time::Instant::now() => {
                    tokio::time::sleep_until(due).await
                }
                _ => break,
            }
        }
        // Disarmed before the take, so a deferral racing it either lands in this publish
        // or arms the next timer.
        self.trailing_armed.store(false, Ordering::SeqCst);
        {
            let mut pending = self.pending_progress.lock();
            let Some(snapshot) = pending.take() else {
                return;
            };
            *self.last_progress_capture.lock() = Some(tokio::time::Instant::now());
            self.snapshot.store(Some(Arc::new(snapshot)));
        }
        self.reassemble(card);
    }

    /// Moves the last progress-point capture `by` into the past, as if that much time
    /// had gone by, so a test can cross the interval without sleeping.
    #[cfg(test)]
    pub(super) fn rewind_progress_clock_for_tests(&self, by: Duration) {
        let mut last = self.last_progress_capture.lock();
        *last = last.and_then(|prev| prev.checked_sub(by));
    }

    #[cfg(test)]
    pub(super) fn pending_progress_for_tests(&self) -> Option<MeshSnapshot> {
        self.pending_progress.lock().clone()
    }

    pub(super) fn set_objective_override(&self, objective: Option<String>, card: &dyn CardSource) {
        self.objective_override.store(non_blank(objective));
        self.reassemble(card);
    }

    pub(super) fn objective_override(&self) -> Option<Arc<String>> {
        self.objective_override.load_full()
    }

    /// Stores or clears the digest unconditionally and rebuilds the brief. Production
    /// clears through `clear_digest_for_new_epoch` and stores through `publish_digest_at`,
    /// so a generation that outlived its session is refused; tests seed a digest directly.
    #[cfg(test)]
    pub(super) fn publish_digest(&self, digest: Option<Digest>, card: &dyn CardSource) {
        let rebuilding = self.reassembly.lock();
        self.digest.store(digest.map(Arc::new));
        self.reassemble_locked(&rebuilding, card);
    }

    pub(super) fn digest(&self) -> Option<Arc<Digest>> {
        self.digest.load_full()
    }

    pub(super) fn digest_epoch(&self) -> u64 {
        self.digest_epoch.load(Ordering::Acquire)
    }

    /// Clears the digest and opens a new epoch in one step, returning it. A generation
    /// started under the previous epoch is refused by `publish_digest_at` from here on,
    /// even if it finishes after this call.
    pub(super) fn clear_digest_for_new_epoch(&self, card: &dyn CardSource) -> u64 {
        let rebuilding = self.reassembly.lock();
        let epoch = self.digest_epoch.fetch_add(1, Ordering::AcqRel) + 1;
        self.digest.store(None);
        self.reassemble_locked(&rebuilding, card);
        epoch
    }

    /// Stores `digest` and rebuilds the brief only while `epoch` is still the current one;
    /// `false` means the session changed while the digest was being generated and it was
    /// dropped.
    pub(super) fn publish_digest_at(
        &self,
        epoch: u64,
        digest: Digest,
        card: &dyn CardSource,
        hooks: &MeshHooks,
    ) -> bool {
        let rebuilding = self.reassembly.lock();
        if self.digest_epoch.load(Ordering::Acquire) != epoch {
            return false;
        }
        self.digest.store(Some(Arc::new(digest)));
        if self.reassemble_locked(&rebuilding, card) {
            self.fire_brief_updated(hooks, BriefUpdateSource::Digest);
        }
        true
    }

    pub(super) fn set_user_brief(
        &self,
        text: Option<String>,
        card: &dyn CardSource,
        hooks: &MeshHooks,
    ) {
        let rebuilding = self.reassembly.lock();
        self.user_brief.store(non_blank(text));
        if self.reassemble_locked(&rebuilding, card) {
            self.fire_brief_updated(hooks, BriefUpdateSource::User);
        }
    }

    pub(super) fn user_brief(&self) -> Option<Arc<String>> {
        self.user_brief.load_full()
    }

    /// Stores or clears the note the session's model writes for its envoy, beside the
    /// user's own note, which it never touches. True when the stored note changed.
    pub(super) fn set_session_note(
        &self,
        text: Option<String>,
        card: &dyn CardSource,
        hooks: &MeshHooks,
    ) -> bool {
        let rebuilding = self.reassembly.lock();
        let note = non_blank(text);
        let previous = self.session_note.swap(note.clone());
        if self.reassemble_locked(&rebuilding, card) {
            self.fire_brief_updated(hooks, BriefUpdateSource::Session);
        }
        previous != note
    }

    pub(super) fn session_note(&self) -> Option<Arc<String>> {
        self.session_note.load_full()
    }

    pub(super) fn brief(&self) -> Option<Arc<Brief>> {
        self.brief.load_full()
    }

    /// Rebuilds the served brief from the current snapshot, digest and notes, its card
    /// carrying the session and person names `/status` serves. The
    /// snapshot's `brief.mode` decides what goes in; with no snapshot yet there is no mode
    /// to honour, so nothing is served. Rebuilds are serialised: the digest task and the
    /// turn boundary may both store and rebuild at once, and without the lock the later
    /// store could be overwritten by a rebuild that read before it.
    pub(super) fn reassemble(&self, card: &dyn CardSource) {
        let rebuilding = self.reassembly.lock();
        self.reassemble_locked(&rebuilding, card);
    }

    /// The rebuild itself; the guard proves the caller holds `reassembly`, which is not
    /// reentrant. `true` when the served brief changed.
    fn reassemble_locked(
        &self,
        _rebuilding: &parking_lot::MutexGuard<'_, ()>,
        card: &dyn CardSource,
    ) -> bool {
        let brief = self.snapshot().and_then(|snapshot| {
            let now = SystemTime::now();
            let objective_override = self.objective_override();
            let digest = self.digest();
            let digest_objective = digest_objective_for(&snapshot, digest.as_deref());
            let display_name = card.display_name();
            let about = card.about();
            let status_card = build_card(
                Some(&snapshot),
                objective_override.as_deref().map(String::as_str),
                digest_objective.as_deref(),
                display_name.as_deref(),
                about.as_deref(),
                &card.caps(),
                now,
            )
            .with_configured_names(
                card.person_name().as_deref(),
                card.shared_session().as_deref(),
                true,
            )
            .with_session_label(card.session_label().as_deref());
            let session_note = self.session_note();
            let user_brief = self.user_brief();
            assemble_brief(
                snapshot.brief.mode,
                Some(&status_card),
                digest.as_deref(),
                session_note.as_deref().map(String::as_str),
                user_brief.as_deref().map(String::as_str),
                &snapshot.todo,
            )
        });
        let changed = self.brief.load().as_deref() != brief.as_ref();
        self.brief.store(brief.map(Arc::new));
        changed
    }

    /// `mesh.brief.updated` with the size of what is served now; never the text.
    fn fire_brief_updated(&self, hooks: &MeshHooks, source: BriefUpdateSource) {
        let chars = self.brief().map_or(0, |brief| brief.text.chars().count());
        hooks.fire(MeshEvent::BriefUpdated { source, chars });
    }
}
