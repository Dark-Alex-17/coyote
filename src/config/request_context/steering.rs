use super::RequestContext;
use crate::config::session::{Session, SessionSteering, SteeringSource};
use crate::config::{Input, RoleLike};
use crate::function::user_interaction::USER_FUNCTION_PREFIX;
use crate::function::withdraw_steer_notifications;
use crate::mesh::canonical_hash;
use crate::mesh::events::MeshEvent;
use crate::mesh::idle::IdleNotify;
use crate::mesh::notify::{NoticeText, Source};
use crate::mesh::pending::{SteerMark, StepOutcome};
use crate::mesh::request::short;
use crate::mesh::steering::handoff::HandOff;
use crate::mesh::steering::{NotedStep, SteerHandle, SteerNotice, SteerRef, answer, review};
use crate::prompt::human_present;
use anyhow::{Result, bail};
use log::warn;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;
use std::time::SystemTime;

/// The canonical hashes among `excluded`, and the entries that are not hashes.
fn canonical_exclusions(excluded: &BTreeSet<String>) -> (BTreeSet<String>, Vec<&str>) {
    let mut rejected = Vec::new();
    let hashes = excluded
        .iter()
        .filter_map(|entry| {
            let hash = canonical_hash(entry);
            if hash.is_none() {
                rejected.push(entry.as_str());
            }
            hash
        })
        .collect();
    (hashes, rejected)
}

/// Whether a request whose turn has an open steer (`steer_open`) withholds the
/// `user__*` tools: with no human to ask, the model settles the steer itself or leaves
/// it filed. The declaration and the dispatch gate both read this.
pub(crate) fn withholds_user_tools(steer_open: bool) -> bool {
    steer_open && !human_present()
}

impl RequestContext {
    /// Whether this session lets peers steer it. Only a session's own `false` turns it
    /// off; the node opt-in `mesh.steering.enabled` is checked separately.
    pub fn steering_switch(&self) -> bool {
        self.session
            .as_ref()
            .and_then(Session::steering)
            .and_then(|steering| steering.switch)
            .unwrap_or(true)
    }

    pub fn autonomous_turns(&self) -> (bool, SteeringSource) {
        match self
            .session
            .as_ref()
            .and_then(Session::steering)
            .and_then(|steering| steering.autonomous)
        {
            Some(autonomous) => (autonomous, SteeringSource::Session),
            None => (
                self.app.config.mesh.steering.autonomous_turns,
                SteeringSource::Config,
            ),
        }
    }

    /// The destination hashes of the sending sessions excluded from steering this one,
    /// canonical only, so they compare the way the trust store's exclusions do; a
    /// hand-edited entry that is not a hash is left out and logged once per session.
    pub fn session_exclusions(&self) -> BTreeSet<String> {
        let Some(session) = self.session.as_ref() else {
            return BTreeSet::new();
        };
        let Some(steering) = session.steering() else {
            return BTreeSet::new();
        };
        let (hashes, rejected) = canonical_exclusions(&steering.excluded);
        if !rejected.is_empty() && session.first_exclusion_warning() {
            warn!(
                "Ignoring the steering exclusions {rejected:?}: they are not 32-hex destination hashes."
            );
        }
        hashes
    }

    /// The one writer of the session's steering settings. Exclusions are stored as
    /// canonical hashes, and settings left all unset remove the session's `steering`
    /// key. `Ok(false)` when there is no session; an error, with the session untouched,
    /// when `f` leaves an exclusion that is not a hash.
    pub fn update_session_steering(
        &mut self,
        f: impl FnOnce(&mut SessionSteering),
    ) -> Result<bool> {
        let Some(session) = self.session.as_mut() else {
            return Ok(false);
        };
        let mut steering = session.steering().cloned().unwrap_or_default();
        f(&mut steering);
        let (hashes, rejected) = canonical_exclusions(&steering.excluded);
        if let Some(entry) = rejected.first() {
            bail!(
                "The steering exclusion {entry:?} is not a 32-hex destination hash; nothing was changed."
            );
        }
        steering.excluded = hashes;
        session.set_steering((steering != SessionSteering::default()).then_some(steering));
        Ok(true)
    }

