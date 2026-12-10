//! Download use cases: queueing, configuration, lifecycle, metadata and
//! transfer orchestration.

mod commit;
mod configuration;
mod extension;
mod helpers;
mod lifecycle;
mod metadata;
mod model;
mod orchestration;
mod persistence;
mod shutdown;
mod theme;
mod transfer;

pub use model::{DownloadService, ServicePorts};
pub use theme::prefers_dark;
