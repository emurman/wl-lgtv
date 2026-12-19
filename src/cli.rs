// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Command-line interface. Every command loads and validates the configuration first.

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use clap::{Parser, Subcommand};

use crate::addr::Lookup;
use crate::config::Config;
use crate::exit::Exit;
use crate::ops;
use crate::paths::{self, StateDir};
use crate::session;
use crate::tv::TvError;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Power an LG webOS TV on and off with your Wayland desktop"
)]
pub struct Cli {
    /// Directory holding config.toml and the program's state.
    #[arg(long, global = true, env = "WL_LGTV_DIR", default_value = paths::DEFAULT_DIR)]
    pub dir: PathBuf,

    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Pair with the TV: accept the prompt that appears on its screen.
    Pair,
    /// Print the TV's power state.
    Status,
    /// Wake the TV and turn its screen on.
    On,
    /// Put the TV into standby.
    Off,
    /// Turn the TV's screen off but leave the TV on.
    ScreenOff,
    /// Follow the desktop's screen power state (run by the user unit).
    Session,
    /// Boot and shutdown hooks (run by the system unit).
    Power {
        #[command(subcommand)]
        action: PowerAction,
    },
}

#[derive(Debug, Clone, Copy, Subcommand)]
pub enum PowerAction {
    /// Turn the TV on at boot.
    Start,
    /// Turn the TV off at power-off; a reboot leaves it on.
    Stop,
}

pub fn run() -> ExitCode {
    match Cli::try_parse() {
        Ok(cli) => execute(&cli).into(),
        // --help and --version arrive as "errors" with exit code 0.
        Err(err) if err.exit_code() == 0 => {
            let _ = err.print();
            Exit::Ok.into()
        }
        // clap would exit 2 on its own, which here means "TV unreachable".
        Err(err) => {
            let _ = err.print();
            Exit::Error.into()
        }
    }
}

fn execute(cli: &Cli) -> Exit {
    let dir = StateDir::new(&cli.dir);
    let result = Config::load(&dir).and_then(|config| run_command(&cli.command, &dir, &config));
    match result {
        Ok(()) => Exit::Ok,
        Err(err) => {
            eprintln!("wl-lgtv: {err:#}");
            failure_exit(&cli.command, &err)
        }
    }
}

fn run_command(command: &Command, dir: &StateDir, config: &Config) -> anyhow::Result<()> {
    let output = match command {
        Command::Pair => ops::pair(dir, config, within(ops::PAIR_BUDGET))?,
        Command::Status => ops::status(dir, config, within(ops::STATUS_BUDGET))?,
        Command::On => ops::on(dir, config, within(ops::ON_BUDGET))?.to_string(),
        Command::Off => {
            ops::off(dir, config, within(ops::OFF_BUDGET), Lookup::Resolve)?.to_string()
        }
        Command::ScreenOff => {
            ops::screen_off(dir, config, within(ops::SCREEN_OFF_BUDGET))?.to_string()
        }
        Command::Session => return session::run(dir, config),
        other => anyhow::bail!("`{}` is not implemented yet", name(other)),
    };
    println!("{output}");
    Ok(())
}

fn within(budget: Duration) -> Instant {
    Instant::now() + budget
}

fn name(command: &Command) -> &'static str {
    match command {
        Command::Pair => "pair",
        Command::Status => "status",
        Command::On => "on",
        Command::Off => "off",
        Command::ScreenOff => "screen-off",
        Command::Session => "session",
        Command::Power {
            action: PowerAction::Start,
        } => "power start",
        Command::Power {
            action: PowerAction::Stop,
        } => "power stop",
    }
}

/// The exit code for a failed command: 2 unreachable, 3 not paired, 1 anything else, as upstream.
/// `power start` must never fail: systemd skips `ExecStop` for a unit whose start failed, which
/// would leave the TV on after power-off (DESIGN.md §3).
fn failure_exit(command: &Command, err: &anyhow::Error) -> Exit {
    if matches!(
        command,
        Command::Power {
            action: PowerAction::Start
        }
    ) {
        return Exit::Ok;
    }
    match err.downcast_ref::<TvError>() {
        // Worth retrying later: the network, or a TV that is asleep or still starting up.
        Some(
            TvError::Unreachable(_) | TvError::TimedOut | TvError::Asleep | TvError::NotReady(_),
        ) => Exit::Unreachable,
        Some(TvError::NotPaired) => Exit::NotPaired,
        _ => Exit::Error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    fn cli(dir: &std::path::Path, args: &[&str]) -> Cli {
        Cli::parse_from(
            ["wl-lgtv", "--dir", dir.to_str().unwrap()]
                .iter()
                .chain(args),
        )
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn power_start_never_fails_other_commands_do() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(execute(&cli(dir.path(), &["power", "start"])), Exit::Ok);
        for args in [&["status"][..], &["power", "stop"], &["pair"]] {
            assert_eq!(execute(&cli(dir.path(), args)), Exit::Error, "{args:?}");
        }
    }

    #[test]
    fn dir_flag_overrides_default() {
        // The default is only observable when WL_LGTV_DIR is unset, as in a clean environment.
        if std::env::var_os("WL_LGTV_DIR").is_none() {
            let cli = Cli::parse_from(["wl-lgtv", "status"]);
            assert_eq!(cli.dir, PathBuf::from(paths::DEFAULT_DIR));
        }
        assert_eq!(
            Cli::parse_from(["wl-lgtv", "--dir", "/x", "status"]).dir,
            PathBuf::from("/x")
        );
    }

    #[test]
    fn tv_errors_map_to_upstreams_exit_codes() {
        let status = Command::Status;
        let exit = |err: TvError| failure_exit(&status, &anyhow::Error::new(err).context("status"));
        assert_eq!(exit(TvError::Unreachable("x".into())), Exit::Unreachable);
        assert_eq!(exit(TvError::TimedOut), Exit::Unreachable);
        assert_eq!(exit(TvError::Asleep), Exit::Unreachable);
        assert_eq!(exit(TvError::NotReady("x".into())), Exit::Unreachable);
        assert_eq!(exit(TvError::NotPaired), Exit::NotPaired);
        assert_eq!(exit(TvError::PromptUnanswered), Exit::Error);
        assert_eq!(exit(TvError::Tls("bad signature".into())), Exit::Error);
        let pin = crate::tv::CertPin([0; 32]);
        assert_eq!(
            exit(TvError::KeyChanged {
                pinned: pin,
                seen: pin
            }),
            Exit::Error
        );
        let power_start = Command::Power {
            action: PowerAction::Start,
        };
        assert_eq!(
            failure_exit(&power_start, &TvError::TimedOut.into()),
            Exit::Ok
        );
    }
}
