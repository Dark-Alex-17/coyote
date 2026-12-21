use super::*;
use crate::mesh::decline::PeerDecline;

#[test]
fn a_peer_side_refusal_keeps_its_canonical_next_action_under_slash() {
    let own = hex_lower(&[0xaa; 16]);
    let refusal = PeerDecline::refused(&hex_lower(&[0xbb; 16]), Some(".info Bea"), own.clone());
    let result = send_error(&SendError::Declined(refusal.clone()));
    let rendered = with_prose_hints(result.clone(), CommandPrefix::Slash);
    assert!(rendered.get(PEER_SIDE_REMEDY).is_none(), "{rendered}");
    assert_eq!(rendered["message"], refusal.to_string());
    assert_eq!(rendered["next_action"], refusal.next_action());
    assert!(
            rendered["next_action"].as_str().is_some_and(
                |action| action.contains(&format!("run .mesh access trust session {own}"))
            ),
            "{rendered}"
        );
    let no_answer = PeerDecline::silent(&hex_lower(&[0xbb; 16]), own.clone());
    let silent = with_prose_hints(
        send_error(&SendError::Declined(no_answer.clone())),
        CommandPrefix::Slash,
    );
    assert!(silent.get(PEER_SIDE_REMEDY).is_none(), "{silent}");
    assert_eq!(silent["next_action"], no_answer.next_action());
    let message = silent["message"].as_str().unwrap_or_default();
    assert!(message.starts_with(&no_answer.to_string()), "{message}");
    assert!(
        message.contains(&format!(".mesh access trust session {own}")),
        "{message}"
    );
    assert!(
        message.ends_with("`/mesh people list` lists the sessions you have heard."),
        "{message}"
    );
}

fn declined_results() -> [(&'static str, Value); 4] {
    let own = hex_lower(&[0xaa; 16]);
    let peer = hex_lower(&[0xbb; 16]);
    let refusal = PeerDecline::refused(&peer, Some("Bea"), own.clone());
    let silence = PeerDecline::silent(&peer, own);
    [
        (
            "send refused",
            send_error(&SendError::Declined(refusal.clone())),
        ),
        ("send silent", send_error(&SendError::Declined(silence))),
        (
            "fetch refused",
            fetch_error(&FileShareError::Declined(refusal.clone()), FetchVerb::Fetch),
        ),
        (
            "access refused",
            access_result(Err(AccessError::Declined(refusal))),
        ),
    ]
}

/// A declined send, fetch or access request serialises its keys in the order the
/// builders write them, the peer-side remedy last.
#[test]
fn a_declined_result_serialises_its_keys_in_a_fixed_order() {
    let refused = r#"{"status":"error","kind":"refused","message":"\"Bea\" (bbbbbbbb) refused the request: it has not trusted this session (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa). Its user can run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (or .mesh access unblock session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa if they blocked this session). (You do trust them.)","next_action":"Nothing on your side unblocks it: ask the user of \"Bea\" (bbbbbbbb) to run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa; unless they blocked this session or saw your key change, the request already reached them as a request to be trusted (.mesh access requests on their side).","peer_side_remedy":"\"Bea\" (bbbbbbbb) refused the request: it has not trusted this session (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa). Its user can run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (or .mesh access unblock session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa if they blocked this session). (You do trust them.)"}"#;
    let silent = r#"{"status":"error","kind":"no_answer","message":"no answer from bbbbbbbb: most likely it has not trusted this session (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa). Its user can run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (or .mesh access unblock session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa if they blocked this session). Nothing was queued, because no propagation node is known yet to hold the message for it; `.mesh people list` lists the sessions you have heard.","next_action":"Nothing on your side lifts it: ask the user of bbbbbbbb to run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (or .mesh access unblock session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa if they blocked this session); that session did not answer, so nothing reached them.","peer_side_remedy":"no answer from bbbbbbbb: most likely it has not trusted this session (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa). Its user can run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (or .mesh access unblock session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa if they blocked this session)."}"#;
    let expected = [refused, silent, refused, refused];
    for ((what, result), expected) in declined_results().into_iter().zip(expected) {
        assert_eq!(serde_json::to_string(&result).unwrap(), expected, "{what}");
    }
}

/// `with_prose_hints` takes the remedy off with a swap-remove; on the bare builder
/// output it is the last key, so the other keys keep the order the builders wrote
/// them. This pins the builder output alone: the live access request appends names
/// after the remedy, and the order the model sees for it is pinned by
/// `every_tool_asking_a_peer_that_has_not_trusted_this_instance_names_both_sides`.
#[test]
fn a_declined_result_after_the_prose_hints_serialises_in_a_fixed_order() {
    let refused = r#"{"status":"error","kind":"refused","message":"\"Bea\" (bbbbbbbb) refused the request: it has not trusted this session (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa). Its user can run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (or .mesh access unblock session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa if they blocked this session). (You do trust them.)","next_action":"Nothing on your side unblocks it: ask the user of \"Bea\" (bbbbbbbb) to run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa; unless they blocked this session or saw your key change, the request already reached them as a request to be trusted (.mesh access requests on their side)."}"#;
    let silent = r#"{"status":"error","kind":"no_answer","message":"no answer from bbbbbbbb: most likely it has not trusted this session (aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa). Its user can run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (or .mesh access unblock session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa if they blocked this session). Nothing was queued, because no propagation node is known yet to hold the message for it; `.mesh people list` lists the sessions you have heard.","next_action":"Nothing on your side lifts it: ask the user of bbbbbbbb to run .mesh access trust session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa (or .mesh access unblock session aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa if they blocked this session); that session did not answer, so nothing reached them."}"#;
    let expected = [refused, silent, refused, refused];
    for ((what, result), expected) in declined_results().into_iter().zip(expected) {
        let rendered = with_prose_hints(result, CommandPrefix::Dot);
        assert_eq!(
            serde_json::to_string(&rendered).unwrap(),
            expected,
            "{what}"
        );
    }
}
