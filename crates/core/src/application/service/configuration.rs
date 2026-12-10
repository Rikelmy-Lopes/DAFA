//! Live configuration use cases.

use crate::application::config::Config;
use crate::application::errors::ApplicationError;

use super::model::DownloadService;

impl DownloadService {
    /// Returns the current configuration snapshot.
    pub fn config(&self) -> Result<Config, ApplicationError> {
        self.inner
            .config
            .read()
            .map(|config| config.clone())
            .map_err(|_| ApplicationError::LockPoisoned)
    }

    /// Applies validated configuration to live behaviour.
    pub fn apply_config(&self, config: &Config) -> Result<(), ApplicationError> {
        config.validate()?;
        {
            let mut current = self
                .inner
                .config
                .write()
                .map_err(|_| ApplicationError::LockPoisoned)?;
            *current = config.clone();
        }
        // Release the configuration lock before taking state. A transfer reads
        // the configuration before locking state, so the two locks never nest.
        self.inner.bandwidth.set_limit(config.download_speed_limit);
        let mut state = self.state()?;
        state
            .queue
            .set_max_concurrent(config.max_concurrent_downloads)?;
        Ok(())
    }

    /// Applies a global download speed cap to running transfers without
    /// persisting it. The settings UI previews a slider change with this and
    /// keeps it only when the user saves.
    pub fn apply_speed_limit(&self, bytes_per_second: u64) -> Result<(), ApplicationError> {
        let mut config = self.config()?.clone();
        config.download_speed_limit = bytes_per_second;
        self.apply_config(&config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::application::commands::test_support::fixture;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn apply_config_releases_the_config_lock_before_locking_state() {
        let test = fixture();
        let state = test.service.state().expect("state");

        let service = test.service.clone();
        let writer = thread::spawn(move || service.apply_config(&Config::default()));
        // Let the writer reach the state lock while it still may or may not hold
        // the configuration lock. The invariant is that it never holds both.
        thread::sleep(Duration::from_millis(200));

        let (sender, receiver) = std::sync::mpsc::channel();
        let reader = test.service.clone();
        let reader_thread = thread::spawn(move || {
            let _ = sender.send(reader.config().is_ok());
        });
        let observed = receiver.recv_timeout(Duration::from_secs(2));

        drop(state);
        writer.join().expect("join").expect("apply");
        reader_thread.join().expect("join");

        assert!(
            observed.expect("configuration must stay readable while state is locked"),
            "configuration read must not wait for the state lock"
        );
    }
}
