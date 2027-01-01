//! Answering peers' `/artifact` requests.
#![cfg_attr(
    not(test),
    allow(dead_code, reason = "the request dispatch to this lands later")
)]

use crate::artifacts::{ArtifactId, OwnMeta};
use crate::mesh::artifact_grants::ArtifactGrants;
use crate::mesh::redact_hashes;
use crate::mesh::shares::PeerRef;

use std::time::SystemTime;

/// Why a peer may read an artifact: every trusted peer reads a published one while
/// `mesh.artifacts.share` is on, and a lend lets one peer read it either way.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ArtifactVia {
    Published,
    Lent,
}

/// Whether `peer` may read the artifact `id`, whose owner's record is `meta` (`None` when
/// this node holds no such artifact). Every refusal is the same `None`, so a peer cannot
/// tell an artifact it may not read from one that does not exist, and a lend store that
/// cannot be read refuses.
pub(crate) fn access(
    meta: Option<&OwnMeta>,
    share_on: bool,
    grants: &ArtifactGrants,
    id: &ArtifactId,
    peer: &PeerRef<'_>,
    now: SystemTime,
) -> Option<ArtifactVia> {
    let meta = meta?;
    if share_on && meta.published {
        return Some(ArtifactVia::Published);
    }
    match grants.allows(id, peer, now) {
        Ok(true) => Some(ArtifactVia::Lent),
        Ok(false) => None,
        Err(err) => {
            warn!(
                "Mesh artifact {id} was refused because its lends could not be read: {}",
                redact_hashes(&err.to_string())
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::mesh_cache_dir;
    use crate::mesh::test_support::{TempDir, fake_hash, t_epoch};
    use std::time::Duration;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn meta(published: bool) -> OwnMeta {
        OwnMeta {
            published,
            created: "2026-01-01T00:00:00Z".into(),
            updated: "2026-01-01T00:00:00Z".into(),
        }
    }

    #[test]
    fn access_follows_the_truth_table() {
        let tmp = TempDir::new("artifact-serve-access");
        let grants = ArtifactGrants::open(&tmp.path, "inst", t_epoch(1_000), |_| true).unwrap();
        let id = ArtifactId::parse("0123456789abcdef").unwrap();
        let lent_to = fake_hash(0x2b);
        let stranger = fake_hash(0x3c);
        let lent = PeerRef {
            identity: &lent_to,
            destination: &lent_to,
        };
        let other = PeerRef {
            identity: &stranger,
            destination: &stranger,
        };
        grants
            .lend(&id, &lent_to, "msg-1", DAY, t_epoch(1_000))
            .unwrap();
        let now = t_epoch(1_000);
        let expired = t_epoch(1_000) + DAY;
        let (published, private) = (meta(true), meta(false));

        let cases = [
            (
                Some(&published),
                true,
                &other,
                now,
                Some(ArtifactVia::Published),
            ),
            (Some(&published), false, &other, now, None),
            (Some(&private), true, &other, now, None),
            (Some(&private), false, &lent, now, Some(ArtifactVia::Lent)),
            (Some(&published), false, &lent, now, Some(ArtifactVia::Lent)),
            (Some(&private), true, &lent, now, Some(ArtifactVia::Lent)),
            (None, true, &lent, now, None),
            (Some(&private), false, &lent, expired, None),
        ];
        for (index, (meta, share_on, peer, at, expected)) in cases.into_iter().enumerate() {
            assert_eq!(
                access(meta, share_on, &grants, &id, peer, at),
                expected,
                "case {index}"
            );
        }
    }

    #[test]
    fn a_lend_store_that_cannot_be_read_refuses() {
        let tmp = TempDir::new("artifact-serve-unreadable");
        let grants = ArtifactGrants::open(&tmp.path, "inst", t_epoch(1_000), |_| true).unwrap();
        let id = ArtifactId::parse("0123456789abcdef").unwrap();
        let destination = fake_hash(0x2b);
        let peer = PeerRef {
            identity: &destination,
            destination: &destination,
        };
        std::fs::create_dir_all(mesh_cache_dir(&tmp.path)).unwrap();
        std::fs::write(grants.path(), "not json\n").unwrap();

        assert_eq!(
            access(
                Some(&meta(false)),
                true,
                &grants,
                &id,
                &peer,
                t_epoch(1_000)
            ),
            None
        );
        assert_eq!(
            access(Some(&meta(true)), true, &grants, &id, &peer, t_epoch(1_000)),
            Some(ArtifactVia::Published)
        );
    }
}
