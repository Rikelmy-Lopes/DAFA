//! Persistence, logging and event publication after a state change.

use std::path::Path;

use crate::application::config::LogLevel;
use crate::application::errors::ApplicationError;
use crate::application::events::DomainEvent;
use crate::domain::download::DownloadId;

use super::model::DownloadService;

impl DownloadService {
    /// Persists, logs and emits one completed lifecycle transition.
    pub(super) fn commit(
        &self,
        id: &DownloadId,
        level: LogLevel,
        event: &str,
        message: &str,
        domain_event: DomainEvent,
    ) {
        self.persist();
        self.log_download(level, id, event, message);
        self.emit(domain_event);
    }

    /// Persists and emits a queue-only change without a download log entry.
    pub(super) fn commit_event(&self, domain_event: DomainEvent) {
        self.persist();
        self.emit(domain_event);
    }

    /// Persists the removal, discards the file and drops transfer bookkeeping.
    pub(super) fn finish_removal(
        &self,
        id: &DownloadId,
        destination: &Path,
    ) -> Result<(), ApplicationError> {
        self.persist();
        self.inner.ports.storage.discard(destination)?;
        self.controls()?.remove(id);
        self.drop_transfer_slot(id)?;
        self.emit(DomainEvent::QueueChanged);
        Ok(())
    }
}
