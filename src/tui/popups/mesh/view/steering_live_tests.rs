#![cfg(unix)]

use super::*;
use crate::config::SteeringSource;
use crate::mesh::pending::SteerStep;
use crate::mesh::rfc3339_utc;
use crate::mesh::steering::SteerHandle;
use crate::mesh::steering::review::{Disposition, STEER_REVIEW_RECORD_VERSION};
use crate::mesh::test_support::{
    Announced, PeerSighting, TestNodeHandle, announced, fake_hash, heard_by, snapshot_fixture,
    steer_record, steering_node,
};
use tokio::task::JoinHandle;

/// A second session of the sender's, kept out of steering by the trust list and by
/// this session's own setting both.
const KEPT_OUT_EVERYWHERE: u8 = 0x31;
/// A third session of the sender's, kept out by this session's own setting alone.
const KEPT_OUT_HERE: u8 = 0x32;

/// A node opted in to steering that has granted it to a sender it has heard, with a
/// steer from that sender handed to the model and one steer settled.
struct Steered {
    node: TestNodeHandle,
    slot: Arc<MeshSlot>,
    relay: JoinHandle<()>,
    sender: PeerSighting,
    config: AppConfig,
}

fn sighting(identity: &str, destination: &str) -> PeerSighting {
    PeerSighting {
        destination_hash: destination.to_string(),
        identity_hash: identity.to_string(),
        name_hash: String::new(),
        public_key: None,
        display_name: None,
        protocol_version: 1,
    }
}

impl Steered {
    async fn start(tag: &str) -> Self {
        let Announced {
            destination_hash,
            identity_hash,
            name_hash,
        } = announced(tag);
        let sender = PeerSighting {
            name_hash,
            ..sighting(&identity_hash, &destination_hash)
        };
        let (node, slot, relay) = steering_node(tag, &sender).await;
        heard_by(&node, &sender);
        for other in [KEPT_OUT_EVERYWHERE, KEPT_OUT_HERE] {
            heard_by(&node, &sighting(&identity_hash, &fake_hash(other)));
        }
        let trust = node.runtime.trust();
        assert!(
            trust
                .exclude_destination(&identity_hash, &fake_hash(KEPT_OUT_EVERYWHERE))
                .unwrap()
        );
        let mut snapshot = snapshot_fixture();
        snapshot.steering = SteeringView {
            switch_on: true,
            capable: true,
            autonomous: true,
            autonomous_source: SteeringSource::Session,
            model_can_steer: true,
            model: "test:model".to_string(),
            session_exclusions: [KEPT_OUT_EVERYWHERE, KEPT_OUT_HERE].map(fake_hash).into(),
        };
        slot.publish(snapshot);

        let now = SystemTime::now();
        let inbound = slot.inbound_store().unwrap();
        inbound
            .upsert(steer_record(&sender, "s-open", now), now)
            .unwrap();
        assert!(
            inbound
                .advance_steer("s-open", SteerStep::Delivered)
                .unwrap()
        );

        let runtime = &node.runtime;
        let review = ReviewStore::new(runtime.cache_dir(), &runtime.current_instance_id());
        let settled = ReviewRecord {
            version: STEER_REVIEW_RECORD_VERSION,
            handle: SteerHandle::mint(&identity_hash, &destination_hash, "s-done").unwrap(),
            title: String::new(),
            question: "Pin the CI image?".to_string(),
            answered_by: AnsweredBy::Model,
            disposition: Disposition::Answered,
            answer: "Yes, pin it.".to_string(),
            answered_at: rfc3339_utc(now - Duration::from_secs(3600)),
            delivered_to: None,
        };
        review.record(settled, now).unwrap();

        let mut config = AppConfig::default();
        config.mesh.steering.enabled = true;
        config.mesh.steering.max_per_hour = 4;
        Self {
            node,
            slot,
            relay,
            sender,
            config,
        }
    }

    fn view(&self) -> MeshView {
        let peers = self.node.runtime.listed_peers();
        on_view(
            &self.slot,
            &self.node.runtime,
            &self.config,
            &peers,
            &HashMap::new(),
            SystemTime::now(),
        )
        .unwrap()
    }

