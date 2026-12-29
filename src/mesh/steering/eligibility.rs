//! The one decision whether a peer may steer this session, and the read model of open steers.

use crate::mesh::node::MeshSlot;
use crate::mesh::pending::InboundRecord;
use crate::mesh::snapshot::SteeringView;
use crate::mesh::steering::SteerHandle;
use crate::mesh::trust::{Decision, LiveMesh, TrustStore, decode_name_hash, parse_hash};
use crate::mesh::{canonical_hash, redact_hashes};

use log::debug;
use std::sync::Arc;
use std::time::SystemTime;

/// Why a peer may not steer this session, in the order the rules are judged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rule {
    OptInOff,
    SwitchOff,
    /// For this session (the published snapshot) or for all of them (the trust file).
    Excluded,
    DestinationUntrusted,
    NoGrant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Eligibility {
    Eligible,
    NotEligible(Rule),
}

/// The inputs of the steering decision: the node opt-in, the session's published
/// steering view and the trust list. It never reads the session context, so loading
/// it never waits on a turn.
#[derive(Clone)]
pub(crate) struct Policy {
    opt_in: bool,
    steering: SteeringView,
    trust: Option<Arc<TrustStore>>,
}

impl Policy {
    /// A slot with no node reads as the opt-in off, and one with no snapshot published
    /// as the switch off and no capable model.
    pub(crate) fn load(slot: &MeshSlot) -> Self {
        let runtime = slot.get();
        Self {
            opt_in: runtime
                .as_ref()
                .is_some_and(|runtime| runtime.steering_enabled()),
            steering: slot
                .snapshot()
                .map(|snapshot| snapshot.steering.clone())
                .unwrap_or_default(),
            trust: runtime.map(|runtime| runtime.trust()),
        }
    }

    #[cfg(test)]
    pub(crate) fn from_parts(
        opt_in: bool,
        steering: SteeringView,
        trust: Option<Arc<TrustStore>>,
    ) -> Self {
        Self {
            opt_in,
            steering,
            trust,
        }
    }

    /// The first rule that refuses the sender at `identity` and `destination`, or
    /// `Eligible` when none does; a deny always wins over the grant. A trusted
    /// destination is required as well as the grant: untrusting one destination leaves
    /// its identity's grant on disk. A hash that is not 32 hex characters is trusted
    /// nowhere.
    pub(crate) fn eligibility(&self, identity: &str, destination: &str) -> Eligibility {
        match self.refusal(identity, destination) {
            Some(rule) => Eligibility::NotEligible(rule),
            None => Eligibility::Eligible,
        }
    }

    fn refusal(&self, identity: &str, destination: &str) -> Option<Rule> {
        if !self.opt_in {
            return Some(Rule::OptInOff);
        }
        if !self.steering.switch_on {
            return Some(Rule::SwitchOff);
        }
        let (Some(identity), Some(destination)) =
            (canonical_hash(identity), canonical_hash(destination))
        else {
            return Some(Rule::DestinationUntrusted);
        };
        let trust = self.trust.as_deref();
        if self.steering.session_exclusions.contains(&destination)
            || trust.is_some_and(|trust| trust.is_excluded(&identity, &destination))
        {
            return Some(Rule::Excluded);
        }
        let Some(trust) = trust
            .filter(|trust| trust.authorize(&identity, &destination).decision == Decision::Allow)
        else {
            return Some(Rule::DestinationUntrusted);
        };
        if trust.steering_grant(&identity).is_none() {
            return Some(Rule::NoGrant);
        }
        None
    }

    /// Eligible, and the session has a model that can take a steer.
    pub(crate) fn may_steer(&self, identity: &str, destination: &str) -> bool {
        self.steering.capable && self.eligibility(identity, destination) == Eligibility::Eligible
    }
}

/// One open steer, with the record it was read from, so its reader never goes back to
/// the store for it.
#[derive(Debug, Clone)]
pub(crate) struct SteerRef {
    pub handle: SteerHandle,
    pub record: InboundRecord,
}

