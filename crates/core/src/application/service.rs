//! Download use cases: queueing, lifecycle transitions and transfer orchestration.

mod extension;
mod helpers;
mod lifecycle;
mod model;
mod orchestration;
mod persistence;
mod shutdown;
mod theme;
mod transfer;

pub use model::{DownloadService, ServicePorts};
pub use theme::prefers_dark;
