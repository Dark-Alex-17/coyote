//! Derived local-copy and exposure state. Neither is stored: each is computed from the
//! facts the store and the share settings hold, in one function, so no caller compares
//! versions or flags itself.

/// How a peer's offered artifact compares with the copy fetched to this node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LocalCopy {
    None,
    Current(u32),
    Outdated { have: u32, offered: u32 },
}

impl LocalCopy {
    /// `have` is the version stored locally, if any. A copy newer than the offer is
    /// still current: the offer is what went stale.
    pub(crate) fn derive(offered: u32, have: Option<u32>) -> Self {
        match have {
            None => Self::None,
            Some(have) if have >= offered => Self::Current(have),
            Some(have) => Self::Outdated { have, offered },
        }
    }
}

/// Who can reach one of the user's own artifacts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exposure {
    Private,
    /// `live` is whether sharing is switched on, so peers can fetch it right now.
    Published {
        live: bool,
    },
    /// Lent to this many peers and not published.
    Lent(usize),
}

impl Exposure {
    /// A published artifact reads as published even while also lent, since publishing
    /// already exposes it to every peer a lend could reach.
    pub(crate) fn derive(published: bool, share_on: bool, lent: usize) -> Self {
        match (published, lent) {
            (true, _) => Self::Published { live: share_on },
            (false, 0) => Self::Private,
            (false, lent) => Self::Lent(lent),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_copy_is_compared_with_the_offered_version() {
        assert_eq!(LocalCopy::derive(3, None), LocalCopy::None);
        assert_eq!(LocalCopy::derive(3, Some(3)), LocalCopy::Current(3));
        assert_eq!(LocalCopy::derive(3, Some(4)), LocalCopy::Current(4));
        assert_eq!(
            LocalCopy::derive(3, Some(2)),
            LocalCopy::Outdated {
                have: 2,
                offered: 3
            }
        );
    }

    #[test]
    fn exposure_follows_the_truth_table() {
        for share_on in [false, true] {
            assert_eq!(Exposure::derive(false, share_on, 0), Exposure::Private);
            assert_eq!(Exposure::derive(false, share_on, 2), Exposure::Lent(2));
            assert_eq!(
                Exposure::derive(true, share_on, 0),
                Exposure::Published { live: share_on }
            );
            assert_eq!(
                Exposure::derive(true, share_on, 2),
                Exposure::Published { live: share_on },
                "published wins over lent"
            );
        }
    }
}
