/// A name the human `.mesh` verbs take in place of a hash: one of your running sessions,
/// `you`, or a user's or session's name from the people section that is shown and
/// addressable. A name only ever resolves to a hash here; nothing sent on the wire
/// carries one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AddressName {
    pub name: String,
    pub target: NameTarget,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum NameTarget {
    /// One of your own sessions, by the destination it serves: one the instance registry
    /// lists here, or one you labelled.
    Session {
        destination: String,
        identity: String,
    },
    /// A user, with every session of theirs the peer table proves is theirs (the
    /// destination re-derives from the identity and the announced name hash), in hash
    /// order; for `you`, your running sessions.
    User {
        identity: String,
        sessions: Vec<String>,
    },
    /// One session of another user, by the name it goes by.
    UserSession {
        destination: String,
        identity: String,
    },
}

impl NameTarget {
    /// The one destination the name stands for: a user only stands for one when exactly
    /// one of their sessions is known.
    pub(crate) fn destination(&self) -> Option<&str> {
        match self {
            Self::Session { destination, .. } | Self::UserSession { destination, .. } => {
                Some(destination)
            }
            Self::User { sessions, .. } => match sessions.as_slice() {
                [only] => Some(only),
                _ => None,
            },
        }
    }

    /// The identity the name belongs to.
    pub(crate) fn identity(&self) -> &str {
        match self {
            Self::Session { identity, .. }
            | Self::User { identity, .. }
            | Self::UserSession { identity, .. } => identity,
        }
    }
}

/// The name another user's session at `destination` can be typed as: the session's own
/// name. A user's name is not offered for one of their sessions, since it stops naming
/// one session once the user is heard from another.
pub(crate) fn peer_session_name<'a>(
    names: &'a [AddressName],
    destination: &str,
) -> Option<&'a AddressName> {
    names.iter().find(|name| {
        matches!(&name.target, NameTarget::UserSession { destination: at, .. } if at == destination)
    })
}
