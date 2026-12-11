//! Screen state, command dispatch and event polling.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use dafa_core::{
    ApplicationError, Command, CommandDispatcher, Config, DiscoveredFile, DomainEvent, Download,
    DownloadId, DownloadService, FileLink, ScanFilter, SourceMetadata, TranslationProvider,
};
use eframe::egui;

use crate::download_prompt::DownloadPrompt;
use crate::folder_picker::FolderPicker;
use crate::speed::SpeedTracker;

mod browser;
mod downloads;
mod settings;

const TOAST_LIFETIME: Duration = Duration::from_secs(4);

/// Command whose queued duplicates are collapsed to the newest slider value.
const COALESCED_COMMAND_ID: &str = "settings.apply_download_speed";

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
    SourceProbed {
        url: String,
        metadata: SourceMetadata,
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
    Start(DownloadId),
    Pause(DownloadId),
    Resume(DownloadId),
    Cancel(DownloadId),
    Retry(DownloadId),
    Open(DownloadId),
    Remove(DownloadId),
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

/// One command queued for the ordered worker.
struct CommandRequest {
    command: Box<dyn Command>,
    success_key: Option<&'static str>,
    config: Option<Config>,
}

/// Runs commands in arrival order on one thread.
///
/// Consecutive speed-limit requests collapse to the newest value, so dragging
/// the settings slider never floods the queue.
fn run_command_worker(
    dispatcher: Arc<CommandDispatcher>,
    outcomes: Sender<CommandOutcome>,
    requests: Receiver<CommandRequest>,
) {
    let mut pending = None;
    loop {
        let request = match next_request(&requests, &mut pending) {
            Some(request) => request,
            None => return,
        };
        let result = dispatcher.dispatch_boxed(request.command);
        let _ = outcomes.send(CommandOutcome {
            success_key: request.success_key,
            result,
            config: request.config,
        });
    }
}

/// Returns the next request, collapsing consecutive speed-limit previews.
fn next_request(
    requests: &Receiver<CommandRequest>,
    pending: &mut Option<CommandRequest>,
) -> Option<CommandRequest> {
    let first = match pending.take() {
        Some(request) => request,
        None => requests.recv().ok()?,
    };
    if first.command.id() != COALESCED_COMMAND_ID {
        return Some(first);
    }
    let mut latest = first;
    loop {
        match requests.try_recv() {
            Ok(next) if next.command.id() == COALESCED_COMMAND_ID => latest = next,
            Ok(next) => {
                *pending = Some(next);
                return Some(latest);
            }
            Err(TryRecvError::Empty) | Err(TryRecvError::Disconnected) => return Some(latest),
        }
    }
}

/// Mutable state for the downloads tab.
struct DownloadsTab {
    downloads: Vec<Download>,
    speeds: SpeedTracker,
    pending_download: Option<DownloadPrompt>,
    confirmation: Option<DownloadAction>,
    open_menu: Option<DownloadId>,
    dialog_focus: bool,
    folder_picker: FolderPicker,
}

/// Mutable state for the browser tab.
struct BrowserTab {
    scan_results: Vec<FileLink>,
    scan_filter: ScanFilter,
    scan_filter_open: bool,
    scan_modal_open: bool,
    browser_input: String,
    current_url: String,
    browser_commands: Vec<BrowserCommand>,
    webview_failed: bool,
    webview_loading: bool,
    manual_dialog_open: bool,
    manual_url: String,
    manual_lookup_pending: bool,
    manual_dialog_focus: bool,
    manual_request: u64,
}

/// All mutable interface state.
pub struct ViewModel {
    screen: Screen,
    service: Arc<DownloadService>,
    catalog: Arc<dyn TranslationProvider>,
    locale: String,
    downloads_tab: DownloadsTab,
    browser_tab: BrowserTab,
    current_config: Config,
    draft_config: Config,
    downloads_dir: PathBuf,
    events: Receiver<DomainEvent>,
    outcomes: Receiver<CommandOutcome>,
    command_sender: Sender<CommandRequest>,
    scan_sender: Sender<BrowserMessage>,
    scan_receiver: Receiver<BrowserMessage>,
    toast: Option<Toast>,
    context: egui::Context,
}

/// Starts the ordered command worker; a spawn failure leaves commands unqueued.
fn start_command_worker(
    dispatcher: Arc<CommandDispatcher>,
    outcomes: Sender<CommandOutcome>,
    requests: Receiver<CommandRequest>,
) {
    let spawned = std::thread::Builder::new()
        .name("commands".to_owned())
        .spawn(move || run_command_worker(dispatcher, outcomes, requests));
    if let Err(error) = spawned {
        tracing::error!(error = %error, "could not start the command worker");
    }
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
        let (command_sender, command_receiver) = mpsc::channel();
        start_command_worker(Arc::clone(&dispatcher), outcome_sender, command_receiver);
        let (scan_sender, scan_receiver) = mpsc::channel();
        let initial = downloads::newest_first(service.list_downloads().unwrap_or_default());
        let speeds = SpeedTracker::new(&initial, service.now());
        let downloads_tab = DownloadsTab {
            downloads: initial,
            speeds,
            pending_download: None,
            confirmation: None,
            open_menu: None,
            dialog_focus: false,
            folder_picker: FolderPicker::new(),
        };
        let browser_tab = BrowserTab {
            scan_results: Vec::new(),
            scan_filter: ScanFilter::defaults(),
            scan_filter_open: false,
            scan_modal_open: false,
            browser_input: String::new(),
            current_url: String::new(),
            browser_commands: Vec::new(),
            webview_failed: false,
            webview_loading: false,
            manual_dialog_open: false,
            manual_url: String::new(),
            manual_lookup_pending: false,
            manual_dialog_focus: false,
            manual_request: 0,
        };
        Self {
            screen: Screen::Downloads,
            service,
            catalog,
            locale: config.locale.clone(),
            downloads_tab,
            browser_tab,
            current_config: config.clone(),
            draft_config: config,
            downloads_dir,
            events,
            outcomes,
            command_sender,
            scan_sender,
            scan_receiver,
            toast: None,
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
        &self.downloads_tab.downloads
    }

    /// Returns the measured transfer rate for one download.
    pub fn speed(&self, download: &Download) -> f64 {
        self.downloads_tab.speeds.rate(download.id())
    }

    /// Returns the current time from the service clock.
    pub fn now(&self) -> SystemTime {
        self.service.now()
    }

    /// Returns and clears the transient message.
    pub fn toast(&self) -> Option<&Toast> {
        self.toast.as_ref()
    }

    /// Stops transfers and persists state before the process exits.
    pub fn shutdown(&self) -> Result<(), ApplicationError> {
        self.service.shutdown()
    }

    /// Polls events, command outcomes and browser messages.
    pub fn poll(&mut self) {
        self.poll_downloads();
        self.poll_outcomes();
        self.poll_browser();
        self.expire_toast();
        self.context
            .request_repaint_after(Duration::from_millis(150));
    }

    /// Applies finished command outcomes and updates the applied configuration.
    fn poll_outcomes(&mut self) {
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
    }

    /// Drops a transient message once it has lived long enough.
    fn expire_toast(&mut self) {
        if let Some(toast) = &self.toast {
            if toast.shown_at.elapsed() > TOAST_LIFETIME {
                self.toast = None;
            }
        }
    }

    /// Queues a command for the ordered worker.
    fn dispatch(
        &mut self,
        command: Box<dyn Command>,
        success_key: Option<&'static str>,
        config: Option<Config>,
    ) {
        let request = CommandRequest {
            command,
            success_key,
            config,
        };
        if let Err(error) = self.command_sender.send(request) {
            tracing::error!(error = %error, "could not queue a command");
        }
    }

    /// Shows one transient message.
    fn show_toast(&mut self, key: &str, kind: ToastKind) {
        self.toast = Some(Toast {
            key: key.to_owned(),
            kind,
            shown_at: Instant::now(),
        });
    }
}

/// Maps an application error to its catalog key.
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
    use dafa_core::CommandContext;

    struct LabelCommand(&'static str);

    impl Command for LabelCommand {
        fn id(&self) -> &'static str {
            self.0
        }

        fn execute(&self, _context: &CommandContext) -> Result<(), ApplicationError> {
            Ok(())
        }
    }

    fn request(id: &'static str) -> CommandRequest {
        labelled(id, None)
    }

    fn labelled(id: &'static str, success_key: Option<&'static str>) -> CommandRequest {
        CommandRequest {
            command: Box::new(LabelCommand(id)),
            success_key,
            config: None,
        }
    }

    #[test]
    fn consecutive_speed_previews_collapse_to_the_newest_value() {
        let (sender, receiver) = mpsc::channel();
        sender
            .send(labelled(COALESCED_COMMAND_ID, Some("first")))
            .expect("first");
        sender
            .send(labelled(COALESCED_COMMAND_ID, Some("second")))
            .expect("second");
        sender
            .send(labelled(COALESCED_COMMAND_ID, Some("third")))
            .expect("third");
        sender.send(request("download.pause")).expect("other");
        drop(sender);
        let mut pending = None;

        let first = next_request(&receiver, &mut pending).expect("first request");
        let second = next_request(&receiver, &mut pending).expect("second request");
        let third = next_request(&receiver, &mut pending);

        assert_eq!(first.command.id(), COALESCED_COMMAND_ID);
        assert_eq!(first.success_key, Some("third"));
        assert_eq!(second.command.id(), "download.pause");
        assert!(
            third.is_none(),
            "the receiver is closed after the other command"
        );
    }

    #[test]
    fn commands_keep_their_order_around_a_coalesced_preview() {
        let (sender, receiver) = mpsc::channel();
        sender.send(request("download.start")).expect("start");
        sender
            .send(request(COALESCED_COMMAND_ID))
            .expect("first preview");
        sender
            .send(request(COALESCED_COMMAND_ID))
            .expect("second preview");
        sender.send(request("download.pause")).expect("pause");
        drop(sender);
        let mut pending = None;

        let ids: Vec<_> = std::iter::from_fn(|| next_request(&receiver, &mut pending))
            .map(|request| request.command.id())
            .collect();

        assert_eq!(
            ids,
            vec!["download.start", COALESCED_COMMAND_ID, "download.pause"]
        );
    }
}
