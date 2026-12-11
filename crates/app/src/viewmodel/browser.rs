//! Browser tab state and webview messages.

use std::sync::mpsc::Sender;
use std::sync::Arc;

use dafa_core::{
    normalize_url, propose_files, ApplicationError, FileLink, FileType, ScanFilter, SourceMetadata,
};

use crate::download_prompt::DownloadPrompt;

use super::{BrowserCommand, BrowserMessage, ToastKind, ViewModel};

impl ViewModel {
    /// Returns the browser address field.
    pub fn browser_input_mut(&mut self) -> &mut String {
        &mut self.browser_tab.browser_input
    }

    /// Returns the last loaded page URL.
    pub fn current_url(&self) -> &str {
        &self.browser_tab.current_url
    }

    /// Returns proposed files from the last scan.
    pub fn scan_results(&self) -> &[FileLink] {
        &self.browser_tab.scan_results
    }

    /// Returns the current file-type filter.
    pub fn scan_filter(&self) -> &ScanFilter {
        &self.browser_tab.scan_filter
    }

    /// Returns true when the filter panel is visible.
    pub fn scan_filter_open(&self) -> bool {
        self.browser_tab.scan_filter_open
    }

    /// Shows or hides the file-type filter panel.
    pub fn toggle_scan_filter(&mut self) {
        self.browser_tab.scan_filter_open = !self.browser_tab.scan_filter_open;
    }

    /// Enables or disables one file type and refreshes the results.
    pub fn set_file_type_enabled(&mut self, file_type: FileType, enabled: bool) {
        self.browser_tab.scan_filter.set(file_type, enabled);
        self.apply_scan_filter();
    }

    /// Enables or disables every file type at once.
    pub fn set_all_file_types(&mut self, enabled: bool) {
        self.browser_tab.scan_filter.set_all(enabled);
        self.apply_scan_filter();
    }

    /// Returns true when the scan modal is visible.
    pub fn scan_modal_open(&self) -> bool {
        self.browser_tab.scan_modal_open
    }

    /// Shows or hides the scan results modal.
    pub fn set_scan_modal_open(&mut self, open: bool) {
        self.browser_tab.scan_modal_open = open;
        if !open {
            self.browser_tab.scan_filter_open = false;
        }
    }

    /// Opens the scan modal and asks the page for a fresh list.
    pub fn toggle_scan_modal(&mut self) {
        self.browser_tab.scan_modal_open = !self.browser_tab.scan_modal_open;
        if self.browser_tab.scan_modal_open {
            self.rescan_page();
        } else {
            self.browser_tab.scan_filter_open = false;
        }
    }

    /// Asks the page to report files for the active filter.
    pub fn rescan_page(&mut self) {
        let types = self.browser_tab.scan_filter.enabled_keys();
        self.browser_tab
            .browser_commands
            .push(BrowserCommand::Rescan(types));
    }

    fn apply_scan_filter(&mut self) {
        self.browser_tab
            .scan_results
            .retain(|link| self.browser_tab.scan_filter.is_enabled(link.file_type));
        self.rescan_page();
    }

    /// Returns the sender used by the webview for page messages.
    pub fn browser_sender(&self) -> Sender<BrowserMessage> {
        self.scan_sender.clone()
    }

    /// Returns true when the native webview could not start.
    pub fn webview_failed(&self) -> bool {
        self.browser_tab.webview_failed
    }

    /// Returns true when the webview is currently loading a page.
    pub fn webview_loading(&self) -> bool {
        self.browser_tab.webview_loading
    }

    /// Records a webview startup failure and shows feedback.
    pub fn report_webview_failure(&mut self) {
        self.browser_tab.webview_failed = true;
        self.show_toast("browser.webview_unavailable", ToastKind::Error);
    }

    /// Records a navigation failure and shows feedback.
    pub fn report_navigation_failure(&mut self) {
        self.show_toast("browser.navigation_failed", ToastKind::Error);
    }

    /// Queues a navigation intent for the native webview.
    pub fn navigate(&mut self) {
        let Some(url) = normalize_url(&self.browser_tab.browser_input) else {
            return;
        };
        self.browser_tab.browser_input = url.clone();
        self.browser_tab.current_url = url.clone();
        self.browser_tab
            .browser_commands
            .push(BrowserCommand::Navigate(url));
    }

    /// Queues a back navigation.
    pub fn go_back(&mut self) {
        self.browser_tab.browser_commands.push(BrowserCommand::Back);
    }

    /// Queues a forward navigation.
    pub fn go_forward(&mut self) {
        self.browser_tab
            .browser_commands
            .push(BrowserCommand::Forward);
    }

    /// Queues a reload.
    pub fn reload(&mut self) {
        self.browser_tab
            .browser_commands
            .push(BrowserCommand::Reload);
    }

