//! System clock and UUID identifier adapters.

use std::time::SystemTime;

use crate::application::ports::{Clock, IdGenerator};
use crate::domain::download::DownloadId;

/// Reads the operating system clock.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// Generates version 4 UUID download identifiers.
#[derive(Debug, Clone, Copy, Default)]
pub struct UuidIdGenerator;

impl IdGenerator for UuidIdGenerator {
    fn next_download_id(&self) -> DownloadId {
        DownloadId::from_generated(uuid::Uuid::new_v4().to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_ids_are_unique() {
        let generator = UuidIdGenerator;
        assert_ne!(generator.next_download_id(), generator.next_download_id());
    }

    #[test]
    fn clock_returns_a_time_after_the_epoch() {
        assert!(SystemClock.now() > SystemTime::UNIX_EPOCH);
    }
}
