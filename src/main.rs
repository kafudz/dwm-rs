#![deny(unsafe_code)]

use std::env;

use anyhow::Result;
use dwm_rs::{calendar, children, config::DEFAULT_CONFIG, menu, network, wm::Wm};
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();

    // Initialise logging before every mode (including --lock and the
    // popup children) and send it to stderr: the locker runs with
    // stdout discarded, so its warnings must not go to stdout.
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("dwm_rs=warn")),
        )
        .init();

    if args.iter().any(|arg| arg == "--version" || arg == "-V") {
        println!("dwm-rs {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    // The system popup's Lock action spawns this same executable as the
    // native screen locker.
    if args.first().map(String::as_str) == Some("--lock") {
        return dwm_rs::locker::run();
    }

    // The WM launches this same executable as a short-lived menu child. It
    // stays in-crate and needs no external dmenu binary.
    if let Some(invocation) = menu::parse_cli(&args) {
        return menu::run(invocation?);
    }
    // Same idea for the clock's month-calendar popup.
    if let Some(invocation) = calendar::parse_cli(&args) {
        return calendar::run(invocation?);
    }
    // Network (with Bluetooth), volume and battery (with brightness and power) each get their own popup.
    if let Some(parsed) = network::parse_cli(&args) {
        let (mode, invocation) = parsed?;
        return network::run(mode, invocation);
    }
    if !args.is_empty() {
        eprintln!("ignoring unknown dwm-rs arguments: {}", args.join(" "));
    }

    // Start the shared pidfd-based reaper and register direct children left
    // behind by an in-place restart. Do this before launching anything else.
    children::adopt_inherited_children()?;

    let mut wm = Wm::new(&DEFAULT_CONFIG)?;
    wm.run()
}
