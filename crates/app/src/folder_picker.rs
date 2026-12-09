//! Native folder selection driven off the UI thread.
//!
//! The OS dialog blocks until the user answers, so it runs in a background
//! thread. The view model polls [`FolderPicker::take_choice`] without blocking.

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, TryRecvError};

/// Runs one native folder dialog at a time and reports the user's choice.
#[derive(Debug, Default)]
pub struct FolderPicker {
    pending: Option<Receiver<Option<PathBuf>>>,
}

impl FolderPicker {
    /// Creates an idle picker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the native folder dialog starting at `initial`.
    pub fn open(&mut self, initial: &Path) {
        if self.pending.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let initial = initial.to_path_buf();
        std::thread::spawn(move || {
            let choice = rfd::FileDialog::new().set_directory(initial).pick_folder();
            let _ = sender.send(choice);
        });
        self.pending = Some(receiver);
    }

    /// Returns true while the native dialog is waiting for a choice.
    pub fn is_open(&self) -> bool {
        self.pending.is_some()
    }

    /// Returns the chosen folder once the dialog closes.
    ///
    /// Returns `None` while the dialog is open and after the user cancels, so
    /// callers keep their previous path unchanged on cancellation.
    pub fn take_choice(&mut self) -> Option<PathBuf> {
        let receiver = self.pending.as_ref()?;
        match receiver.try_recv() {
            Ok(choice) => {
                self.pending = None;
                choice
            }
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => {
                self.pending = None;
                None
            }
        }
    }
}
