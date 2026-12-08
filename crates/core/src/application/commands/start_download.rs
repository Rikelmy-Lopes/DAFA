//! Command that starts a queued download.

use crate::application::commands::{Command, CommandContext};
use crate::application::errors::ApplicationError;
use crate::domain::download::DownloadId;

/// Starts one queued download.
pub struct StartDownload {
    id: DownloadId,
}

impl StartDownload {
    /// Creates the command for a known download.
    pub fn new(id: DownloadId) -> Self {
        Self { id }
    }
}

impl Command for StartDownload {
    fn id(&self) -> &'static str {
        "download.start"
    }

    fn execute(&self, context: &CommandContext) -> Result<(), ApplicationError> {
        context.downloads.start(&self.id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::application::commands::test_support::{
        fixture, fixture_with, FailingTransport, GatedTransport,
    };
    use crate::application::config::Config;
    use crate::application::errors::ApplicationError;
    use crate::application::events::DomainEvent;
    use crate::domain::download::DownloadState;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Barrier};

    #[test]
    fn completes_a_transfer() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let command = StartDownload::new(id.clone());

        command.execute(&test.context()).expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[0].state(), DownloadState::Completed);
        assert_eq!(downloads[0].downloaded(), 10);
    }

    #[test]
    fn starts_a_second_download_after_the_first_completes() {
        let test = fixture();
        let first = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");
        let second = test
            .service
            .queue_download("https://example.test/b.bin", PathBuf::from("b.bin"))
            .expect("queued");
        StartDownload::new(first)
            .execute(&test.context())
            .expect("first");

        assert!(StartDownload::new(second).execute(&test.context()).is_ok());
    }

    #[test]
    fn rejects_a_start_when_the_concurrency_limit_is_reached() {
        let entered = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let transport = Arc::new(GatedTransport::new(entered.clone(), release.clone()));
        let test = fixture_with(
            transport,
            Config {
                max_concurrent_downloads: 1,
                ..Config::default()
            },
        );
        let first = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("first");
        let second = test
            .service
            .queue_download("https://example.test/b.bin", PathBuf::from("b.bin"))
            .expect("second");
        let context = test.context();
        let worker = std::thread::spawn(move || {
            StartDownload::new(first).execute(&context).expect("first");
        });

        entered.wait();
        let result = StartDownload::new(second).execute(&test.context());

        assert!(matches!(
            result,
            Err(ApplicationError::ConcurrencyLimitReached)
        ));
        release.wait();
        worker.join().expect("join");
    }

    #[test]
    fn marks_a_failed_transfer_and_preserves_the_error() {
        let test = fixture_with(Arc::new(FailingTransport), Config::default());
        let id = test
            .service
            .queue_download("https://example.test/a.bin", PathBuf::from("a.bin"))
            .expect("queued");

        StartDownload::new(id.clone())
            .execute(&test.context())
            .expect("start");

        let download = &test.service.list_downloads().expect("list")[0];
        assert_eq!(download.state(), DownloadState::Failed);
        assert_eq!(download.last_error(), Some("server returned status 404"));
        assert!(test.drain().iter().any(|event| matches!(
            event,
            DomainEvent::DownloadFailed { id: failed, message }
                if failed == &id && message == "server returned status 404"
        )));
    }

    #[test]
    fn completed_transfer_uses_the_detected_extension() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/image", PathBuf::from("image.img"))
            .expect("queued");

        StartDownload::new(id)
            .execute(&test.context())
            .expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(
            downloads[0].destination(),
            std::path::Path::new("image.jpg")
        );
    }

    #[test]
    fn completed_transfer_keeps_a_confirmed_extension() {
        let test = fixture();
        let id = test
            .service
            .queue_download("https://example.test/archive", PathBuf::from("archive.rar"))
            .expect("queued");

        StartDownload::new(id)
            .execute(&test.context())
            .expect("execute");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(
            downloads[0].destination(),
            std::path::Path::new("archive.rar")
        );
    }

    #[test]
    fn extension_correction_avoids_a_tracked_destination() {
        let test = fixture();
        let first = test
            .service
            .queue_download("https://example.test/first", PathBuf::from("file.jpg"))
            .expect("first");
        StartDownload::new(first)
            .execute(&test.context())
            .expect("first");

        let second = test
            .service
            .queue_download("https://example.test/second", PathBuf::from("file.bin"))
            .expect("second");
        StartDownload::new(second)
            .execute(&test.context())
            .expect("second");

        let downloads = test.service.list_downloads().expect("list");
        assert_eq!(downloads[0].destination(), Path::new("file.jpg"));
        assert_eq!(downloads[1].destination(), Path::new("file-1.jpg"));
    }
}
