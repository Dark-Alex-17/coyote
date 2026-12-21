use super::*;

#[test]
fn verb_help_shows_the_example_and_falls_back_to_the_full_list() {
    let status = render_verb_help("", "status");
    assert!(status.starts_with("Usage: .mesh status"), "{status}");
    let status = render_verb_help("people", "status");
    assert!(
        status.starts_with("Usage: .mesh people status <session>"),
        "{status}"
    );
    assert_eq!(render_verb_help("", "nope"), render_help());
    assert_eq!(render_verb_help("people", "nope"), render_help());
}
