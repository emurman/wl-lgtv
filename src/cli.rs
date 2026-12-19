// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Command-line interface. Every command validates the configuration first; the TV logic arrives
//! in later pieces.

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

use crate::config::{self, Config};
use crate::exit::Exit;

#[derive(Debug, Parser)]
#[command(
    version,
    about = "Power an LG webOS TV on and off with your Wayland desktop"
)]
pub struct Cli {
    /// Directory holding config.toml and the program's state.
    #[arg(long, global = true, env = "WL_LGTV_DIR", default_value = config::DEFAULT_DIR)]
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
    let cli = Cli::parse();
    execute(&cli).into()
}

fn execute(cli: &Cli) -> Exit {
    let config = match Config::load(&cli.dir) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("wl-lgtv: {err:#}");
            return config_failure(&cli.command);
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
    not_implemented(&cli.command)
}

/// `power start` must never fail: systemd skips `ExecStop` for a unit whose start failed, which
/// would leave the TV on after power-off (DESIGN.md §3). Every other command reports the error.
fn config_failure(command: &Command) -> Exit {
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

fn not_implemented(command: &Command) -> Exit {
    config_failure(command)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn power_start_never_fails_even_without_config() {
        let dir = tempfile::tempdir().unwrap();
        let cli = Cli::parse_from([
            "wl-lgtv",
            "--dir",
            dir.path().to_str().unwrap(),
            "power",
            "start",
        ]);
        assert_eq!(execute(&cli), Exit::Ok);
        let cli = Cli::parse_from(["wl-lgtv", "--dir", dir.path().to_str().unwrap(), "status"]);
        assert_eq!(execute(&cli), Exit::Error);
    }
}
