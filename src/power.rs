// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! `power start` and `power stop`, run by the system unit at boot and at shutdown (DESIGN.md §3).

use std::time::{Duration, Instant};

use anyhow::{Context, Result};

use crate::addr::Lookup;
use crate::config::Config;
use crate::ops::{self, Outcome};
use crate::paths::StateDir;
use crate::system;

/// Inside the unit's `TimeoutStartSec=60`.
const START_BUDGET: Duration = Duration::from_secs(50);
/// Inside the unit's `TimeoutStopSec=15`, systemd query and lock wait included.
const STOP_BUDGET: Duration = Duration::from_secs(12);
/// For asking systemd whether this is a power-off.
const QUERY_WAIT: Duration = Duration::from_secs(2);

/// Turns the TV on at boot. Never fails the unit (the CLI exits 0 for it): systemd would skip
/// `ExecStop` after a failed start, and the TV would then stay on after power-off.
pub fn start(dir: &StateDir, config: &Config) -> Result<String> {
    Ok(ops::on(dir, config, Instant::now() + START_BUDGET)?.to_string())
}

/// Turns the TV off at power-off and leaves it on for a reboot. Never resolves the TV's name:
/// avahi may already be gone (DESIGN.md §2).
pub fn stop(dir: &StateDir, config: &Config) -> Result<String> {
    let deadline = Instant::now() + STOP_BUDGET;
    stop_with(system::powering_off(QUERY_WAIT), || {
        ops::off(dir, config, deadline, Lookup::CachedOnly)
    })
}

fn stop_with(powering_off: Result<bool>, off: impl FnOnce() -> Result<Outcome>) -> Result<String> {
    match powering_off {
        Ok(false) => return Ok("not a power-off: leaving the TV on".into()),
        Ok(true) => {}
        // A wrong off during a reboot is undone by the next boot; a missed one is not.
        Err(err) => {
            eprintln!(
                "wl-lgtv: cannot tell whether this is a power-off ({err:#}); turning the TV off anyway"
            );
        }
    }
    off()
        .map(|outcome| outcome.to_string())
        .context("TV left on, nothing will retry")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::TvState;

    fn turned_off() -> Result<Outcome> {
        Ok(Outcome {
            state: TvState::Standby,
            text: "TV off".into(),
        })
    }

    #[test]
    fn only_a_power_off_turns_the_tv_off() {
        assert_eq!(stop_with(Ok(true), turned_off).unwrap(), "TV off");
        let left = stop_with(Ok(false), || panic!("must not turn off"));
        assert!(left.unwrap().contains("leaving the TV on"));
    }

    #[test]
    fn an_unanswered_question_turns_the_tv_off_anyway() {
        let unknown = Err(anyhow::anyhow!("systemctl timed out"));
        assert_eq!(stop_with(unknown, turned_off).unwrap(), "TV off");
    }

    #[test]
    fn a_failed_off_says_nothing_will_retry() {
        let err = stop_with(Ok(true), || Err(anyhow::anyhow!("unreachable"))).unwrap_err();
        assert!(format!("{err:#}").starts_with("TV left on, nothing will retry"));
    }
}
