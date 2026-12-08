//! Validates and executes commands against the shared context.

use std::sync::Arc;

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;

/// Executes UI intents through application use cases.
pub struct CommandDispatcher {
    context: Arc<CommandContext>,
}

impl CommandDispatcher {
    /// Builds a dispatcher around the composition-root context.
    pub fn new(context: Arc<CommandContext>) -> Self {
        Self { context }
    }

    /// Executes one command and returns its typed failure.
    pub fn dispatch(&self, command: &dyn Command) -> Result<(), ApplicationError> {
        tracing::debug!(command = command.id(), "dispatching command");
        command.execute(&self.context)
    }

    /// Executes an owned boxed command, useful for background threads.
    pub fn dispatch_boxed(&self, command: Box<dyn Command>) -> Result<(), ApplicationError> {
        self.dispatch(command.as_ref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::queue_download::QueueDownload;
    use crate::application::commands::test_support::fixture;
    use crate::domain::download::DownloadState;
    use std::path::PathBuf;

    #[test]
    fn dispatches_a_command() {
        let test = fixture();
        let context = Arc::new(test.context());
        let dispatcher = CommandDispatcher::new(context);
        let command = QueueDownload::new("https://example.test/a.bin", PathBuf::from("a.bin"));

        dispatcher.dispatch(&command).expect("dispatch");

        assert_eq!(
            test.service.list_downloads().expect("list")[0].state(),
            DownloadState::Queued
        );
    }
}
