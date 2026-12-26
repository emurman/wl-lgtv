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
use crate::tv::TvError;

/// Inside the unit's `TimeoutStartSec=60`.
const START_BUDGET: Duration = Duration::from_secs(50);
/// Inside the unit's `TimeoutStopSec=15`, systemd query and lock wait included.
const STOP_BUDGET: Duration = Duration::from_secs(12);
/// For asking systemd whether this is a power-off.
const QUERY_WAIT: Duration = Duration::from_secs(2);
/// More tries at the off after a quick failure, and the pause before each.
const STOP_RETRIES: u32 = 2;
const RETRY_PAUSE: Duration = Duration::from_secs(1);
/// The most all the retries may add, pauses included: someone is waiting to see whether the TV
/// goes off, and has to reach for the remote if it does not.
const RETRY_BUDGET: Duration = Duration::from_secs(4);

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
        off_with_retries(deadline, Instant::now, std::thread::sleep, |deadline| {
            ops::off(dir, config, deadline, Lookup::CachedOnly)
        })
    })
}

/// Tries `off`, and again after a quick failure: the TV's control service can be briefly down
/// while the TV is on, and then refuses the connection. A TV that let a try time out has already
/// kept the user waiting and gets no other. The clock is passed in for the tests; `off` gets the
/// deadline for that try.
fn off_with_retries(
    deadline: Instant,
    now: impl Fn() -> Instant,
    mut sleep: impl FnMut(Duration),
    mut off: impl FnMut(Instant) -> Result<Outcome>,
) -> Result<Outcome> {
    let mut result = off(deadline);
    let deadline = deadline.min(now() + RETRY_BUDGET);
    for retry in 1..=STOP_RETRIES {
        match &result {
            Err(err) if failed_quickly(err) && now() + RETRY_PAUSE < deadline => {
                eprintln!("wl-lgtv: {err:#}; retry {retry}/{STOP_RETRIES}");
            }
            _ => break,
        }
        sleep(RETRY_PAUSE);
        result = off(deadline);
    }
    result
}

/// Whether the TV turned us away at once, in a way that a moment may fix.
fn failed_quickly(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref(),
        Some(TvError::Unreachable(_) | TvError::NotReady(_))
    )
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
    use std::cell::Cell;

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

    /// Runs `off_with_retries` on a fake clock. Each try takes `cost` and gets the next of
    /// `results`; returns the outcome, the number of tries and the time it all took.
    fn run(cost: Duration, results: Vec<Result<Outcome>>) -> (Result<Outcome>, u32, Duration) {
        let start = Instant::now();
        let clock = Cell::new(start);
        let mut results = results.into_iter();
        let mut tries = 0;
        let result = off_with_retries(
            start + STOP_BUDGET,
            || clock.get(),
            |pause| clock.set(clock.get() + pause),
            |deadline| {
                assert!(clock.get() < deadline);
                tries += 1;
                clock.set((clock.get() + cost).min(deadline));
                results.next().expect("one try too many")
            },
        );
        (result, tries, clock.get() - start)
    }

    fn refused() -> Result<Outcome> {
        Err(TvError::Unreachable("Connection refused".into()).into())
    }

    const QUICK: Duration = Duration::from_millis(50);

    #[test]
    fn a_working_tv_is_asked_once_without_a_pause() {
        let (result, tries, took) = run(QUICK, vec![turned_off()]);
        assert!(result.is_ok());
        assert_eq!((tries, took), (1, QUICK));
    }

    #[test]
    fn a_tv_that_recovers_is_turned_off() {
        for first in [refused(), Err(TvError::NotReady("booting".into()).into())] {
            let (result, tries, _) = run(QUICK, vec![first, turned_off()]);
            assert!(result.is_ok());
            assert_eq!(tries, 2);
        }
    }

    #[test]
    fn a_tv_that_keeps_refusing_is_given_up_on_soon() {
        let (result, tries, took) = run(QUICK, vec![refused(), refused(), refused()]);
        assert!(format!("{:#}", result.unwrap_err()).contains("Connection refused"));
        assert_eq!(tries, 3);
        assert_eq!(took, 2 * RETRY_PAUSE + 3 * QUICK);
    }

    #[test]
    fn slow_retries_stay_within_their_budget() {
        let cost = Duration::from_secs(2);
        let (result, tries, took) = run(cost, vec![refused(), refused(), refused()]);
        assert!(result.is_err());
        assert_eq!(tries, 2);
        assert!(took <= cost + RETRY_BUDGET);
    }

    #[test]
    fn a_timeout_or_a_lasting_error_is_not_retried() {
        for err in [TvError::TimedOut, TvError::NotPaired] {
            let (result, tries, took) = run(QUICK, vec![Err(err.into())]);
            assert!(result.is_err());
            assert_eq!((tries, took), (1, QUICK));
        }
    }
}
