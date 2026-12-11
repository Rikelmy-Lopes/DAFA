//! Queue ordering, capacity and state guards shared by the service use cases.

use crate::application::errors::ApplicationError;
use crate::domain::download::{Download, DownloadId, DownloadState};
use crate::domain::errors::DomainError;

use super::model::{PendingAction, ServiceState};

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
///
/// A start may run on a queued download or on an added one that has never been
/// queued, so both states are accepted for the start action.
pub(super) fn ensure_expected_state(
    id: &DownloadId,
    state: DownloadState,
    action: PendingAction,
) -> Result<(), ApplicationError> {
    let allowed = match action {
        PendingAction::Start => {
            matches!(state, DownloadState::Queued | DownloadState::Added)
        }
        PendingAction::Resume => state == expected_state(action),
    };
    if !allowed {
        return Err(ApplicationError::Domain(DomainError::InvalidTransition {
            id: id.clone(),
            from: state,
            to: DownloadState::Running,
        }));
    }
    Ok(())
}
