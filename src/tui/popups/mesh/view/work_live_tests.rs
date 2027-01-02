#![cfg(unix)]

use super::*;
use crate::config::Config;
use crate::mesh::card::CardState;
use crate::mesh::test_support::{
    PeerSighting, TestNode, TestNodeHandle, TrustList, fake_hash, heard_by, loopback_relay,
};
use crate::mesh::work::fields::ProfileDescriptor;
use crate::mesh::work::grant::{BudgetOverrides, ProfileScope, Why, WorkGrant};
use crate::runs::actions::groups::ensure_group;
use crate::runs::engine::test_daemon::TestDaemon;
use crate::testing::{EnvVarGuard, TestConfigDirGuard};
use crate::tui::popups::mesh::fixtures;
use crate::utils::get_env_name;
use crate::worker::owner::CardListing;
use serial_test::serial;
use tokio::task::JoinHandle;

const WORKER_YAML: &str = "mesh:
  worker:
    enabled: true
    default_profile: review-pr
    profiles:
    - name: review-pr
      macro: [\"Review PR {{pr}}\"]
      params:
        pr: {type: uint, required: true}
";

/// Granted review-pr, at a session the trust list binds to them.
const MAKI: u8 = 0x41;
const MAKI_EPHEMERIS: u8 = 0x42;
/// A second session of Maki's, whose card lists no work capability.
const MAKI_REVIEW: u8 = 0x43;
/// Known, holding no grant.
const BEA: u8 = 0x51;
const BEA_LAPTOP: u8 = 0x52;
/// Known and granted review-pr, with no session the trust list trusts.
const JO: u8 = 0x61;
const JO_BUILD_BOT: u8 = 0x62;

/// A node that has heard Maki, Bea and Jo, granted work to Maki and Jo, and kept a
/// card from each of Maki's sessions.
struct Working {
    node: TestNodeHandle,
    app: Arc<AppState>,
    relay: JoinHandle<()>,
}

fn sighting(identity: u8, destination: u8) -> PeerSighting {
    PeerSighting {
        destination_hash: fake_hash(destination),
        identity_hash: fake_hash(identity),
        name_hash: String::new(),
        public_key: None,
        display_name: None,
        protocol_version: 1,
    }
}

fn grant(concurrency: Option<u32>) -> WorkGrant {
    WorkGrant::new(
        ProfileScope::Named(vec!["review-pr".to_string()]),
        BudgetOverrides {
            concurrency,
            ..BudgetOverrides::default()
        },
        None,
        None,
        SystemTime::now(),
    )
}

fn offer() -> WorkOffer {
    WorkOffer {
        profiles: vec![ProfileDescriptor {
            name: "review-pr".to_string(),
            default: true,
            params: None,
        }],
    }
}

fn card(caps: &[&str]) -> StatusCard {
    StatusCard {
        display_name: None,
        session: None,
        person_name: None,
        objective: None,
        state: CardState {
            code: STATE_IDLE,
            since_secs: None,
        },
        repo: None,
        todo: None,
        about: None,
        caps: caps.iter().map(|cap| cap.to_string()).collect(),
        work: Some(offer()),
        snapshot_age_secs: None,
        served_at_secs: 0,
    }
}

impl Working {
    async fn start(tag: &str) -> Self {
        let (addr, relay, _) = loopback_relay().await;
        let trusted = TrustList::default()
            .destination(&fake_hash(MAKI_EPHEMERIS), &fake_hash(MAKI))
            .identity(&fake_hash(BEA), false)
            .identity(&fake_hash(JO), false);
        let node = TestNode::new(tag)
            .rnsd_port(addr.port())
            .prepare(move |paths| trusted.write(&paths.config_dir))
            .start()
            .await;
        let worker = Config::load_from_str(WORKER_YAML).unwrap().mesh.worker;
        let app = AppState::test_with(|config| config.mesh.worker = worker);
        app.mesh.install(node.runtime.clone()).unwrap();
        for (identity, destination) in [
            (MAKI, MAKI_EPHEMERIS),
            (MAKI, MAKI_REVIEW),
            (BEA, BEA_LAPTOP),
            (JO, JO_BUILD_BOT),
        ] {
            heard_by(&node, &sighting(identity, destination));
        }
        let trust = node.runtime.trust();
        trust
            .set_work_grant(&fake_hash(MAKI), grant(Some(2)))
            .unwrap();
        trust.set_work_grant(&fake_hash(JO), grant(None)).unwrap();
        let cards = node.runtime.card_memory();
        cards.remember_card(&fake_hash(MAKI_EPHEMERIS), card(&["message", "work"]));
        cards.remember_card(&fake_hash(MAKI_REVIEW), card(&["message"]));
        Self { node, app, relay }
    }

    fn view(&self) -> MeshView {
        let runtime = &self.node.runtime;
        let rows = listing(runtime, runtime.listed_peers(), &HashMap::new());
        on_view(
            &self.app.mesh,
            runtime,
            &self.app.config,
            rows,
            SystemTime::now(),
        )
        .unwrap()
    }

    async fn stop(self) {
        assert!(self.app.mesh.stop().await.unwrap());
        self.relay.abort();
    }
}

fn person(view: &MeshView, identity: u8) -> &Person {
    let id = UserId::new(&fake_hash(identity));
    view.people.iter().find(|person| person.id == id).unwrap()
}

fn group(identity: u8) -> String {
    requester_group(&parse_hash(&fake_hash(identity)).unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_reads_each_persons_work_grant_and_run_group() {
    let mesh = Working::start("view-work-grants").await;

    let view = mesh.view();

    let grants: Vec<_> = (view.work.grants.iter())
        .map(|row| (row.identity.clone(), row.inert))
        .collect();
    assert_eq!(
        grants,
        [
            (fake_hash(MAKI), None),
            (fake_hash(JO), Some(Why::DestinationNotTrusted)),
        ]
    );
    let maki = view.work(person(&view, MAKI)).unwrap();
    assert_eq!(maki.facts.line, "work: granted (review-pr)");
    let stored = mesh.node.runtime.trust().work_grant(&fake_hash(MAKI));
    assert!(stored.is_some());
    assert_eq!(maki.facts.grant, stored);
    assert_eq!(
        (maki.group.as_str(), maki.live),
        (group(MAKI).as_str(), LiveLimit::Unknown)
    );
    let bea = view.work(person(&view, BEA)).unwrap();
    assert_eq!(
        (bea.facts.line.as_str(), &bea.facts.grant),
        ("work: none", &None)
    );
    assert_eq!(bea.group, group(BEA));
    let jo = view.work(person(&view, JO)).unwrap();
    assert_eq!(jo.facts.inert, Some(Why::DestinationNotTrusted));
    let you = UserId::new(mesh.node.runtime.fingerprint());
    assert!(!view.work.people.contains_key(&you));
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_reads_the_worker_and_its_profiles_from_the_config() {
    let mesh = Working::start("view-work-worker").await;

    let view = mesh.view();

    assert_eq!(
        view.work.worker,
        Worker {
            enabled: true,
            default_profile: Some("review-pr".to_string()),
        }
    );
    let profiles: Vec<_> = (view.work.profiles.as_ref().unwrap().iter())
        .map(|row| (row.name.as_str(), row.default, row.card))
        .collect();
    assert_eq!(profiles, [("review-pr", true, CardListing::WithParams)]);
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_card_offers_work_only_when_it_lists_the_capability() {
    let mesh = Working::start("view-work-cards").await;

    let view = mesh.view();

    let card = |destination: u8| {
        let (_, session) = view
            .session(&SessionId::new(&fake_hash(destination)))
            .unwrap();
        session.card.as_ref().unwrap().work.clone()
    };
    assert_eq!(card(MAKI_EPHEMERIS), Some(offer()));
    assert_eq!(card(MAKI_REVIEW), None);
    mesh.stop().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_grant_holders_offered_profile_name_keeps_its_bidi_and_zero_width_chars() {
    let mesh = Working::start("view-work-raw-name").await;
    let raw = "review\u{202e}pr\u{200b}";
    let mut hidden = card(&["work"]);
    hidden.work.as_mut().unwrap().profiles[0].name = raw.to_string();
    let cards = mesh.node.runtime.card_memory();
    cards.remember_card(&fake_hash(MAKI_EPHEMERIS), hidden);

    let view = mesh.view();

    let (_, session) = view
        .session(&SessionId::new(&fake_hash(MAKI_EPHEMERIS)))
        .unwrap();
    let offer = session.card.as_ref().unwrap().work.as_ref().unwrap();
    assert_eq!(offer.profiles[0].name, raw);
    mesh.stop().await;
}

/// The fixture's grants and cards, stored in a live node, read back as `work_view()`
/// shows them; hashes, group names and `granted_at` depend on the identity and are
/// left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_load_of_the_fixture_scenario_matches_the_work_fixture() {
    let mesh = Working::start("view-work-fixture").await;
    let trust = mesh.node.runtime.trust();
    trust
        .set_work_grant(&fake_hash(MAKI), fixtures::maki_work_grant())
        .unwrap();
    trust
        .set_work_grant(&fake_hash(JO), fixtures::jo_work_grant())
        .unwrap();
    let offering = |caps: &[&str]| StatusCard {
        work: Some(fixtures::work_offer()),
        ..card(caps)
    };
    let cards = mesh.node.runtime.card_memory();
    cards.remember_card(&fake_hash(MAKI_EPHEMERIS), offering(&["message", WORK_CAP]));
    cards.remember_card(&fake_hash(MAKI_REVIEW), offering(&["message"]));

    let view = mesh.view();

    let fixture = fixtures::work_view();
    for (name, identity) in [("Maki", MAKI), ("Bea", BEA), ("Jo", JO)] {
        let live = &view.work(person(&view, identity)).unwrap().facts;
        let want = &fixture.work.people[&fixtures::user_id(name)].facts;
        assert_eq!((&live.line, live.inert), (&want.line, want.inert), "{name}");
        let scope = |facts: &WorkFacts| {
            (facts.grant.as_ref()).map(|grant| (grant.profiles.clone(), grant.overrides.clone()))
        };
        assert_eq!(scope(live), scope(want), "{name}");
    }
    let work = |view: &MeshView, session: SessionId| {
        let (_, row) = view.session(&session).unwrap();
        row.card.as_ref().unwrap().work.clone()
    };
    assert_eq!(
        work(&view, SessionId::new(&fake_hash(MAKI_EPHEMERIS))),
        work(&fixture, fixtures::session_id("ephemeris"))
    );
    assert_eq!(
        work(&view, SessionId::new(&fake_hash(MAKI_REVIEW))),
        work(&fixture, fixtures::session_id("review"))
    );
    mesh.stop().await;
}

/// Bea has a run group too, so a limit read for anyone but a grant holder would show.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[serial]
async fn load_reads_the_run_limit_of_grant_holders_only() {
    let _config = TestConfigDirGuard::new("view-work-live-limit");
    let mesh = Working::start("view-work-live-limit").await;
    let daemon = TestDaemon::start().await;
    // With no `daemon.json` a connecting client would replace the daemon as outdated.
    let info =
        serde_json::json!({ "pid": std::process::id(), "version": env!("CARGO_PKG_VERSION") });
    std::fs::write(daemon.paths().daemon_info(), info.to_string()).unwrap();
    let _cache = EnvVarGuard::set(
        get_env_name("cache_dir"),
        daemon.paths().dir().parent().unwrap(),
    );
    for (identity, limit) in [(MAKI, 3), (BEA, 5)] {
        ensure_group(daemon.paths(), &group(identity), limit)
            .await
            .unwrap();
    }

    let view = load(&mesh.app).await.unwrap();

    let live = |identity| view.work(person(&view, identity)).unwrap().live;
    assert_eq!(live(MAKI), LiveLimit::Number(3));
    assert_eq!(live(BEA), LiveLimit::Unknown);
    assert_eq!(live(JO), LiveLimit::Unknown);
    mesh.stop().await;
}
