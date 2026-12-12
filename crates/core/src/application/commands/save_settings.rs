//! Command that persists user settings.

use crate::application::commands::{Command, CommandContext};
use crate::application::config::Config;
use crate::application::errors::ApplicationError;

/// Saves the edited configuration.
pub struct SaveSettings {
    config: Config,
}

impl SaveSettings {
    /// Creates the command from a validated draft.
    pub fn new(config: Config) -> Self {
        Self { config }
    }
}

impl Command for SaveSettings {
    fn id(&self) -> &'static str {
        "settings.save"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.settings.save(&self.config)?;
        context.downloads.apply_config(&self.config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::start_download::StartDownload;
    use crate::application::commands::test_support::{fixture, fixture_with, Gate, GateTransport};
    use crate::domain::queue::MAX_CONCURRENT_DOWNLOADS;
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn saves_valid_settings() {
        let test = fixture();
        let config = Config {
            max_concurrent_downloads: 3,
            ..test.config.clone()
        };

        SaveSettings::new(config.clone())
            .execute(&test.context())
            .expect("execute");

        assert_eq!(test.settings.current().expect("current"), config);
    }

    #[test]
    fn rejects_invalid_settings() {
        let test = fixture();
        let config = Config {
            max_concurrent_downloads: 0,
            ..test.config.clone()
        };

        assert!(SaveSettings::new(config).execute(&test.context()).is_err());
    }

    #[test]
    fn rejects_concurrency_above_maximum() {
        let test = fixture();
        let config = Config {
            max_concurrent_downloads: MAX_CONCURRENT_DOWNLOADS + 1,
            ..test.config.clone()
        };

        assert!(SaveSettings::new(config).execute(&test.context()).is_err());
        assert_eq!(
            test.settings
                .current()
                .expect("current")
                .max_concurrent_downloads,
            test.config.max_concurrent_downloads
        );
    }

    #[test]
    fn saves_the_speed_limit_and_applies_it_to_running_transfers() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let context = test.context();
        let worker = thread::spawn(move || StartDownload::new(id).execute(&context));
        gate.wait_entered(1);

        let config = Config {
            download_speed_limit: 2 * 1024 * 1024,
            ..test.config.clone()
        };
        SaveSettings::new(config)
            .execute(&test.context())
            .expect("save");

        assert_eq!(
            test.settings
                .current()
                .expect("settings")
                .download_speed_limit,
            2 * 1024 * 1024
        );
        assert_eq!(
            test.service
                .config()
                .expect("service config")
                .download_speed_limit,
            2 * 1024 * 1024
        );

        gate.release();
        worker.join().expect("join worker").expect("start");
    }

    #[test]
    fn saves_settings_while_a_transfer_is_running() {
        let gate = Arc::new(Gate::default());
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let context = test.context();
        let worker_id = id.clone();
        let worker = thread::spawn(move || StartDownload::new(worker_id).execute(&context));
        gate.wait_entered(1);

        let config = Config {
            max_concurrent_downloads: 3,
            ..test.config.clone()
        };
        let (sender, receiver) = mpsc::channel();
        let save_context = test.context();
        let saver =
            thread::spawn(move || sender.send(SaveSettings::new(config).execute(&save_context)));
        let result = receiver
            .recv_timeout(Duration::from_secs(2))
            .expect("settings must save while a transfer runs");

        gate.release();
        worker.join().expect("join worker").expect("start");
        saver
            .join()
            .expect("join saver")
            .expect("send settings result");
        result.expect("save settings");
        assert_eq!(
            test.settings
                .current()
                .expect("current")
                .max_concurrent_downloads,
            3
        );
    }
}
