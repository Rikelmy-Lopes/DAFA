//! Queue ordering, capacity and state guards shared by the service use cases.

use crate::application::errors::ApplicationError;
use crate::application::ports::DownloadStorage;
use crate::domain::download::{Download, DownloadId, DownloadSnapshot, DownloadState};
use crate::domain::errors::DomainError;

use super::model::{PendingAction, ServiceState};

/// Refreshes the saved progress from the partial file left by a previous run.
pub(super) fn recover_progress(
    storage: &dyn DownloadStorage,
    mut snapshot: DownloadSnapshot,
) -> DownloadSnapshot {
    if !matches!(
        snapshot.state,
        DownloadState::Running | DownloadState::Paused
    ) {
        return snapshot;
    }
    if let Ok(present) = storage.existing_len(&snapshot.destination) {
        snapshot.downloaded = snapshot.downloaded.max(present);
        if let Some(total) = snapshot.total {
            snapshot.downloaded = snapshot.downloaded.min(total);
        }
    }
    snapshot
}

/// Returns downloads in queue order, followed by any that left the queue.
pub(super) fn ordered_downloads(state: &ServiceState) -> Vec<&Download> {
    let mut result = Vec::with_capacity(state.downloads.len());
    for id in state.queue.order() {
        if let Some(download) = state.downloads.get(id) {
            result.push(download);
        }
    }
    for (id, download) in &state.downloads {
        if !state.queue.contains(id) {
            result.push(download);
        }
    }
    result
}

/// Returns true when another transfer may run without exceeding the limit.
pub(super) fn has_capacity(state: &ServiceState) -> bool {
    let active = state
        .downloads
        .values()
        .filter(|download| download.state() == DownloadState::Running)
        .count();
    active < state.queue.max_concurrent()
}

/// Returns the lifecycle state a pending action expects before it may run.
pub(super) fn expected_state(action: PendingAction) -> DownloadState {
    match action {
        PendingAction::Start => DownloadState::Queued,
        PendingAction::Resume => DownloadState::Paused,
    }
}

/// Rejects a pending action whose download is no longer in the expected state.
pub(super) fn ensure_expected_state(
    id: &DownloadId,
    state: DownloadState,
    action: PendingAction,
) -> Result<(), ApplicationError> {
    if state != expected_state(action) {
        return Err(ApplicationError::Domain(DomainError::InvalidTransition {
            id: id.clone(),
            from: state,
            to: DownloadState::Running,
        }));
    }
    Ok(())
}
