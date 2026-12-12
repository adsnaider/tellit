//! Standalone local Markdown preview CLI and HTTP server (`tellit-md`).
//!
//! Parses CLI arguments with [`Cli`] and runs an `axum` server via [`server::start_server`] that
//! serves a single local Markdown document, safely scoped sibling assets, browser heartbeat
//! auto-shutdown, and the Leptos WebAssembly frontend.
//!
//! # Examples
//!
//! ```
//! use clap::Parser;
//! use tellit_md::Cli;
//!
//! let cli = Cli::try_parse_from(["tellit-md", "README.md", "--port", "5050", "--no-open"])?;
//! assert_eq!(cli.port, Some(5050));
//! assert!(cli.no_open);
//! assert!(!cli.keep_alive);
//! # Ok::<(), clap::Error>(())
//! ```

extern crate alloc;

pub mod server;

use alloc::string::String;
use std::path::PathBuf;

use clap::Parser;

pub use server::{
    DEFAULT_HOST, DEFAULT_PORT, MAX_FILE_BYTES, RunningServer, ServerConfig, ServerError,
    ShutdownHandle, ValidatedTarget, is_external_bind_addr, start_server, validate_target_file,
    wait_for_shutdown_signal,
};

/// Command-line arguments accepted by the `tellit-md` binary.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "tellit-md",
    version,
    about = "Local Markdown viewer with live reload and Mermaid rendering"
)]
pub struct Cli {
    /// Path to the Markdown file to preview.
    pub file: PathBuf,
    /// Preferred TCP port (increments automatically if busy).
    #[arg(long)]
    pub port: Option<u16>,
    /// Bind host address or hostname.
    #[arg(long)]
    pub host: Option<String>,
    /// Do not open the browser automatically after starting.
    #[arg(long)]
    pub no_open: bool,
    /// Keep the server running after all browser tabs disconnect.
    #[arg(long)]
    pub keep_alive: bool,
}