impl MeshSlot {
    /// Whether `record`'s sender still proves its origin under the collision-aware verdict:
    /// the name hash the peer table, or else the knock cache, holds for its destination
    /// must, with its identity, be allowed and derive that destination. Eligibility only
    /// asks the trust list, which a rotated or colliding identity can still pass. Anything
    /// that cannot be proven holds the steer back until it can.
    pub(crate) fn steer_origin_holds(&self, record: &InboundRecord, now: SystemTime) -> bool {
        let Some(runtime) = self.get() else {
            return false;
        };
        let destination = canonical_hash(&record.peer_destination);
        let name_hash =
            destination
                .as_deref()
                .and_then(|destination| match runtime.peer_row(destination) {
                    Some(row) => Some(row.name_hash),
                    None => self.knock(destination, now).map(|knock| knock.name_hash),
                });
        let proof = name_hash
            .as_deref()
            .and_then(decode_name_hash)
            .zip(parse_hash(&record.peer_identity))
            .zip(destination.as_deref().and_then(parse_hash));
        let Some(((name_hash, identity), destination)) = proof else {
            debug!(
                "Holding back the steer from {}: its origin's name hash could not be resolved.",
                redact_hashes(&record.peer_destination)
            );
            return false;
        };
        let origin = runtime
            .trust()
            .authorize_origin_at(&identity, &name_hash, now);
        let holds = origin.verdict.decision == Decision::Allow && origin.destination == destination;
        if !holds {
            debug!(
                "Holding back the steer from {}: its origin is not proven ({:?}).",
                redact_hashes(&record.peer_destination),
                origin.verdict.rule
            );
        }
        holds
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::test_support::{TempDir, TrustList, t_epoch};
    use std::collections::BTreeSet;

    const GRANTED: &str = "11111111111111111111111111111111";
    const PLAIN: &str = "22222222222222222222222222222222";
    /// Trusted for `GRANTED`.
    const HOME: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    /// Trusted for `GRANTED`, and excluded for it in the trust file.
    const AWAY: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    /// Not on the trust list.
    const STRAY: &str = "cccccccccccccccccccccccccccccccc";
    /// Trusted for `PLAIN`, which holds no grant.
    const PLAIN_HOME: &str = "dddddddddddddddddddddddddddddddd";

    fn trust() -> (Arc<TrustStore>, TempDir) {
        let (trust, tmp) = TrustList::default()
            .destination(HOME, GRANTED)
            .destination(AWAY, GRANTED)
            .destination(PLAIN_HOME, PLAIN)
            .open("steering-eligibility");
        trust.grant_steering(GRANTED, None, t_epoch(1_000)).unwrap();
        assert!(trust.exclude_destination(GRANTED, AWAY).unwrap());
        (trust, tmp)
    }

    fn view(switch_on: bool, capable: bool, excluded: &[&str]) -> SteeringView {
        SteeringView {
            switch_on,
            capable,
            autonomous: false,
            session_exclusions: excluded.iter().map(|hash| hash.to_string()).collect(),
            ..SteeringView::default()
        }
    }

    /// Each row turns off what the rows above it check, so the rule reported is the
    /// first one that matches even when a later one would refuse too.
    #[test]
    fn each_rule_is_reported_in_order() {
        let (trust, _tmp) = trust();
        let on = |excluded: &[&str]| {
            Policy::from_parts(true, view(true, true, excluded), Some(trust.clone()))
        };
        let not = Eligibility::NotEligible;
        let rows = [
            (on(&[]), GRANTED, HOME, Eligibility::Eligible),
            (
                Policy::from_parts(false, view(false, false, &[HOME]), Some(trust.clone())),
                PLAIN,
                STRAY,
                not(Rule::OptInOff),
            ),
            (
                Policy::from_parts(true, view(false, true, &[HOME]), Some(trust.clone())),
                GRANTED,
                HOME,
                not(Rule::SwitchOff),
            ),
            (on(&[HOME]), GRANTED, HOME, not(Rule::Excluded)),
            (on(&[]), GRANTED, AWAY, not(Rule::Excluded)),
            (on(&[STRAY]), PLAIN, STRAY, not(Rule::Excluded)),
            (on(&[]), GRANTED, STRAY, not(Rule::DestinationUntrusted)),
            (on(&[]), PLAIN, STRAY, not(Rule::DestinationUntrusted)),
            (on(&[]), PLAIN, HOME, not(Rule::DestinationUntrusted)),
            (on(&[]), PLAIN, PLAIN_HOME, not(Rule::NoGrant)),
        ];
        for (index, (policy, identity, destination, expected)) in rows.into_iter().enumerate() {
            assert_eq!(
                policy.eligibility(identity, destination),
                expected,
                "row {index}: {identity} at {destination}"
            );
        }
    }

    #[test]
    fn hashes_are_matched_canonically_and_a_non_hash_is_trusted_nowhere() {
        let (trust, _tmp) = trust();
        let policy = Policy::from_parts(true, view(true, true, &[]), Some(trust.clone()));
        assert_eq!(
            policy.eligibility(&GRANTED.to_uppercase(), &HOME.to_uppercase()),
            Eligibility::Eligible
        );
        let excluding = Policy::from_parts(true, view(true, true, &[HOME]), Some(trust));
        assert_eq!(
            excluding.eligibility(GRANTED, &HOME.to_uppercase()),
            Eligibility::NotEligible(Rule::Excluded)
        );
        for (identity, destination) in [("nope", HOME), (GRANTED, ""), (GRANTED, &HOME[1..])] {
            assert_eq!(
                policy.eligibility(identity, destination),
                Eligibility::NotEligible(Rule::DestinationUntrusted),
                "{identity:?} at {destination:?}"
            );
        }
    }

    #[test]
    fn no_trust_list_trusts_no_destination() {
        let policy = Policy::from_parts(true, view(true, true, &[]), None);
        assert_eq!(
            policy.eligibility(GRANTED, HOME),
            Eligibility::NotEligible(Rule::DestinationUntrusted)
        );
        let excluding = Policy::from_parts(true, view(true, true, &[HOME]), None);
        assert_eq!(
            excluding.eligibility(GRANTED, HOME),
            Eligibility::NotEligible(Rule::Excluded)
        );
    }

    /// Untrusting one destination keeps the identity's grant, which must not carry the
    /// destination on its own.
    #[test]
    fn a_grant_does_not_make_an_untrusted_destination_eligible() {
        let (trust, _tmp) = TrustList::default()
            .identity(GRANTED, false)
            .open("steering-grant-untrusted");
        trust.grant_steering(GRANTED, None, t_epoch(1_000)).unwrap();
        assert!(trust.steering_grant(GRANTED).is_some());
        let policy = Policy::from_parts(true, view(true, true, &[]), Some(trust));
        assert_eq!(
            policy.eligibility(GRANTED, HOME),
            Eligibility::NotEligible(Rule::DestinationUntrusted)
        );
        assert!(!policy.may_steer(GRANTED, HOME));
    }

    #[test]
    fn may_steer_needs_a_capable_model_as_well() {
        let (trust, _tmp) = trust();
        let capable = Policy::from_parts(true, view(true, true, &[]), Some(trust.clone()));
        assert!(capable.may_steer(GRANTED, HOME));
        assert!(!capable.may_steer(PLAIN, PLAIN_HOME));
        let incapable = Policy::from_parts(true, view(true, false, &[]), Some(trust));
        assert_eq!(incapable.eligibility(GRANTED, HOME), Eligibility::Eligible);
        assert!(!incapable.may_steer(GRANTED, HOME));
    }

    #[test]
    fn a_slot_with_no_node_has_the_opt_in_off() {
        let slot = MeshSlot::default();
        assert_eq!(
            Policy::load(&slot).eligibility(GRANTED, HOME),
            Eligibility::NotEligible(Rule::OptInOff)
        );
        let mut snapshot = crate::mesh::test_support::snapshot_fixture();
        snapshot.steering = view(true, true, &[]);
        slot.publish(snapshot);
        let policy = Policy::load(&slot);
        assert_eq!(policy.steering.session_exclusions, BTreeSet::new());
        assert!(policy.steering.switch_on && policy.steering.capable);
        assert_eq!(
            policy.eligibility(GRANTED, HOME),
            Eligibility::NotEligible(Rule::OptInOff)
        );
    }
}
