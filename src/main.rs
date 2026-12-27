use std::io;

use clap::Parser;
use detachd::cli::{self, Cli, Command};
use detachd::config::Config;
use detachd::logging;
use detachd::paths::Paths;

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let paths = Paths::from_env()?;
    let config = Config::load(&paths.config_file())?;
    logging::init(cli.log_level.unwrap_or(config.logging.level))
        .map_err(anyhow::Error::from_boxed)?;

    match cli.command {
        Command::Init => cli::init(&paths, &mut io::stdout().lock())?,
    }
    Ok(())
}
