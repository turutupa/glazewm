//! `glazewm-notifications`: a notifications viewer for `GlazeWM`, opened
//! as a scratchpad.
#![cfg_attr(not(windows), allow(dead_code))]
#![cfg_attr(windows, windows_subsystem = "windows")]

mod badges;
mod classify;
mod demo;
mod ipc;
mod model;
mod panel;
mod settings;
mod themes;
mod view;
#[cfg(windows)]
mod win;

use clap::Parser;

/// Command-line arguments.
#[derive(Debug, Parser)]
#[command(
  name = "glazewm-notifications",
  about = "Notifications viewer for GlazeWM."
)]
pub struct Args {
  /// Theme to use instead of the saved one (ID or name, e.g. `nord`).
  #[arg(long)]
  pub theme: Option<String>,

  /// Show fake notifications instead of the system's.
  #[arg(long)]
  pub demo: bool,
}

#[cfg(windows)]
fn main() -> anyhow::Result<()> {
  tracing_subscriber::fmt()
    .with_env_filter(
      tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
    )
    .init();

  win::app::run(&Args::parse())
}

#[cfg(not(windows))]
fn main() {
  let _ = Args::parse();
  eprintln!("glazewm-notifications is only supported on Windows.");
  std::process::exit(1);
}
