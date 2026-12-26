use std::io;
use std::process::ExitCode;

use clap::Parser;
use detachd::cli::{self, Cli, Command};
use detachd::config::Config;
use detachd::daemon::{self, DaemonError};
use detachd::logging;
use detachd::paths::Paths;

fn main() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    let paths = Paths::from_env()?;
    let config = Config::load(&paths.config_file())?;
    logging::init(cli.log_level.unwrap_or(config.logging.level))
        .map_err(anyhow::Error::from_boxed)?;

    match cli.command {
        Command::Init => cli::init(&paths, &mut io::stdout().lock())?,
        Command::Run => match daemon::run(&paths) {
            Err(error @ DaemonError::AlreadyRunning) => {
                eprintln!("Error: {error}");
                return Ok(ExitCode::from(daemon::ALREADY_RUNNING_EXIT));
            }
            result => result?,
        },
    }
    Ok(ExitCode::SUCCESS)
}
