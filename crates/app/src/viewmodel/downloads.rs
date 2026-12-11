//! Downloads tab state and commands.

use std::sync::Arc;

use dafa_core::{
    suggest_file_name, CancelDownload, Command, DomainEvent, Download, DownloadId, FileLink,
    OpenDownload, PauseDownload, QueueAndStartDownload, QueueDownload, RemoveDownload,
    ResumeDownload, RetryAndStartDownload, SourceMetadata, StartDownload,
};

use crate::download_prompt::DownloadPrompt;

use super::{BrowserMessage, DownloadAction, ToastKind, ViewModel};

impl DownloadAction {
    /// Returns the confirmation key when the action is destructive.
    pub fn confirmation(&self) -> Option<(&'static str, &'static str, &'static str)> {
        match self {
            Self::Cancel(_) => Some((
                "downloads.cancel_confirm.title",
                "downloads.cancel_confirm.body",
                "downloads.cancel_confirm.confirm",
            )),
            Self::Remove(_) => Some((
                "downloads.remove_confirm.title",
                "downloads.remove_confirm.body",
                "downloads.remove_confirm.confirm",
            )),
            _ => None,
        }
    }
}

impl ViewModel {
    /// Returns true when the download confirmation dialog is visible.
    pub fn download_dialog_open(&self) -> bool {
        self.downloads_tab.pending_download.is_some()
    }

    /// Returns the active confirmation, if any.
    pub fn confirmation(&self) -> Option<&DownloadAction> {
        self.downloads_tab.confirmation.as_ref()
    }

    /// Opens the confirmation dialog for one captured download URL.
    pub fn download_url(&mut self, url: String) {
        let file_name = suggest_file_name(&url);
        let prompt = DownloadPrompt::new(url, file_name, None, &self.downloads_dir);
        self.open_download_prompt(prompt);
    }

    /// Opens the confirmation dialog for one scan result, pre-filled from it.
    ///
    /// The scan dialog stays open behind it; it closes only when the download
    /// starts.
    pub fn download_scan_result(&mut self, link: FileLink) {
        let prompt = DownloadPrompt::from_file_link(&link, &self.downloads_dir);
        self.open_download_prompt(prompt);
    }

    /// Requests a download action, asking for confirmation when destructive.
    pub fn request_action(&mut self, action: DownloadAction) {
        if action.confirmation().is_some() {
            self.downloads_tab.confirmation = Some(action);
        } else {
            self.perform_action(action);
        }
    }

    /// Confirms the pending action.
    pub fn confirm_action(&mut self) {
        if let Some(action) = self.downloads_tab.confirmation.take() {
            self.perform_action(action);
        }
    }

    /// Dismisses the pending confirmation.
    pub fn dismiss_confirmation(&mut self) {
        self.downloads_tab.confirmation = None;
    }

    /// Returns the id of the download whose action menu is open, if any.
    pub fn download_menu_open(&self) -> Option<DownloadId> {
        self.downloads_tab.open_menu.clone()
    }

    /// Opens the action menu for one download.
    pub fn open_download_menu(&mut self, id: DownloadId) {
        self.downloads_tab.open_menu = Some(id);
    }

    /// Closes the download action menu.
    pub fn close_download_menu(&mut self) {
        self.downloads_tab.open_menu = None;
    }

    /// Returns true while the pending download is still resolving its metadata.
    pub fn download_dialog_resolving(&self) -> bool {
        self.downloads_tab
            .pending_download
            .as_ref()
            .is_some_and(|prompt| prompt.is_resolving())
    }

    /// Returns true once after the dialog opens, to request keyboard focus.
    pub fn take_dialog_focus(&mut self) -> bool {
        std::mem::take(&mut self.downloads_tab.dialog_focus)
    }

    /// Returns the download waiting for confirmation for in-place editing.
    pub fn pending_download_mut(&mut self) -> Option<&mut DownloadPrompt> {
        self.downloads_tab.pending_download.as_mut()
    }

    /// Adds the confirmed download to the queue and starts it when capacity allows.
    ///
    /// A download started from the scan results also closes the scan dialog.
    pub fn start_pending_download(&mut self) {
        let Some(prompt) = self.downloads_tab.pending_download.take() else {
            return;
        };
        if prompt.is_resolving() {
            self.downloads_tab.pending_download = Some(prompt);
            return;
        }
        self.set_scan_modal_open(false);
        let destination = prompt.destination();
        self.dispatch(
            Box::new(QueueAndStartDownload::new(prompt.url, destination)),
            Some("status.capture_added"),
            None,
        );
    }

    /// Adds the confirmed download to the queue without starting it.
    ///
    /// A download added from the scan results also closes the scan dialog.
    pub fn add_pending_download(&mut self) {
        let Some(prompt) = self.downloads_tab.pending_download.take() else {
            return;
        };
        if prompt.is_resolving() {
            self.downloads_tab.pending_download = Some(prompt);
            return;
        }
        self.set_scan_modal_open(false);
        let destination = prompt.destination();
        self.dispatch(
            Box::new(QueueDownload::new(prompt.url, destination)),
            Some("status.capture_added"),
            None,
        );
    }

    /// Discards the pending download without touching the queue.
    pub fn cancel_pending_download(&mut self) {
        self.downloads_tab.pending_download = None;
    }

