//! Command that applies a download speed cap without persisting it.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;

/// Applies a global download speed cap to running transfers immediately.
///
/// The settings UI previews a slider change with this and keeps the value only
/// when the user saves; saving persists it through
/// [`crate::application::commands::save_settings::SaveSettings`].
pub struct ApplyDownloadSpeed {
    limit_bytes_per_second: u64,
}

impl ApplyDownloadSpeed {
    /// Creates the command from a bytes-per-second value; zero means unlimited.
    pub fn new(limit_bytes_per_second: u64) -> Self {
        Self {
            limit_bytes_per_second,
        }
    }
}

impl Command for ApplyDownloadSpeed {
    fn id(&self) -> &'static str {
        "settings.apply_download_speed"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context
            .downloads
            .apply_speed_limit(self.limit_bytes_per_second)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{fixture_with, Gate, GateTransport};
    use crate::application::config::Config;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;

    #[test]
    fn has_a_stable_id() {
        assert_eq!(
            ApplyDownloadSpeed::new(0).id(),
            "settings.apply_download_speed"
        );
    }

    #[test]
    fn applies_the_limit_to_running_transfers_without_persisting() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let context = test.context();
        let worker = thread::spawn(move || StartDownload::new(id).execute(&context));
        gate.wait_entered(1);

        ApplyDownloadSpeed::new(1024 * 1024)
            .execute(&test.context())
            .expect("apply speed limit");

        assert_eq!(
            test.service
                .config()
                .expect("service config")
                .download_speed_limit,
            1024 * 1024
        );
        assert_eq!(
            test.settings
                .current()
                .expect("settings")
                .download_speed_limit,
            0,
            "a live preview must not persist"
        );

        gate.release();
        worker.join().expect("join worker").expect("start");
    }
}
