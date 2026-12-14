//! The stream state a transport TCP client reports, read off its runtime status.

use rns_transport::iface::tcp_client::TcpRuntimeStatusHandle;
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TcpClientState {
    Configured,
    Connecting,
    Connected,
    Stale,
    Reconnecting,
    Closed,
    /// A state this crate does not know, or none at all.
    Unknown,
}

impl TcpClientState {
    pub(crate) fn of(status: &TcpRuntimeStatusHandle) -> Self {
        Self::from_json(&status.to_json())
    }

    /// The state and the client's last error, both from one status snapshot.
    pub(crate) fn with_last_error(status: &TcpRuntimeStatusHandle) -> (Self, Option<String>) {
        let snapshot = status.to_json();
        let last_error = snapshot["last_error"].as_str().map(str::to_string);
        (Self::from_json(&snapshot), last_error)
    }

    /// Reads a snapshot taken with `TcpRuntimeStatusHandle::to_json`.
    pub(crate) fn from_json(snapshot: &Value) -> Self {
        Self::from_stream_state(snapshot["stream_state"].as_str())
    }

    pub(crate) fn from_stream_state(state: Option<&str>) -> Self {
        match state {
            Some("configured") => Self::Configured,
            Some("connecting") => Self::Connecting,
            Some("connected") => Self::Connected,
            Some("stale") => Self::Stale,
            Some("reconnecting") => Self::Reconnecting,
            Some("closed") => Self::Closed,
            _ => Self::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn every_transport_state_maps_to_its_own_variant() {
        for (text, state) in [
            ("configured", TcpClientState::Configured),
            ("connecting", TcpClientState::Connecting),
            ("connected", TcpClientState::Connected),
            ("stale", TcpClientState::Stale),
            ("reconnecting", TcpClientState::Reconnecting),
            ("closed", TcpClientState::Closed),
        ] {
            assert_eq!(
                TcpClientState::from_stream_state(Some(text)),
                state,
                "{text}"
            );
        }
    }

    #[test]
    fn an_unknown_or_missing_state_is_unknown() {
        assert_eq!(
            TcpClientState::from_stream_state(Some("Connected")),
            TcpClientState::Unknown
        );
        assert_eq!(
            TcpClientState::from_stream_state(Some("")),
            TcpClientState::Unknown
        );
        assert_eq!(
            TcpClientState::from_stream_state(None),
            TcpClientState::Unknown
        );
    }

    #[test]
    fn a_snapshot_without_a_string_state_is_unknown() {
        assert_eq!(
            TcpClientState::from_json(&json!({ "stream_state": 1 })),
            TcpClientState::Unknown
        );
        assert_eq!(
            TcpClientState::from_json(&json!({})),
            TcpClientState::Unknown
        );
        assert_eq!(
            TcpClientState::from_json(&json!({ "stream_state": "stale" })),
            TcpClientState::Stale
        );
    }
}
