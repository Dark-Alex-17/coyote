use super::*;
use crate::mesh::decline::PeerDecline;

/// A peer that stayed silent once the link came up is `no_answer` from every builder,
/// send, fetch and access alike, with the same `next_action` and the sentence as the
/// error's own text.
#[test]
fn a_silent_peer_is_no_answer_with_a_next_action_from_each_error_builder() {
    let no_answer = PeerDecline::silent(&hex_lower(&[0xbb; 16]), hex_lower(&[0xaa; 16]));
    let sent_err = SendError::Declined(no_answer.clone());
    let fetched_err = FileShareError::Declined(no_answer.clone());
    let asked_err = AccessError::Declined(no_answer.clone());
    let sent = send_error(&sent_err);
    let fetched = fetch_error(&fetched_err, FetchVerb::Fetch);
    let asked = access_result(Err(asked_err.clone()));
    for (result, text) in [
        (&sent, sent_err.to_string()),
        (&fetched, fetched_err.to_string()),
        (&asked, asked_err.to_string()),
    ] {
        assert_eq!(result["status"], "error", "{result}");
        assert_eq!(result["kind"], "no_answer", "{result}");
        assert_eq!(result["message"], text, "{result}");
        assert!(text.starts_with("no answer from bbbbbbbb: "), "{text}");
        assert_eq!(result["next_action"], no_answer.next_action(), "{result}");
    }
}
