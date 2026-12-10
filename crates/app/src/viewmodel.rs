//! Screen state, command dispatch and event polling.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use dafa_core::{
    normalize_url, propose_files, suggest_file_name, ApplicationError, ApplyDownloadSpeed,
    CancelDownload, Command, CommandDispatcher, Config, DiscoveredFile, DomainEvent, Download,
    DownloadId, DownloadService, FileLink, FileType, OpenDownload, PauseDownload,
    QueueAndStartDownload, QueueDownload, RemoveDownload, ResumeDownload, RetryDownload,
    SaveSettings, ScanFilter, SourceMetadata, StartDownload, TranslationProvider, SPEED_PRESETS,
};
use eframe::egui;

use crate::download_prompt::DownloadPrompt;
use crate::folder_picker::FolderPicker;
use crate::speed::SpeedTracker;

const TOAST_LIFETIME: Duration = Duration::from_secs(4);

/// Screens reachable from the top navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    Browser,
    Downloads,
    Settings,
}

/// Browser intents applied to the native webview.
#[derive(Debug, Clone)]
pub enum BrowserCommand {
    Navigate(String),
    Back,
    Forward,
    Reload,
    Rescan(Vec<String>),
    FocusParent,
}

/// Messages from the webview callbacks.
#[derive(Debug, Clone)]
pub enum BrowserMessage {
    Scan(Vec<DiscoveredFile>),
    DownloadRequested(String),
    SizeProbed {
        url: String,
        size: u64,
    },
    ManualProbed {
        request: u64,
        url: String,
        result: Result<SourceMetadata, ApplicationError>,
    },
    Loaded(String),
    LoadStarted,
}

/// Actions available on one download.
#[derive(Debug, Clone)]
pub enum DownloadAction {
    // Reachable through the command layer; not exposed in the row overflow menu.
    #[allow(dead_code)]
    Start(DownloadId),
    Pause(DownloadId),
    Resume(DownloadId),
    Cancel(DownloadId),
    Retry(DownloadId),
    Open(DownloadId),
    Remove(DownloadId),
}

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

/// Message severity for transient feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    Success,
    Error,
}

/// One transient message shown in the navigation bar.
#[derive(Debug, Clone)]
pub struct Toast {
    pub key: String,
    pub kind: ToastKind,
    shown_at: Instant,
}

struct CommandOutcome {
    success_key: Option<&'static str>,
    result: Result<(), ApplicationError>,
    config: Option<Config>,
}

/// All mutable interface state.
pub struct ViewModel {
    screen: Screen,
    service: Arc<DownloadService>,
    dispatcher: Arc<CommandDispatcher>,
    catalog: Arc<dyn TranslationProvider>,
    locale: String,
    downloads: Vec<Download>,
    current_config: Config,
    draft_config: Config,
    downloads_dir: PathBuf,
    events: Receiver<DomainEvent>,
    outcomes: Receiver<CommandOutcome>,
    outcome_sender: Sender<CommandOutcome>,
    scan_sender: Sender<BrowserMessage>,
    scan_receiver: Receiver<BrowserMessage>,
    scan_results: Vec<FileLink>,
    scan_filter: ScanFilter,
    scan_filter_open: bool,
    scan_modal_open: bool,
    browser_input: String,
    current_url: String,
    browser_commands: Vec<BrowserCommand>,
    pending_download: Option<DownloadPrompt>,
    manual_dialog_open: bool,
    manual_url: String,
    manual_lookup_pending: bool,
    manual_dialog_focus: bool,
    manual_request: u64,
    folder_picker: FolderPicker,
    dialog_focus: bool,
    confirmation: Option<DownloadAction>,
    toast: Option<Toast>,
    webview_failed: bool,
    webview_loading: bool,
    open_menu: Option<DownloadId>,
    speeds: SpeedTracker,
    context: egui::Context,
}

