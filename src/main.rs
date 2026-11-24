#![deny(unsafe_code)]

use anyhow::Result;
use dwm_rs::{config::DEFAULT_CONFIG, wm::Wm};
use tracing_subscriber::EnvFilter;

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("dwm_rs=warn")),
        )
        .init();

    let mut wm = Wm::new(&DEFAULT_CONFIG)?;
    wm.run()
}