    /// Records that `handle` was put before the model, saves its steer delivered so no
    /// route hands it over again after a restart, and tells the owner. True, and the
    /// owner told, once per context, unless the steer was already saved delivered, so
    /// however many contexts sharing the mesh hand it over, the delivery is reported
    /// once. A steer settled before this runs, as one the model answers in the turn it
    /// was handed in, cannot be saved delivered and is still reported.
    pub(crate) fn mark_steer_handed(&self, handle: &SteerHandle, notice: SteerNotice) -> bool {
        let step = match self.steering_session_id() {
            Some(session) => NotedStep::DeliveredTo(session),
            None => NotedStep::Delivered,
        };
        if !self.steers_handed.lock().insert(handle.clone())
            || self.app.mesh.note_steer(handle, step) == StepOutcome::Refused
        {
            return false;
        }
        self.app.mesh.push_idle(IdleNotify::from_peer(
            Source::Message,
            short(handle.identity()).to_string(),
            NoticeText::default()
                .peer(notice.peer())
                .frame(" steered this session: ")
                .peer(notice.title()),
        ));
        true
    }

    /// The id that names this context's session across a resume, which a steer's saved
    /// delivery records; `None` without a saved session.
    fn steering_session_id(&self) -> Option<&str> {
        self.session.as_ref().and_then(Session::mesh_instance_id)
    }

    /// A graph node's model or a branch is not the session's model, and a branch would
    /// mark a steer handed only in its own copy, so steers wait for the root.
    /// Callers that settle the steer epoch check it first, so a withheld look never
    /// hides the epoch's move from the root's next wait.
    pub(crate) fn steers_withheld(&self) -> bool {
        self.in_graph_llm_node || self.forked_branch
    }

    /// The open steers this context's model may be shown, handed or not: none unless the
    /// session is steering-capable outside a graph node.
    fn deliverable_steers(&self, now: SystemTime) -> Vec<SteerRef> {
        if self.steers_withheld() || !self.steering_capable() {
            return Vec::new();
        }
        self.app.mesh.open_steers(now)
    }

    /// Whether the steer answer tool is declared to this context's model, and so whether
    /// a call to it may run.
    pub(crate) fn steer_answer_open(&self, now: SystemTime) -> bool {
        !self.deliverable_steers(now).is_empty()
    }

    /// Whether `handle` was shown to this context's model, which may still be shown
    /// steers: handed, or on the request the model is answering now. A steer rendered
    /// for the next request (still to carry) has not been shown. An open steer saved
    /// delivered to this session counts too, and so does a closed one whose review entry
    /// names this session, so a resumed session can still answer, or hear who closed, a
    /// steer handed before a restart. Only such a steer may be answered, and dispatch
    /// admits an answer to it after it closes, so the model is told who closed it
    /// rather than that the tool does not exist.
    pub(crate) fn steer_shown_here(&self, handle: &SteerHandle) -> bool {
        if self.steers_withheld() || !self.steering_capable() {
            return false;
        }
        if self.steers_handed.lock().contains(handle) {
            return true;
        }
        let on_this_request = {
            let attached = self.steers_attached.lock();
            attached.in_flight.contains(handle)
                && !attached
                    .to_carry
                    .iter()
                    .any(|(carried, _)| carried == handle)
        };
        on_this_request || self.saved_delivered_here(handle)
    }

    /// Whether `handle` names a steer saved delivered to this session: on its open
    /// record's mark, or once closed, on its review entry.
    fn saved_delivered_here(&self, handle: &SteerHandle) -> bool {
        let Some(session) = self.steering_session_id() else {
            return false;
        };
        let open = self.app.mesh.open_steers(SystemTime::now());
        match open.iter().find(|open| open.handle == *handle) {
            Some(open) => open
                .record
                .steer
                .as_ref()
                .is_some_and(|mark| mark.delivered_to_session(session)),
            None => review::settled_delivered_to(&self.app.mesh, handle, session),
        }
    }