    /// Sends keyboard focus back to the egui window.
    pub fn focus_parent(&mut self) {
        self.browser_tab
            .browser_commands
            .push(BrowserCommand::FocusParent);
    }

    /// Takes pending browser intents.
    pub fn take_browser_commands(&mut self) -> Vec<BrowserCommand> {
        std::mem::take(&mut self.browser_tab.browser_commands)
    }

    /// Opens the manual URL dialog with an empty field.
    pub fn open_manual_dialog(&mut self) {
        self.browser_tab.manual_request = self.browser_tab.manual_request.wrapping_add(1);
        self.browser_tab.manual_url.clear();
        self.browser_tab.manual_lookup_pending = false;
        self.browser_tab.manual_dialog_open = true;
        self.browser_tab.manual_dialog_focus = true;
    }

    /// Returns true when the manual URL dialog is visible.
    pub fn manual_dialog_open(&self) -> bool {
        self.browser_tab.manual_dialog_open
    }

    /// Returns the URL field of the manual dialog.
    pub fn manual_url_mut(&mut self) -> &mut String {
        &mut self.browser_tab.manual_url
    }

    /// Returns true while the entered URL is being inspected.
    pub fn manual_lookup_pending(&self) -> bool {
        self.browser_tab.manual_lookup_pending
    }

    /// Returns true once after the manual dialog opens, to request keyboard focus.
    pub fn take_manual_dialog_focus(&mut self) -> bool {
        std::mem::take(&mut self.browser_tab.manual_dialog_focus)
    }

    /// Closes the manual dialog without inspecting the URL.
    pub fn cancel_manual_dialog(&mut self) {
        self.browser_tab.manual_request = self.browser_tab.manual_request.wrapping_add(1);
        self.browser_tab.manual_dialog_open = false;
        self.browser_tab.manual_lookup_pending = false;
    }

    /// Validates the entered URL and inspects its metadata in the background.
    pub fn submit_manual_url(&mut self) {
        if self.browser_tab.manual_lookup_pending {
            return;
        }
        let Some(url) = normalize_url(&self.browser_tab.manual_url) else {
            self.show_toast("error.invalid_url", ToastKind::Error);
            return;
        };
        self.browser_tab.manual_lookup_pending = true;
        self.browser_tab.manual_request = self.browser_tab.manual_request.wrapping_add(1);
        let request = self.browser_tab.manual_request;
        let service = Arc::clone(&self.service);
        let sender = self.scan_sender.clone();
        std::thread::spawn(move || {
            let result = service.probe_metadata(&url);
            let _ = sender.send(BrowserMessage::ManualProbed {
                request,
                url,
                result,
            });
        });
    }

    /// Closes the URL dialog and opens the confirmation dialog from the lookup.
    fn finish_manual_lookup(&mut self, url: String, metadata: SourceMetadata) {
        self.browser_tab.manual_dialog_open = false;
        let prompt = DownloadPrompt::from_source(url, &metadata, &self.downloads_dir);
        self.open_resolved_prompt(prompt);
    }

    /// Polls messages from the webview and applies them to browser state.
    pub(super) fn poll_browser(&mut self) {
        let messages: Vec<BrowserMessage> = self.scan_receiver.try_iter().collect();
        for message in messages {
            match message {
                BrowserMessage::LoadStarted => {
                    self.browser_tab.webview_loading = true;
                }
                BrowserMessage::Loaded(url) => {
                    self.browser_tab.webview_loading = false;
                    self.browser_tab.current_url = url.clone();
                    self.browser_tab.browser_input = url;
                }
                BrowserMessage::Scan(files) => {
                    self.browser_tab.scan_results =
                        propose_files(files, &self.browser_tab.scan_filter);
                    self.show_toast("status.scan_complete", ToastKind::Success);
                }
                BrowserMessage::DownloadRequested(url) => {
                    self.download_url(url);
                }
                BrowserMessage::SourceProbed { url, metadata } => {
                    if let Some(prompt) = self.downloads_tab.pending_download.as_mut() {
                        prompt.apply_probed_metadata(&url, &metadata);
                    }
                }
                BrowserMessage::ManualProbed {
                    request,
                    url,
                    result,
                } => {
                    if request != self.browser_tab.manual_request
                        || !self.browser_tab.manual_dialog_open
                    {
                        continue;
                    }
                    self.browser_tab.manual_lookup_pending = false;
                    match result {
                        Ok(metadata) => self.finish_manual_lookup(url, metadata),
                        Err(error) => match error {
                            ApplicationError::InvalidUrl(_)
                            | ApplicationError::UnsupportedScheme(_) => {
                                self.show_toast(super::error_key(&error), ToastKind::Error);
                            }
                            _ => self.finish_manual_lookup(url, SourceMetadata::default()),
                        },
                    }
                }
            }
        }
    }
}