impl ViewModel {
    /// Creates the view model and drains initial state.
    pub fn new(
        context: egui::Context,
        service: Arc<DownloadService>,
        dispatcher: Arc<CommandDispatcher>,
        catalog: Arc<dyn TranslationProvider>,
        config: Config,
        downloads_dir: PathBuf,
        events: Receiver<DomainEvent>,
    ) -> Self {
        let (outcome_sender, outcomes) = mpsc::channel();
        let (scan_sender, scan_receiver) = mpsc::channel();
        let downloads = newest_first(service.list_downloads().unwrap_or_default());
        let speeds = SpeedTracker::new(&downloads, service.now());
        Self {
            screen: Screen::Downloads,
            service,
            dispatcher,
            catalog,
            locale: config.locale.clone(),
            downloads,
            current_config: config.clone(),
            draft_config: config,
            downloads_dir,
            events,
            outcomes,
            outcome_sender,
            scan_sender,
            scan_receiver,
            scan_results: Vec::new(),
            scan_filter: ScanFilter::defaults(),
            scan_filter_open: false,
            scan_modal_open: false,
            browser_input: String::new(),
            current_url: String::new(),
            browser_commands: Vec::new(),
            pending_download: None,
            manual_dialog_open: false,
            manual_url: String::new(),
            manual_lookup_pending: false,
            manual_dialog_focus: false,
            manual_request: 0,
            folder_picker: FolderPicker::new(),
            dialog_focus: false,
            confirmation: None,
            toast: None,
            webview_failed: false,
            webview_loading: false,
            open_menu: None,
            speeds,
            context,
        }
    }

    /// Translate a catalog key for the selected locale.
    pub fn t(&self, key: &str) -> String {
        self.catalog.translate(&self.locale, key)
    }

    /// Returns the active screen.
    pub fn screen(&self) -> Screen {
        self.screen
    }

    /// Switches screens.
    pub fn set_screen(&mut self, screen: Screen) {
        self.screen = screen;
    }

    /// Returns the current downloads snapshot.
    pub fn downloads(&self) -> &[Download] {
        &self.downloads
    }

    /// Returns the measured transfer rate for one download.
    pub fn speed(&self, download: &Download) -> f64 {
        self.speeds.rate(download.id())
    }

    /// Returns the current time from the service clock.
    pub fn now(&self) -> SystemTime {
        self.service.now()
    }

    /// Returns the configuration being edited.
    pub fn draft_config(&self) -> &Config {
        &self.draft_config
    }

    /// Returns the configuration being edited.
    pub fn draft_config_mut(&mut self) -> &mut Config {
        &mut self.draft_config
    }

    /// Returns the configuration currently applied.
    pub fn current_config(&self) -> &Config {
        &self.current_config
    }

    /// Returns the browser address field.
    pub fn browser_input_mut(&mut self) -> &mut String {
        &mut self.browser_input
    }

    /// Returns the last loaded page URL.
    pub fn current_url(&self) -> &str {
        &self.current_url
    }

    /// Returns proposed files from the last scan.
    pub fn scan_results(&self) -> &[FileLink] {
        &self.scan_results
    }

    /// Returns the current file-type filter.
    pub fn scan_filter(&self) -> &ScanFilter {
        &self.scan_filter
    }

    /// Returns true when the filter panel is visible.
    pub fn scan_filter_open(&self) -> bool {
        self.scan_filter_open
    }

    /// Shows or hides the file-type filter panel.
    pub fn toggle_scan_filter(&mut self) {
        self.scan_filter_open = !self.scan_filter_open;
    }

    /// Enables or disables one file type and refreshes the results.
    pub fn set_file_type_enabled(&mut self, file_type: FileType, enabled: bool) {
        self.scan_filter.set(file_type, enabled);
        self.apply_scan_filter();
    }

    /// Enables or disables every file type at once.
    pub fn set_all_file_types(&mut self, enabled: bool) {
        self.scan_filter.set_all(enabled);
        self.apply_scan_filter();
    }