    async fn stop(self) {
        assert!(self.slot.stop().await.unwrap());
        self.relay.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_reads_who_may_steer_and_at_what_bound() {
    let mesh = Steered::start("view-steer-grant").await;

    let view = mesh.view();

    let granted: Vec<&UserId> = view.steering.grants.keys().collect();
    assert_eq!(granted, [&UserId::new(&mesh.sender.identity_hash)]);
    let (person, _) = view
        .session(&SessionId::new(&mesh.sender.destination_hash))
        .unwrap();
    let grant = view.grant(person).unwrap();
    assert_eq!(grant.bound_text, "4 per hour (your default)");
    let recorded = mesh
        .node
        .runtime
        .trust()
        .steering_grant(&mesh.sender.identity_hash)
        .unwrap();
    assert_eq!(grant.granted_at, recorded.granted_at);
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_reads_where_each_session_is_kept_out() {
    let mesh = Steered::start("view-steer-kept-out").await;

    let view = mesh.view();

    let kept_out = |id: &str| view.session(&SessionId::new(id)).unwrap().1.kept_out;
    assert_eq!(kept_out(&mesh.sender.destination_hash), None);
    assert_eq!(
        kept_out(&fake_hash(KEPT_OUT_EVERYWHERE)),
        Some(KeptOut::EverySession)
    );
    assert_eq!(
        kept_out(&fake_hash(KEPT_OUT_HERE)),
        Some(KeptOut::ThisSession)
    );
    let own = view.me.this.as_ref().unwrap().id.as_str().to_string();
    assert_eq!(kept_out(&own), None);
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_reads_an_open_steer_and_how_far_it_got() {
    let mesh = Steered::start("view-steer-open").await;

    let view = mesh.view();

    let request = view
        .request(&RequestKey::Inbound(MessageId::new("s-open")))
        .unwrap();
    assert_eq!(request.steer, Some(SteerProgress::Handed));
    assert_eq!(view.steering.open, 1);
    assert_eq!(
        view.steering.open,
        mesh.slot.open_steers(SystemTime::now()).len()
    );
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_reads_the_published_steering_and_the_opt_in() {
    let mesh = Steered::start("view-steer-session").await;

    let view = mesh.view();

    assert!(view.steering.enabled);
    let session = &view.steering.session;
    assert!(session.switch_on && session.autonomous && session.model_can_steer);
    assert_eq!(session.autonomous_source, SteeringSource::Session);
    assert_eq!(session.model, "test:model");
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_reads_the_settled_steers() {
    let mesh = Steered::start("view-steer-settled").await;

    let view = mesh.view();

    assert_eq!(view.steering.settled_refusal, None);
    let [row] = view.steering.settled.as_slice() else {
        panic!("{:?}", view.steering.settled);
    };
    assert_eq!(row.from, SessionId::new(&mesh.sender.destination_hash));
    assert_eq!(row.user, UserId::new(&mesh.sender.identity_hash));
    assert_eq!(row.text, "Pin the CI image?");
    assert_eq!(row.answer, "Yes, pin it.");
    assert_eq!(row.answered_by, AnsweredBy::Model);
    assert_eq!(row.settled, "answered by your model");
    let age = SystemTime::now().duration_since(row.settled_at).unwrap();
    assert!(age >= Duration::from_secs(3599), "{age:?}");
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unreadable_review_store_lists_nothing_settled_and_keeps_the_rest() {
    let mesh = Steered::start("view-steer-unreadable").await;
    let runtime = &mesh.node.runtime;
    let path = ReviewStore::new(runtime.cache_dir(), &runtime.current_instance_id())
        .path()
        .to_path_buf();
    std::fs::write(&path, "not a record\n").unwrap();

    let view = mesh.view();

    assert!(view.steering.settled.is_empty());
    assert!(view.steering.settled_refusal.is_some());
    assert_eq!(view.steering.grants.len(), 1);
    assert_eq!(view.steering.open, 1);
    mesh.stop().await;
}
