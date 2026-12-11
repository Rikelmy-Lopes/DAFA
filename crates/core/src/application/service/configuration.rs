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
        {
            let mut state = self.state()?;
            state
                .queue
                .set_max_concurrent(config.max_concurrent_downloads)?;
        }
        // A higher limit can release downloads that were waiting for capacity.
        // Pump without blocking the settings call on the released transfers.
        self.pump();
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

    use crate::application::commands::test_support::{
        fixture, fixture_with, Fixture, Gate, GateTransport,
    };
    use crate::domain::download::DownloadState;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::thread;
    use std::time::{Duration, Instant};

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

    /// Waits until every download reaches the completed state.
    fn wait_for_completion(test: &Fixture) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let completed = test
                .service
                .list_downloads()
                .expect("list")
                .iter()
                .filter(|download| download.state() == DownloadState::Completed)
                .count();
            if completed == 3 {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "released downloads did not complete"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn raising_the_limit_starts_waiting_downloads() {
        let gate = Arc::new(Gate::default());
        let config = Config {
            max_concurrent_downloads: 1,
            ..Config::default()
        };
        let test = fixture_with(Arc::new(GateTransport(gate.clone())), config);
        let ids: Vec<_> = ["a.bin", "b.bin", "c.bin"]
            .iter()
            .map(|name| {
                test.service
                    .queue_download(&format!("https://example.test/{name}"), PathBuf::from(name))
                    .expect("queued")
            })
            .collect();

        let service = test.service.clone();
        let first = ids[0].clone();
        let worker = thread::spawn(move || service.start(&first));
        gate.wait_entered(1);
        test.service.start(&ids[1]).expect("start second");
        test.service.start(&ids[2]).expect("start third");

        let raised = Config {
            max_concurrent_downloads: 3,
            ..Config::default()
        };
        test.service.apply_config(&raised).expect("apply config");

        // The two waiting downloads must now run beside the first one.
        gate.wait_entered(3);

        gate.release();
        worker.join().expect("join").expect("start first");
        wait_for_completion(&test);
    }
}