    /// `deliverable_steers` less the ones handed to the model, saved delivered, or in
    /// flight on a request: what every route that hands a steer over may still hand.
    /// A steer claimed for an autonomous turn stays out, since some session may have
    /// its opening in flight, until that opening is saved failed; the claim alone
    /// keeps it from beginning another autonomous turn.
    pub(crate) fn unhanded_steers(&self, now: SystemTime) -> Vec<SteerRef> {
        self.unhanded(self.deliverable_steers(now))
    }

    fn unhanded(&self, steers: Vec<SteerRef>) -> Vec<SteerRef> {
        let handed = self.steers_handed.lock().clone();
        let attached = self.steers_attached.lock();
        steers
            .into_iter()
            .filter(|steer| {
                !handed.contains(&steer.handle)
                    && !attached.in_flight.contains(&steer.handle)
                    && !steer
                        .record
                        .steer
                        .as_ref()
                        .is_some_and(SteerMark::taken_elsewhere)
            })
            .collect()
    }

    /// Renders every unhanded steer for a tool round's results and attaches each, to be
    /// carried onto the input that sends those results. A record that renders nothing
    /// stays unhanded.
    pub(crate) fn hand_over_steers(&self, now: SystemTime) -> Vec<HandOff> {
        if self.steers_withheld() {
            return Vec::new();
        }
        // Read before the list, so a steer filed in between moves the epoch past it.
        let epoch = self.app.mesh.steer_epoch();
        let (handoffs, steers) = self.render_steers(epoch, self.unhanded_steers(now));
        self.steers_attached.lock().to_carry.extend(steers);
        handoffs
    }

    /// Renders `steers`, puts each rendered one in flight, and settles the steer epoch at
    /// `epoch`, read before them.
    fn render_steers(
        &self,
        epoch: u64,
        steers: Vec<SteerRef>,
    ) -> (Vec<HandOff>, Vec<(SteerHandle, SteerNotice)>) {
        let mesh = self.app.mesh.as_ref();
        let (handoffs, rendered): (Vec<_>, Vec<_>) = steers
            .into_iter()
            .filter_map(|steer| {
                let handoff = HandOff::load(mesh, &steer.record)?;
                let notice = SteerNotice::of(mesh, &steer.record);
                Some((handoff, (steer.handle, notice)))
            })
            .unzip();
        self.steers_attached
            .lock()
            .in_flight
            .extend(rendered.iter().map(|(handle, _)| handle.clone()));
        self.steers_seen_epoch.store(epoch, Ordering::Relaxed);
        (handoffs, rendered)
    }

    /// Puts the steer an autonomous turn opens with in flight on `input`, for the
    /// driver to commit once the runner accepts a request built from it.
    pub(crate) fn attach_opening(
        &self,
        input: &mut Input,
        handle: SteerHandle,
        notice: SteerNotice,
    ) {
        let mut attached = self.steers_attached.lock();
        attached.in_flight.insert(handle.clone());
        attached.openings.insert(handle.clone());
        input.attach_steers([(handle, notice)]);
    }

    /// Moves the steers the last tool round rendered onto `input`, the one that sends
    /// that round's results.
    pub(crate) fn carry_steer_handoffs(&self, input: &mut Input) {
        input.attach_steers(std::mem::take(&mut self.steers_attached.lock().to_carry));
    }

    /// Marks handed every steer `input` carries, now that the runner has accepted a
    /// request built from it. The one place a steer is marked handed.
    pub(crate) fn commit_steer_handoffs(&self, input: &Input) {
        for (handle, notice) in input.pending_steers() {
            // Handed before it leaves the in-flight set, so no look at the unhanded
            // steers falls between the two and offers it again.
            if self.mark_steer_handed(handle, notice.clone()) {
                self.app.mesh.hooks().fire(MeshEvent::SteerHanded {
                    identity: handle.identity().to_string(),
                    destination: handle.destination().to_string(),
                    id: handle.correlation_id().to_string(),
                });
            }
            let mut attached = self.steers_attached.lock();
            attached.in_flight.remove(handle);
            attached.openings.remove(handle);
        }
    }

