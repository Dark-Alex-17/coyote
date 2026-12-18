// Each integration test binary compiles this module on its own, and most
// of them need only one of the helpers.
#[allow(dead_code)]
pub mod cli;
#[allow(dead_code)]
pub mod fake_llm;
#[allow(dead_code)]
pub mod pty;
#[allow(dead_code)]
pub mod runs;
#[allow(dead_code)]
pub mod source_scan;
#[allow(dead_code)]
pub mod tui_harness;
#[allow(dead_code)]
pub mod wiki_prose;
