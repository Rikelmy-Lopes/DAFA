//! Infrastructure adapters for configuration, logging, i18n, files, network and system services.

mod backup;
pub mod catalog;
pub mod config_repository;
pub mod download_repository;
pub mod logger;
pub mod parallel_transport;
pub mod paths;
mod progress_throttle;
pub mod segment_progress;
pub mod storage;
pub mod system;
pub mod system_opener;
pub mod transport;

// Parallel transport internal modules
mod bandwidth;
mod fallback;
mod http_headers;
mod probe;
mod retry;
mod segment;
mod segment_utils;
