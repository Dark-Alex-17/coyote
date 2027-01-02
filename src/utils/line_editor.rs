use std::sync::atomic::{AtomicBool, Ordering};

static READING: AtomicBool = AtomicBool::new(false);

/// Whether the REPL's line editor is reading a line. The editor reads the
/// same crossterm event queue as coyote's own keyboard drains, so while this
/// holds those drains must leave the queue alone or the typed keys are lost.
pub fn line_editor_reading() -> bool {
    READING.load(Ordering::SeqCst)
}

/// Marks the line editor as reading for the guard's lifetime and puts the
/// previous value back on drop, including on panic.
pub struct LineEditorGuard {
    restore: bool,
}

impl LineEditorGuard {
    pub fn hold() -> Self {
        Self {
            restore: READING.swap(true, Ordering::SeqCst),
        }
    }
}

impl Drop for LineEditorGuard {
    fn drop(&mut self) {
        READING.store(self.restore, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serial_test::serial;

    #[test]
    #[serial]
    fn hold_sets_the_flag_and_drop_clears_it() {
        assert!(!line_editor_reading());
        let guard = LineEditorGuard::hold();
        assert!(line_editor_reading());
        drop(guard);
        assert!(!line_editor_reading());
    }

    #[test]
    #[serial]
    fn a_nested_guard_restores_the_outer_hold() {
        let outer = LineEditorGuard::hold();
        {
            let _inner = LineEditorGuard::hold();
            assert!(line_editor_reading());
        }
        assert!(line_editor_reading(), "the outer guard still holds");
        drop(outer);
        assert!(!line_editor_reading());
    }

    #[test]
    #[serial]
    fn a_panic_while_held_releases_the_flag() {
        let result = std::panic::catch_unwind(|| {
            let _guard = LineEditorGuard::hold();
            panic!("editor failed");
        });
        assert!(result.is_err());
        assert!(!line_editor_reading());
    }
}
