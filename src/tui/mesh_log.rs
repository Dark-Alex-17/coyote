//! Where mesh notices go while the full-screen UI owns the terminal. With no
//! sink installed the mesh writes them to stderr, which would paint over the
//! screen, so until the UI has a place to show them they go to the log.

use crate::mesh::MeshSlot;
use crate::mesh::notify::{NotificationSink, RenderedNotification};
use std::sync::Arc;

struct LogSink {
    slot: Arc<MeshSlot>,
}

impl NotificationSink for LogSink {
    fn notify(&self, rendered: RenderedNotification) {
        let prefix = self.slot.command_prefix().load();
        for line in rendered.render_notification_lines(prefix) {
            info!("{line}");
        }
    }
}

/// Sends the slot's notices to the log for as long as it lives.
pub(super) struct MeshNoticeLog {
    slot: Arc<MeshSlot>,
}

impl MeshNoticeLog {
    pub(super) fn install(slot: &Arc<MeshSlot>) -> Self {
        slot.set_notifier(Arc::new(LogSink {
            slot: Arc::clone(slot),
        }) as Arc<dyn NotificationSink>);
        Self {
            slot: Arc::clone(slot),
        }
    }
}

impl Drop for MeshNoticeLog {
    fn drop(&mut self) {
        self.slot.clear_notifier();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mesh::notify::{Notification, Source};
    use crate::testing::{info_snapshot, install_log_collector};
    use serial_test::serial;

    #[test]
    #[serial]
    fn notices_go_to_the_log_while_installed() {
        install_log_collector();
        let slot = Arc::new(MeshSlot::default());
        let _guard = MeshNoticeLog::install(&slot);

        slot.notify(Notification::new(Source::Mesh, "tui-log-probe-q4z"));

        assert!(
            info_snapshot()
                .iter()
                .any(|line| line.contains("tui-log-probe-q4z")),
            "{:?}",
            info_snapshot()
        );
    }
}