    /// Returns true when the scan modal is visible.
    pub fn scan_modal_open(&self) -> bool {
        self.scan_modal_open
    }

    /// Shows or hides the scan results modal.
    pub fn set_scan_modal_open(&mut self, open: bool) {
        self.scan_modal_open = open;
        if !open {
            self.scan_filter_open = false;
        }
    }

    /// Opens the scan modal and asks the page for a fresh list.
    pub fn toggle_scan_modal(&mut self) {
        self.scan_modal_open = !self.scan_modal_open;
        if self.scan_modal_open {
            self.rescan_page();
        } else {
            self.scan_filter_open = false;
        }
    }

    /// Asks the page to report files for the active filter.
    pub fn rescan_page(&mut self) {
        let types = self.scan_filter.enabled_keys();
        self.browser_commands.push(BrowserCommand::Rescan(types));
    }

    fn apply_scan_filter(&mut self) {
        self.scan_results
            .retain(|link| self.scan_filter.is_enabled(link.file_type));
        self.rescan_page();
    }

    /// Returns the active confirmation, if any.
    pub fn confirmation(&self) -> Option<&DownloadAction> {
        self.confirmation.as_ref()
    }

    /// Returns and clears the transient message.
    pub fn toast(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    /// Returns the sender used by the webview for page messages.
    pub fn browser_sender(&self) -> Sender<BrowserMessage> {
        self.scan_sender.clone()
    }

    /// Returns true when the native webview could not start.
    pub fn webview_failed(&self) -> bool {
        self.webview_failed
    }

    /// Returns true when the webview is currently loading a page.
    pub fn webview_loading(&self) -> bool {
        self.webview_loading
    }

    /// Records a webview startup failure and shows feedback.
    pub fn report_webview_failure(&mut self) {
        self.webview_failed = true;
        self.show_toast("browser.webview_unavailable", ToastKind::Error);
    }

    /// Records a navigation failure and shows feedback.
    pub fn report_navigation_failure(&mut self) {
        self.show_toast("browser.navigation_failed", ToastKind::Error);
    }

    /// Queues a navigation intent for the native webview.
    pub fn navigate(&mut self) {
        let Some(url) = normalize_url(&self.browser_input) else {
            return;
        };
        self.browser_input = url.clone();
        self.current_url = url.clone();
        self.browser_commands.push(BrowserCommand::Navigate(url));
    }

    /// Queues a back navigation.
    pub fn go_back(&mut self) {
        self.browser_commands.push(BrowserCommand::Back);
    }

    /// Queues a forward navigation.
    pub fn go_forward(&mut self) {
        self.browser_commands.push(BrowserCommand::Forward);
    }

    /// Queues a reload.
    pub fn reload(&mut self) {
        self.browser_commands.push(BrowserCommand::Reload);
    }

    /// Sends keyboard focus back to the egui window.
    pub fn focus_parent(&mut self) {
        self.browser_commands.push(BrowserCommand::FocusParent);
    }

    /// Takes pending browser intents.
    pub fn take_browser_commands(&mut self) -> Vec<BrowserCommand> {
        std::mem::take(&mut self.browser_commands)
    }

    /// Returns true when the download confirmation dialog is visible.
    pub fn download_dialog_open(&self) -> bool {
        self.pending_download.is_some()
    }

    /// Opens the manual URL dialog with an empty field.
    pub fn open_manual_dialog(&mut self) {
        self.manual_request = self.manual_request.wrapping_add(1);
        self.manual_url.clear();
        self.manual_lookup_pending = false;
        self.manual_dialog_open = true;
        self.manual_dialog_focus = true;
    }

    /// Returns true when the manual URL dialog is visible.
    pub fn manual_dialog_open(&self) -> bool {
        self.manual_dialog_open
    }

    /// Returns the URL field of the manual dialog.
    pub fn manual_url_mut(&mut self) -> &mut String {
        &mut self.manual_url
    }

    /// Returns true while the entered URL is being inspected.
    pub fn manual_lookup_pending(&self) -> bool {
        self.manual_lookup_pending
    }

    /// Returns true once after the manual dialog opens, to request keyboard focus.
    pub fn take_manual_dialog_focus(&mut self) -> bool {
        std::mem::take(&mut self.manual_dialog_focus)
    }

    /// Closes the manual dialog without inspecting the URL.
    pub fn cancel_manual_dialog(&mut self) {
        self.manual_request = self.manual_request.wrapping_add(1);
        self.manual_dialog_open = false;
        self.manual_lookup_pending = false;
    }

    /// Validates the entered URL and inspects its metadata in the background.
    pub fn submit_manual_url(&mut self) {
        if self.manual_lookup_pending {
            return;
        }
        let Some(url) = normalize_url(&self.manual_url) else {
            self.show_toast("error.invalid_url", ToastKind::Error);
            return;
        };
        self.manual_lookup_pending = true;
        self.manual_request = self.manual_request.wrapping_add(1);
        let request = self.manual_request;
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

    /// Opens the confirmation dialog for one captured download URL.
    pub fn download_url(&mut self, url: String) {
        let file_name = suggest_file_name(&url);
        let prompt = DownloadPrompt::new(url, file_name, None, &self.downloads_dir);
        self.open_download_prompt(prompt);
    }

    /// Closes the URL dialog and opens the confirmation dialog from the lookup.
    fn finish_manual_lookup(&mut self, url: String, metadata: SourceMetadata) {
        self.manual_dialog_open = false;
        let prompt = DownloadPrompt::from_source(url, &metadata, &self.downloads_dir);
        self.open_resolved_prompt(prompt);
    }

    /// Opens the dialog, resolves a free destination and starts the size probe.
    fn open_download_prompt(&mut self, mut prompt: DownloadPrompt) {
        self.resolve_destination(&mut prompt);
        let url = prompt.url.clone();
        self.pending_download = Some(prompt);
        self.dialog_focus = true;
        self.request_size_probe(url);
    }

    /// Opens a prompt whose source metadata is already known, without probing again.
    fn open_resolved_prompt(&mut self, mut prompt: DownloadPrompt) {
        self.resolve_destination(&mut prompt);
        self.pending_download = Some(prompt);
        self.dialog_focus = true;
    }

    /// Replaces the prompt destination with a free one when the disk is reachable.
    fn resolve_destination(&mut self, prompt: &mut DownloadPrompt) {
        match self.service.available_destination(&prompt.destination()) {
            Ok(destination) => prompt.set_destination_path(destination),
            Err(error) => self.show_toast(error_key(&error), ToastKind::Error),
        }
    }

    /// Probes the source size in the background so the dialog never blocks.
    fn request_size_probe(&self, url: String) {
        let service = Arc::clone(&self.service);
        let sender = self.scan_sender.clone();
        std::thread::spawn(move || {
            if let Ok(metadata) = service.probe_metadata(&url) {
                if let Some(size) = metadata.size_bytes {
                    let _ = sender.send(BrowserMessage::SizeProbed { url, size });
                }
            }
        });
    }

    /// Returns true once after the dialog opens, to request keyboard focus.
    pub fn take_dialog_focus(&mut self) -> bool {
        std::mem::take(&mut self.dialog_focus)
    }

    /// Returns the download waiting for confirmation for in-place editing.
    pub fn pending_download_mut(&mut self) -> Option<&mut DownloadPrompt> {
        self.pending_download.as_mut()
    }

    /// Adds the confirmed download to the queue and starts it when capacity allows.
    ///
    /// A download started from the scan results also closes the scan dialog.
    pub fn start_pending_download(&mut self) {
        let Some(prompt) = self.pending_download.take() else {
            return;
        };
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
        let Some(prompt) = self.pending_download.take() else {
            return;
        };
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
        self.pending_download = None;
    }

    /// Opens the native folder picker for the pending download only.
    pub fn choose_pending_folder(&mut self) {
        let Some(prompt) = self.pending_download.as_ref() else {
            return;
        };
        let initial = prompt.directory.clone();
        self.folder_picker.open(&initial);
    }

    /// Applies a folder chosen by the native picker to the pending download.
    fn apply_chosen_folder(&mut self) {
        let Some(directory) = self.folder_picker.take_choice() else {
            return;
        };
        let Some(prompt) = self.pending_download.as_mut() else {
            return;
        };
        prompt.set_directory(directory);
        if let Ok(available) = self.service.available_destination(&prompt.destination()) {
            prompt.set_destination_path(available);
        }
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
            self.confirmation = Some(action);
        } else {
            self.perform_action(action);
        }
    }

    /// Confirms the pending action.
    pub fn confirm_action(&mut self) {
        if let Some(action) = self.confirmation.take() {
            self.perform_action(action);
        }
    }

    /// Dismisses the pending confirmation.
    pub fn dismiss_confirmation(&mut self) {
        self.confirmation = None;
    }

    /// Returns the id of the download whose action menu is open, if any.
    pub fn download_menu_open(&self) -> Option<DownloadId> {
        self.open_menu.clone()
    }

    /// Opens the action menu for one download.
    pub fn open_download_menu(&mut self, id: DownloadId) {
        self.open_menu = Some(id);
    }

    /// Closes the download action menu.
    pub fn close_download_menu(&mut self) {
        self.open_menu = None;
    }

    /// Saves the edited configuration.
    pub fn save_settings(&mut self) {
        let config = self.draft_config.clone();
        self.dispatch(
            Box::new(SaveSettings::new(config.clone())),
            Some("settings.saved"),
            Some(config),
        );
    }

    /// Applies a speed-limit preset to the draft and to running transfers now.
    pub fn set_draft_speed_limit(&mut self, preset: usize) {
        let Some(&bytes_per_second) = SPEED_PRESETS.get(preset) else {
            return;
        };
        self.draft_config.download_speed_limit = bytes_per_second;
        self.dispatch(
            Box::new(ApplyDownloadSpeed::new(bytes_per_second)),
            None,
            None,
        );
    }

    /// Resets the draft to the applied configuration and reverts an unsaved
    /// speed preview so the running transfers match the saved configuration.
    pub fn reset_draft(&mut self) {
        let preview = self.draft_config.download_speed_limit;
        self.draft_config = self.current_config.clone();
        if preview != self.current_config.download_speed_limit {
            let saved = self.current_config.download_speed_limit;
            self.dispatch(Box::new(ApplyDownloadSpeed::new(saved)), None, None);
        }
    }

    /// Stops transfers and persists state before the process exits.
    pub fn shutdown(&self) -> Result<(), ApplicationError> {
        self.service.shutdown()
    }

    /// Polls events, command outcomes and browser messages.
    pub fn poll(&mut self) {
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
                self.downloads = newest_first(downloads);
                let now = self.service.now();
                self.speeds.update(&self.downloads, now);
            }
        }
        let outcomes: Vec<CommandOutcome> = self.outcomes.try_iter().collect();
        for outcome in outcomes {
            match outcome.result {
                Ok(()) => {
                    if let Some(config) = outcome.config {
                        self.current_config = config;
                        self.locale = self.current_config.locale.clone();
                    }
                    if let Some(key) = outcome.success_key {
                        self.show_toast(key, ToastKind::Success);
                    }
                }
                Err(error) => {
                    tracing::error!(error = %error, "command failed");
                    let key = error_key(&error);
                    self.show_toast(key, ToastKind::Error);
                }
            }
        }
        let messages: Vec<BrowserMessage> = self.scan_receiver.try_iter().collect();
        for message in messages {
            match message {
                BrowserMessage::LoadStarted => {
                    self.webview_loading = true;
                }
                BrowserMessage::Loaded(url) => {
                    self.webview_loading = false;
                    self.current_url = url.clone();
                    self.browser_input = url;
                }
                BrowserMessage::Scan(files) => {
                    self.scan_results = propose_files(files, &self.scan_filter);
                    self.show_toast("status.scan_complete", ToastKind::Success);
                }
                BrowserMessage::DownloadRequested(url) => {
                    self.download_url(url);
                }
                BrowserMessage::SizeProbed { url, size } => {
                    if let Some(prompt) = self.pending_download.as_mut() {
                        prompt.apply_probed_size(&url, size);
                    }
                }
                BrowserMessage::ManualProbed {
                    request,
                    url,
                    result,
                } => {
                    if request != self.manual_request || !self.manual_dialog_open {
                        continue;
                    }
                    self.manual_lookup_pending = false;
                    match result {
                        Ok(metadata) => self.finish_manual_lookup(url, metadata),
                        Err(error) => match error {
                            ApplicationError::InvalidUrl(_)
                            | ApplicationError::UnsupportedScheme(_) => {
                                self.show_toast(error_key(&error), ToastKind::Error);
                            }
                            _ => self.finish_manual_lookup(url, SourceMetadata::default()),
                        },
                    }
                }
            }
        }
        if let Some(toast) = &self.toast {
            if toast.shown_at.elapsed() > TOAST_LIFETIME {
                self.toast = None;
            }
        }
        self.context
            .request_repaint_after(Duration::from_millis(150));
    }

    fn perform_action(&mut self, action: DownloadAction) {
        let command: Box<dyn Command> = match action {
            DownloadAction::Start(id) => Box::new(StartDownload::new(id)),
            DownloadAction::Pause(id) => Box::new(PauseDownload::new(id)),
            DownloadAction::Resume(id) => Box::new(ResumeDownload::new(id)),
            DownloadAction::Cancel(id) => Box::new(CancelDownload::new(id)),
            DownloadAction::Retry(id) => Box::new(RetryDownload::new(id)),
            DownloadAction::Open(id) => Box::new(OpenDownload::new(id)),
            DownloadAction::Remove(id) => Box::new(RemoveDownload::new(id)),
        };
        self.dispatch(command, None, None);
    }

    fn dispatch(
        &mut self,
        command: Box<dyn Command>,
        success_key: Option<&'static str>,
        config: Option<Config>,
    ) {
        let dispatcher = self.dispatcher.clone();
        let sender = self.outcome_sender.clone();
        std::thread::spawn(move || {
            let result = dispatcher.dispatch_boxed(command);
            let _ = sender.send(CommandOutcome {
                success_key,
                result,
                config,
            });
        });
    }

    fn show_toast(&mut self, key: &str, kind: ToastKind) {
        self.toast = Some(Toast {
            key: key.to_owned(),
            kind,
            shown_at: Instant::now(),
        });
    }
}

/// Returns the downloads in the order shown by the downloads tab: newest first.
fn newest_first(mut downloads: Vec<Download>) -> Vec<Download> {
    downloads.reverse();
    downloads
}

fn error_key(error: &ApplicationError) -> &'static str {
    match error {
        ApplicationError::DownloadNotFound => "error.download_not_found",
        ApplicationError::DownloadNotCompleted => "error.download_not_completed",
        ApplicationError::InvalidUrl(_) => "error.invalid_url",
        ApplicationError::UnsupportedScheme(_) => "error.unsupported_scheme",
        ApplicationError::PreviousTransferStillRunning => "error.transfer_still_running",
        ApplicationError::Domain(_) => "error.invalid_transition",
        ApplicationError::Open(_) => "error.open",
        ApplicationError::Transport(_) => "error.transport",
        ApplicationError::Storage(_) => "error.storage",
        ApplicationError::Config(_) => "error.config",
        ApplicationError::LockPoisoned => "error.lock",
        ApplicationError::ShuttingDown => "error.shutting_down",
        ApplicationError::UnknownLocale(_) => "error.unknown_locale",
    }
}

/// Returns the display name for a download destination.
pub fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "download".to_owned())
}

#[cfg(test)]
mod tests {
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
