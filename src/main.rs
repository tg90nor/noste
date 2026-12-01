//! Nøste entry point.
//!
//! See `docs/PLAN.md` and `docs/ARCHITECTURE.md` for the big picture.
//!
//! M0 (this milestone) opens a host window with server-side decorations and
//! shows a black frame, scaling it for the host's fractional scale, with
//! resize and (start-up / runtime fullscreen) toggling. No game, no Xwayland,
//! no listeners yet — those arrive from M1 onwards.

mod cli;
mod core;
mod geometry;
mod host;
mod launch;
mod render;
mod server;

use anyhow::Context;
use tracing_subscriber::EnvFilter;

fn main() -> anyhow::Result<()> {
    // Use RUST_LOG-style filtering, default to `info`.
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let resolved = cli::Resolved::parse().context("parsing command-line arguments")?;
    host::run(resolved)
}
