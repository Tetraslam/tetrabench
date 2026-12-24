//! Pluggable sandbox execution engines: local-ns (btrfs/unshare), native Docker,
//! detached Modal fan-out, SSH/exe.dev, JSON-RPC plugins, and Harbor compat bridge.

pub mod docker;
pub mod local_ns;
pub mod modal;
pub mod plugin;
mod registry;
pub mod ssh;
pub mod traits;

pub use docker::DockerEngine;
pub use local_ns::LocalNsEngine;
pub use modal::{
    ModalBatch, ModalCli, ModalEngine, ModalHarness, ModalPull, ModalRunState, ModalStatus,
    ModalSubmission, ModalTrial,
};
pub use plugin::PluginEngine;
pub use registry::*;
pub use ssh::SshEngine;
pub use traits::*;
