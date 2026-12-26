//! OpenTUI terminal cockpit (`tb tui`) with live matrix, Retina Kitty charts,
//! streaming trajectory tail, and side-by-side diff view.

mod app;
mod charts;
mod client;
mod labels;
pub mod launch;
mod views;

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct TuiOptions {
    pub daemon_url: String,
    /// The directory containing the run directories, not the data root.
    pub runs_dir: PathBuf,
    pub offline: bool,
    /// Takes precedence over both disk and HTTP.
    pub demo: bool,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            daemon_url: "http://127.0.0.1:4740".into(),
            runs_dir: tb_core::TbConfig::default().runs_dir(),
            offline: false,
            demo: false,
        }
    }
}

/// OpenTUI owns a thread-affine event loop. Leave the caller's Tokio runtime
/// free to serve HTTP and receive SSE even on a single-threaded executor.
pub async fn run_tui(opts: TuiOptions) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || app::run(opts)).await?
}
