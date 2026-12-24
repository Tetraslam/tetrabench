//! Local, read-only OpenCode session discovery and Harbor task drafting.
mod db;
pub mod drafter;
pub mod inspector;
mod sanitize;
pub mod scanner;

pub use drafter::{DraftOptions, DraftedTask, draft_task};
pub use inspector::inspect_session;
pub use scanner::{MineScanFilter, scan_sessions};
pub use tb_core::{MineSessionDetail, MineSessionSummary};

#[cfg(test)]
mod tests;