    /// Lets go of every steer still in flight when the turn ends, so the next request
    /// offers it again; an autonomous opening among them is saved failed.
    pub(crate) fn release_steer_handoffs(&self) {
        let in_flight = {
            let mut attached = self.steers_attached.lock();
            attached.to_carry.clear();
            std::mem::take(&mut attached.in_flight)
        };
        self.fail_openings(&in_flight);
    }

    /// Saves failed each autonomous opening among `handles`, once per opening.
    fn fail_openings<'a>(&self, handles: impl IntoIterator<Item = &'a SteerHandle>) {
        let failed: Vec<SteerHandle> = {
            let mut attached = self.steers_attached.lock();
            handles
                .into_iter()
                .filter(|handle| attached.openings.remove(*handle))
                .cloned()
                .collect()
        };
        for handle in &failed {
            self.app.mesh.note_steer(handle, NotedStep::OpeningFailed);
        }
    }

    /// Strips from `input`, about to be stored though its last request never reached
    /// the model, the steers no accepted request carried, since the turn's end offers
    /// them again: the unhanded ones in its handoff and, while the steers the last tool
    /// round rendered are unhanded, that round's steer entries. A request that made
    /// tool calls was accepted, so any unhanded steer on an input with tool calls is
    /// one the last round rendered. An unhanded autonomous opening is saved failed.
    pub(crate) fn withhold_unhanded_steers(&self, input: &mut Input) {
        let handed = self.steers_handed.lock().clone();
        self.fail_openings(
            input
                .pending_steers()
                .iter()
                .map(|(handle, _)| handle)
                .filter(|handle| !handed.contains(*handle)),
        );
        input.retain_steer_handoff(|handle| handed.contains(handle));
        let round_unhanded = input
            .pending_steers()
            .iter()
            .any(|(handle, _)| !handed.contains(handle));
        let accepts_user_after_tool = input.role().model().accepts_user_after_tool();
        if round_unhanded
            && let Some(last) = input
                .tool_calls_mut()
                .and_then(|calls| calls.tool_results.last_mut())
        {
            withdraw_steer_notifications(last, accepts_user_after_tool);
        }
    }

    /// Declares the steer answer tool on `input` while an eligible steer is open, handed
    /// or not, and withdraws it otherwise. At the start of a turn the unhanded steers
    /// not already on `input` go in its handoff; later rounds get theirs in the tool
    /// results. With no human to ask, an open steer also withdraws the `user__*` tools.
    pub(crate) fn apply_steering(&self, input: &mut Input) {
        let now = SystemTime::now();
        let epoch = self.app.mesh.steer_epoch();
        let deliverable = self.deliverable_steers(now);
        let open = !deliverable.is_empty();
        input.set_declared(answer::declaration(), open);
        if withholds_user_tools(open) {
            input.withdraw_declared_with_prefix(USER_FUNCTION_PREFIX);
        }
        if !open || input.tool_calls().is_some() {
            return;
        }
        let candidates = self
            .unhanded(deliverable)
            .into_iter()
            .filter(|steer| {
                !input
                    .pending_steers()
                    .iter()
                    .any(|(handle, _)| *handle == steer.handle)
            })
            .collect();
        let (handoffs, steers) = self.render_steers(epoch, candidates);
        if handoffs.is_empty() {
            return;
        }
        let texts = handoffs.iter().map(HandOff::as_notification);
        input.add_steer_handoff(steers.iter().map(|(handle, _)| handle.clone()).zip(texts));
        input.attach_steers(steers);
    }
}

/// The routes that hand a steer to the model, on a steering-capable top-level context
/// over a live mesh node.
#[cfg(all(test, unix))]
mod steer_delivery_tests;

#[cfg(test)]
mod tests;