    /// Opens the native folder picker for the pending download only.
    pub fn choose_pending_folder(&mut self) {
        let Some(prompt) = self.downloads_tab.pending_download.as_ref() else {
            return;
        };
        let initial = prompt.directory.clone();
        self.downloads_tab.folder_picker.open(&initial);
    }

    /// Applies a folder chosen by the native picker to the pending download.
    fn apply_chosen_folder(&mut self) {
        let Some(directory) = self.downloads_tab.folder_picker.take_choice() else {
            return;
        };
        let Some(prompt) = self.downloads_tab.pending_download.as_mut() else {
            return;
        };
        prompt.set_directory(directory);
        if let Ok(available) = self.service.available_destination(&prompt.destination()) {
            prompt.set_destination_path(available);
        }
    }

    /// Runs the command behind one download action.
    fn perform_action(&mut self, action: DownloadAction) {
        let command: Box<dyn Command> = match action {
            DownloadAction::Start(id) => Box::new(StartDownload::new(id)),
            DownloadAction::Pause(id) => Box::new(PauseDownload::new(id)),
            DownloadAction::Resume(id) => Box::new(ResumeDownload::new(id)),
            DownloadAction::Cancel(id) => Box::new(CancelDownload::new(id)),
            DownloadAction::Retry(id) => Box::new(RetryAndStartDownload::new(id)),
            DownloadAction::Open(id) => Box::new(OpenDownload::new(id)),
            DownloadAction::Remove(id) => Box::new(RemoveDownload::new(id)),
        };
        self.dispatch(command, None, None);
    }

    /// Opens the dialog, resolves a free destination and starts the size probe.
    fn open_download_prompt(&mut self, mut prompt: DownloadPrompt) {
        self.resolve_destination(&mut prompt);
        prompt.set_resolving(true);
        let url = prompt.url.clone();
        self.downloads_tab.pending_download = Some(prompt);
        self.downloads_tab.dialog_focus = true;
        self.request_size_probe(url);
    }

    /// Opens a prompt whose source metadata is already known, without probing again.
    pub(crate) fn open_resolved_prompt(&mut self, mut prompt: DownloadPrompt) {
        self.resolve_destination(&mut prompt);
        self.downloads_tab.pending_download = Some(prompt);
        self.downloads_tab.dialog_focus = true;
    }

    /// Applies probed source metadata to the pending download.
    ///
    /// A probed name changes the destination, so the same resolution used when
    /// the dialog opened runs again and the dialog keeps showing the final name.
    pub(super) fn apply_probed_metadata(&mut self, url: &str, metadata: &SourceMetadata) {
        let Some(mut prompt) = self.downloads_tab.pending_download.take() else {
            return;
        };
        let service = Arc::clone(&self.service);
        prompt.apply_probed_metadata(url, metadata, move |destination| {
            service.available_destination(destination).ok()
        });
        self.downloads_tab.pending_download = Some(prompt);
    }

    /// Replaces the prompt destination with a free one when the disk is reachable.
    fn resolve_destination(&mut self, prompt: &mut DownloadPrompt) {
        match self.service.available_destination(&prompt.destination()) {
            Ok(destination) => prompt.set_destination_path(destination),
            Err(error) => self.show_toast(super::error_key(&error), ToastKind::Error),
        }
    }

    /// Probes the source metadata in the background so the dialog never blocks.
    fn request_size_probe(&self, url: String) {
        let service = std::sync::Arc::clone(&self.service);
        let sender = self.scan_sender.clone();
        std::thread::spawn(move || {
            // A failed probe still reports back so the dialog never stays in
            // the loading state; the shown values simply stay as they were.
            let metadata = service.probe_metadata(&url).unwrap_or_default();
            let _ = sender.send(BrowserMessage::SourceProbed { url, metadata });
        });
    }

    /// Polls download events and refreshes the list and transfer speeds.
    pub(super) fn poll_downloads(&mut self) {
        self.apply_chosen_folder();
        let mut refresh = false;
        let events: Vec<DomainEvent> = self.events.try_iter().collect();
        for event in events {
            refresh = true;
            match event {
                DomainEvent::DownloadCompleted { .. } => {
                    self.show_toast("downloads.state.completed", ToastKind::Success);
                }
                DomainEvent::DownloadFailed { .. } => {
                    self.show_toast("error.transport", ToastKind::Error);
                }
                _ => {}
            }
        }
        if refresh {
            if let Ok(downloads) = self.service.list_downloads() {
                self.downloads_tab.downloads = newest_first(downloads);
                let now = self.service.now();
                self.downloads_tab
                    .speeds
                    .update(&self.downloads_tab.downloads, now);
            }
        }
    }
}

/// Returns the downloads in the order shown by the downloads tab: newest first.
pub(super) fn newest_first(mut downloads: Vec<Download>) -> Vec<Download> {
    downloads.reverse();
    downloads
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    fn download(id: &str) -> Download {
        Download::new(
            DownloadId::new(id).expect("valid id"),
            "https://example.test/a.bin",
            PathBuf::from(format!("{id}.bin")),
        )
        .expect("valid download")
    }

    #[test]
    fn newest_download_is_listed_first() {
        let ordered = newest_first(vec![download("old"), download("new")]);

        assert_eq!(ordered[0].id().as_str(), "new");
        assert_eq!(ordered[1].id().as_str(), "old");
    }
}
