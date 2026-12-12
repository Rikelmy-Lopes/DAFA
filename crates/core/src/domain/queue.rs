//! Queue membership, ordering and concurrency limits.

use crate::domain::download::DownloadId;
use crate::domain::errors::DomainError;

/// Largest number of simultaneous downloads the application allows.
///
/// The limit is a resource policy: each slot runs on its own worker thread.
pub const MAX_CONCURRENT_DOWNLOADS: usize = 32;

/// Ordered membership of downloads and the global concurrency limit.
#[derive(Debug, Clone)]
pub struct Queue {
    order: Vec<DownloadId>,
    max_concurrent: usize,
}

impl Queue {
    /// Creates an empty queue with the given concurrency limit.
    pub fn new(max_concurrent: usize) -> Result<Self, DomainError> {
        if max_concurrent == 0 {
            return Err(DomainError::ZeroConcurrency);
        }
        if max_concurrent > MAX_CONCURRENT_DOWNLOADS {
            return Err(DomainError::ConcurrencyTooLarge {
                maximum: MAX_CONCURRENT_DOWNLOADS,
            });
        }
        Ok(Self {
            order: Vec::new(),
            max_concurrent,
        })
    }

    /// Returns the configured concurrency limit.
    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent
    }

    /// Updates the concurrency limit.
    pub fn set_max_concurrent(&mut self, max_concurrent: usize) -> Result<(), DomainError> {
        if max_concurrent == 0 {
            return Err(DomainError::ZeroConcurrency);
        }
        if max_concurrent > MAX_CONCURRENT_DOWNLOADS {
            return Err(DomainError::ConcurrencyTooLarge {
                maximum: MAX_CONCURRENT_DOWNLOADS,
            });
        }
        self.max_concurrent = max_concurrent;
        Ok(())
    }

    /// Appends a download to the end of the queue.
    pub fn enqueue(&mut self, id: DownloadId) {
        if !self.contains(&id) {
            self.order.push(id);
        }
    }

    /// Removes a download from the queue.
    pub fn remove(&mut self, id: &DownloadId) -> Result<(), DomainError> {
        let position = self
            .order
            .iter()
            .position(|candidate| candidate == id)
            .ok_or(DomainError::NotQueued)?;
        self.order.remove(position);
        Ok(())
    }

    /// Returns true when the identifier belongs to the queue.
    pub fn contains(&self, id: &DownloadId) -> bool {
        self.order.contains(id)
    }

    /// Returns the identifiers in queue order.
    pub fn order(&self) -> &[DownloadId] {
        &self.order
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn queue() -> Queue {
        Queue::new(2).expect("valid limit")
    }

    fn id(value: &str) -> DownloadId {
        DownloadId::new(value).expect("valid id")
    }

    #[test]
    fn enqueue_preserves_order_without_duplicates() {
        let mut queue = queue();
        queue.enqueue(id("a"));
        queue.enqueue(id("b"));
        queue.enqueue(id("a"));

        assert_eq!(queue.order(), &[id("a"), id("b")]);
    }

    #[test]
    fn remove_rejects_unknown_member() {
        let mut queue = queue();

        assert!(queue.remove(&id("missing")).is_err());
    }

    #[test]
    fn concurrency_limit_must_be_positive() {
        assert!(Queue::new(0).is_err());

        let mut queue = queue();
        assert!(queue.set_max_concurrent(0).is_err());
    }

    #[test]
    fn concurrency_above_maximum_is_rejected() {
        assert!(Queue::new(MAX_CONCURRENT_DOWNLOADS + 1).is_err());

        let mut queue = queue();
        assert!(queue
            .set_max_concurrent(MAX_CONCURRENT_DOWNLOADS + 1)
            .is_err());
    }

    #[test]
    fn maximum_concurrency_is_accepted() {
        let queue = Queue::new(MAX_CONCURRENT_DOWNLOADS).expect("maximum is valid");

        assert_eq!(queue.max_concurrent(), MAX_CONCURRENT_DOWNLOADS);
    }
}
