//! Live configuration use cases.

use std::sync::atomic::Ordering;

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
        let _update = self
            .inner
            .config_updates
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)?;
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
    ///
    /// Previews are ordered by the moment the call starts: the highest request
    /// wins even when threads enter in a different order, and a preview never
    /// re-reads and overwrites the other configuration fields.
    pub fn apply_speed_limit(&self, bytes_per_second: u64) -> Result<(), ApplicationError> {
        let request = self.inner.speed_requests.fetch_add(1, Ordering::SeqCst) + 1;
        let _update = self
            .inner
            .config_updates
            .lock()
            .map_err(|_| ApplicationError::LockPoisoned)?;
        if request <= self.inner.applied_speed_request.load(Ordering::SeqCst) {
            // A newer request already applied its value; keep it.
            return Ok(());
        }
        {
            let mut current = self
                .inner
                .config
                .write()
                .map_err(|_| ApplicationError::LockPoisoned)?;
            current.download_speed_limit = bytes_per_second;
        }
        self.inner
            .applied_speed_request
            .store(request, Ordering::SeqCst);
        self.inner.bandwidth.set_limit(bytes_per_second);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::application::commands::test_support::{
        fixture, fixture_with, Fixture, Gate, GateTransport,
    };
    use crate::domain::download::DownloadState;
    use crate::domain::queue::MAX_CONCURRENT_DOWNLOADS;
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
    fn concurrent_speed_previews_keep_one_value_and_leave_other_fields_alone() {
        let test = fixture();
        let values: Vec<u64> = (1..=16).map(|value| value * 1024).collect();
        let handles: Vec<_> = values
            .iter()
            .map(|value| {
                let service = test.service.clone();
                let value = *value;
                thread::spawn(move || service.apply_speed_limit(value))
            })
            .collect();
        for handle in handles {
            handle.join().expect("join").expect("apply preview");
        }

        let config = test.service.config().expect("config");
        assert!(
            values.contains(&config.download_speed_limit),
            "a concurrent preview must leave one of the requested values"
        );
        let default = Config::default();
        assert_eq!(config.locale, default.locale);
        assert_eq!(
            config.max_concurrent_downloads,
            default.max_concurrent_downloads
        );
        assert_eq!(config.segment_count, default.segment_count);
    }

    #[test]
    fn the_last_speed_preview_after_a_burst_wins() {
        let test = fixture();
        let handles: Vec<_> = (1..=8)
            .map(|value| {
                let service = test.service.clone();
                thread::spawn(move || service.apply_speed_limit(value * 1024))
            })
            .collect();
        for handle in handles {
            handle.join().expect("join").expect("apply preview");
        }

        test.service
            .apply_speed_limit(9 * 1024)
            .expect("final preview");

        assert_eq!(
            test.service.config().expect("config").download_speed_limit,
            9 * 1024
        );
    }

    #[test]
    fn apply_config_rejects_concurrency_above_maximum() {
        let test = fixture();
        let config = Config {
            max_concurrent_downloads: MAX_CONCURRENT_DOWNLOADS + 1,
            ..Config::default()
        };

        assert!(test.service.apply_config(&config).is_err());
        assert_eq!(
            test.service
                .config()
                .expect("config")
                .max_concurrent_downloads,
            Config::default().max_concurrent_downloads
        );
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
