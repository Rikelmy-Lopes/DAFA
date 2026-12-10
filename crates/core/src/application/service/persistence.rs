//! Snapshot persistence and event publication.

use crate::application::events::DomainEvent;

use super::helpers::ordered_downloads;
use super::model::DownloadService;

impl DownloadService {
    /// Writes the current download list. Persistence failures never undo a state change.
    pub(super) fn persist(&self) {
        let _guard = match self.inner.persistence.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        };
        let now = self.now();
        let records = match self.state() {
            Ok(state) => ordered_downloads(&state)
                .into_iter()
                .map(|download| download.snapshot(now))
                .collect::<Vec<_>>(),
            Err(error) => {
                self.inner
                    .ports
                    .logger
                    .warn(&format!("could not snapshot the downloads: {error}"));
                return;
            }
        };
        if let Err(error) = self.inner.ports.downloads.save(&records) {
            self.inner
                .ports
                .logger
                .warn(&format!("could not save the download list: {error}"));
        }
    }

    pub(super) fn emit(&self, event: DomainEvent) {
        let _ = self.inner.events.send(event);
    }
}
