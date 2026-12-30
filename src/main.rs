use std::{io, process::ExitCode};

use clap::Parser;
use detachd::{
    adapters::systemd::Systemd,
    cli::{self, Cli, Command, NotifyCommand, ServiceCommand},
    config::Config,
    daemon::{self, DaemonError},
    logging, notify,
    paths::Paths,
    service::{self, Health},
};

fn main() -> anyhow::Result<ExitCode> {
    let cli = Cli::parse();
    let paths = Paths::from_env()?;
    let config = match Config::load(&paths.config_file()) {
        Err(error) if cli.command.requires_config() => return Err(error.into()),
        loaded => loaded.unwrap_or_default(),
    };
    logging::init(cli.log_level.unwrap_or(config.logging.level))
        .map_err(anyhow::Error::from_boxed)?;

    if cli.command.launches_service() {
        daemon::ensure_unprivileged()?;
    }

    let out = &mut io::stdout().lock();
    let systemd = Systemd::new(paths.config_home());
    match cli.command {
        Command::Init => cli::init(&paths, out)?,
        Command::Run => match daemon::run(&paths, config.telegram.as_ref()) {
            Err(error @ DaemonError::AlreadyRunning) => {
                eprintln!("Error: {error}");
                return Ok(ExitCode::from(daemon::ALREADY_RUNNING_EXIT));
            }
            result => result?,
        },
        Command::Status => {
            let executable = service::current_executable()?;
            let health = service::status(&paths, &systemd, &executable, out)?;
            cli::claude_status(|name| std::env::var_os(name), &executable, out)?;
            return Ok(match health {
                Health::Running => ExitCode::SUCCESS,
                Health::NotRunning => ExitCode::from(service::NOT_RUNNING_EXIT),
                Health::Broken => ExitCode::FAILURE,
            });
        }
        Command::Start => service::start(&paths, &systemd, out)?,
        Command::Stop => service::stop(&paths, &systemd, out)?,
        Command::Restart => service::restart(&paths, &systemd, out)?,
        Command::Service(ServiceCommand::Install) => {
            let executable = service::current_executable()?;
            service::install(&paths, &systemd, &executable, out)?;
        }
        Command::Service(ServiceCommand::Remove) => service::remove(&systemd, out)?,
        Command::Project(command) => cli::project(&paths, command, out)?,
        Command::Session(command) => cli::sessions(&paths, command, out)?,
        Command::Notify(NotifyCommand::On { project }) => {
            cli::notify_preference(&paths, true, project, out)?
        }
        Command::Notify(NotifyCommand::Off { project }) => {
            cli::notify_preference(&paths, false, project, out)?
        }
        Command::Notify(NotifyCommand::Test) => notify::test(
            config.telegram.as_ref(),
            &paths.config_file(),
            &paths.telegram_token_file(),
            out,
        )?,
        Command::Hooks(command) => {
            let executable = service::current_executable()?;
            cli::hooks(command, |name| std::env::var_os(name), &executable, out)?;
        }
        Command::Hook { agent } => {
            let project_dir = std::env::var_os("CLAUDE_PROJECT_DIR");
            if let Err(error) = cli::hook(&paths, agent, io::stdin().lock(), project_dir) {
                // One line: the agent shows it to the user.
                eprintln!("detachd hook: {:#}", anyhow::Error::from(error));
                return Ok(ExitCode::FAILURE);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}
