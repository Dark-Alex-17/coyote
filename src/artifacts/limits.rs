//! Every cap an artifact is held to, in one place so the manifest check, the store and the
//! mesh serving agree.

use crate::config::mesh_config::MAX_FETCH_FILE_BYTES;
use crate::mesh::request::MAX_FETCH_RESPONSE_BYTES;

/// Most files one artifact may list.
pub(crate) const MAX_FILES: usize = 64;
/// Largest single file, in bytes; a peer fetches each file in one reply.
pub(crate) const FILE_MAX: u64 = MAX_FETCH_FILE_BYTES;
/// Largest total of an artifact's files, in bytes.
pub(crate) const BUNDLE_MAX: u64 = 16 * 1024 * 1024;
/// Most characters in a title.
pub(crate) const TITLE_MAX: usize = 120;
/// Most characters in a file name.
pub(crate) const NAME_MAX: usize = 64;
/// Most characters in a code artifact's language name.
pub(crate) const LANGUAGE_MAX: usize = 32;
/// Largest A2UI document, in bytes.
pub(crate) const A2UI_MAX_BYTES: usize = 1024 * 1024;
/// Deepest nesting an A2UI document may reach.
pub(crate) const A2UI_MAX_DEPTH: usize = 32;
/// Most components one A2UI document may declare.
pub(crate) const A2UI_MAX_COMPONENTS: usize = 2_000;
/// Largest Mermaid source, in bytes.
pub(crate) const MERMAID_MAX_BYTES: usize = 64 * 1024;

// A file at the cap, plus the reply's framing, must still fit one fetch response.
const _: () = assert!(FILE_MAX as usize + 4096 <= MAX_FETCH_RESPONSE_BYTES);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_caps_hold_their_documented_values() {
        assert_eq!(FILE_MAX, 4 * 1024 * 1024);
        assert_eq!(
            [
                A2UI_MAX_BYTES,
                A2UI_MAX_DEPTH,
                A2UI_MAX_COMPONENTS,
                MERMAID_MAX_BYTES
            ],
            [1_048_576, 32, 2_000, 65_536]
        );
    }
}
