//! Pluggable agent harnesses (OpenCode, Claude Code, Codex, Pi, Oracle, Custom),
//! pre-baked harness layers, dotagents-grade HarnessMod composition & ablations,
//! auth resolution, and live ATIF streaming parsers.
//!
//! Resolve trusted mods on the host, outside the task sandbox:
//! ```
//! use tb_harnesses::{lookup, HarnessRunContext, ModResolveOptions, ModStack};
//! # fn run(layers: &[String]) -> anyhow::Result<()> {
//! let opts = ModResolveOptions::default();
//! let bundle = ModStack::parse(layers)?.resolve("opencode", &opts)?;
//! let ctx = HarnessRunContext {
//!     model: "~deepseek/deepseek-flash-latest".into(),
//!     config_root: Some(opts.config_root),
//!     config_files: bundle.files,
//!     env: bundle.env,
//!     ..Default::default()
//! };
//! let invocation = lookup("opencode")?.build_invocation(&ctx)?;
//! // Copy invocation.files to the sandbox. Stage bundle.secrets separately
//! // on tmpfs and inject its env only for the lifetime of the agent.
//! # Ok(())
//! # }
//! ```
//! For bind mounts use [`ResolvedModBundle::materialize`] instead of copying
//! every file. Keep the directory guard alive for the duration of the mount.

mod adapters;
pub mod auth;
pub mod layers;
pub mod mods;
pub mod parsers;
pub mod registry;

pub use auth::*;
pub use layers::*;
pub use mods::*;
pub use parsers::*;
pub use registry::*;
