// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Command-line interface. Every command validates the configuration first; the TV logic arrives
//! in later pieces.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::config::Config;
use crate::exit::Exit;
use crate::paths::{self, StateDir};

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
    Pair {
        /// Keep the existing pairing and only re-pin the TV's public key (after a firmware update).
        #[arg(long)]
        repin: bool,
    },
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
    let config = match Config::load(&StateDir::new(&cli.dir)) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("wl-lgtv: {err:#}");
            return failure_exit(&cli.command);
        }
    };

    let name = match &cli.command {
        Command::Pair { .. } => "pair",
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
    };
    eprintln!(
        "wl-lgtv: `{name}` is not implemented yet (TV {}, MAC {})",
        config.host, config.mac
    );
    failure_exit(&cli.command)
}

/// The exit code for a failed command. `power start` must never fail: systemd skips `ExecStop`
/// for a unit whose start failed, which would leave the TV on after power-off (DESIGN.md §3).
fn failure_exit(command: &Command) -> Exit {
    if matches!(
        command,
        Command::Power {
            action: PowerAction::Start
        }
    ) {
        Exit::Ok
    } else {
        Exit::Error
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
        for args in [&["status"][..], &["power", "stop"], &["pair", "--repin"]] {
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
}
