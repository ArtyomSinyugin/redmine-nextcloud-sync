#![forbid(unsafe_code)]

use std::path::PathBuf;

use clap::Parser;
use redmine_nextcloud_sync::config::Config;

#[derive(Debug, Parser)]
#[command(version, about)]
struct Cli {
    /// Path to the service configuration file.
    #[arg(long, default_value = "/etc/redmine-nextcloud-sync/config.toml")]
    config: PathBuf,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let config = Config::load(&cli.config)?;
    config.validate_runtime()?;
    println!("configuration is valid");
    Ok(())
}
