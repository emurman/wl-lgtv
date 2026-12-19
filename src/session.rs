// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! `wl-lgtv session`: follows the desktop's screen power state for as long as the graphical
//! session lasts (DESIGN.md §5). The screen listener feeds a channel; this loop asks the policy
//! what to do, runs one TV operation at a time, and sleeps until the next event or deadline.

use std::sync::mpsc::{Receiver, RecvTimeoutError, TryRecvError, channel};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use rustix::time::{ClockId, clock_gettime};

use crate::addr::Lookup;
use crate::config::Config;
use crate::dpms::{self, Message};
use crate::ops;
use crate::paths::StateDir;
use crate::policy::{Action, Event, Failure, Policy, Screen, Time};
use crate::system;

/// The longest single wait while a deadline is pending. The channel's timeout runs on a clock
/// that stops during suspend, so a wait begun before a suspend would end late; waking at least
/// this often notices that the boot-time deadline has passed. With no deadline pending, the loop
/// waits for the next event without any timeout.
const MAX_WAIT: Duration = Duration::from_secs(30);

/// For asking systemd whether the system is shutting down, before turning the TV on or its
/// screen off. Only when acting, never while idle.
const STOPPING_WAIT: Duration = Duration::from_secs(1);

/// Runs until the screen listener ends, which is an error: systemd restarts the unit.
pub fn run(dir: &StateDir, config: &Config) -> Result<()> {
    let (tx, rx) = channel();
    dpms::spawn(tx)?;
    eprintln!("wl-lgtv: following the screen's power state");
    let policy = Policy::new(config.standby_delay());
    run_loop(&rx, policy, boot_time, |action| act(dir, config, action))
}

/// A `CLOCK_BOOTTIME` reading: it keeps counting during suspend, so the standby deadline does too.
fn boot_time() -> Time {
    let now = clock_gettime(ClockId::Boottime);
    Time(Duration::new(now.tv_sec as u64, now.tv_nsec as u32))
}

/// The loop, with the clock and the TV operations passed in so tests can drive it.
fn run_loop(
    rx: &Receiver<Message>,
    mut policy: Policy,
    now: impl Fn() -> Time,
    mut act: impl FnMut(Action) -> Event,
) -> Result<()> {
    loop {
        let decision = policy.decide(now());
        if let Some(action) = decision.action {
            let result = act(action);
            policy.handle(now(), result);
            // Whatever the screen did meanwhile, only where it ended up matters, so a flapping
            // screen does not queue up stale work.
            let mut latest = None;
            loop {
                match rx.try_recv() {
                    Ok(Message::Screen(screen)) => latest = Some(screen),
                    Ok(Message::Lost(why)) => bail!(why),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => bail!("the screen listener stopped"),
                }
            }
            if let Some(screen) = latest {
                eprintln!("wl-lgtv: screen {}", screen_word(screen));
                policy.handle(now(), Event::Screen(screen));
            }
            continue;
        }
        let message = match decision.wake_at {
            None => rx.recv().ok(),
            Some(at) => match rx.recv_timeout(wait_for(at, now())) {
                Ok(message) => Some(message),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => None,
            },
        };
        match message {
            Some(Message::Screen(screen)) => {
                eprintln!("wl-lgtv: screen {}", screen_word(screen));
                policy.handle(now(), Event::Screen(screen));
            }
            Some(Message::Lost(why)) => bail!(why),
            None => bail!("the screen listener stopped"),
        }
    }
}

/// During shutdown the screen may come back on as the session ends; turning the TV on then would
/// undo the power-off, and even a screen-off talks to a TV that is shutting down, which could wake
/// it (DESIGN.md §5). Powering off is always fine. `None` means go ahead. If systemd cannot say,
/// the action waits for a retry rather than risk it: the query fails most when PID 1 is busiest,
/// during shutdown.
fn shutdown_guard(action: Action, stopping: impl FnOnce() -> Result<bool>) -> Option<Event> {
    if action == Action::PowerOff {
        return None;
    }
    let word = action_word(action);
    match stopping() {
        Ok(false) => None,
        Ok(true) => {
            eprintln!("wl-lgtv: {word}: skipped, the system is shutting down");
            Some(Event::Failed(Failure::Fatal))
        }
        Err(err) => {
            eprintln!(
                "wl-lgtv: {word}: postponed, cannot tell whether the system is shutting down: {err:#}"
            );
            Some(Event::Failed(Failure::Retry))
        }
    }
}

/// How long to wait for the next event when the policy wants to be asked again at `at`.
fn wait_for(at: Time, now: Time) -> Duration {
    at.0.saturating_sub(now.0).min(MAX_WAIT)
}

fn screen_word(screen: Screen) -> &'static str {
    match screen {
        Screen::On => "on",
        Screen::Off => "off",
    }
}

/// The command-line word for an action, so the journal reads like the CLI.
fn action_word(action: Action) -> &'static str {
    match action {
        Action::TurnOn => "on",
        Action::ScreenOff => "screen-off",
        Action::PowerOff => "off",
    }
}

/// Runs one operation and logs what happened (the journal, under the user unit).
fn act(dir: &StateDir, config: &Config, action: Action) -> Event {
    if let Some(skipped) = shutdown_guard(action, || system::stopping(STOPPING_WAIT)) {
        return skipped;
    }
    let start = Instant::now();
    let result = match action {
        Action::TurnOn => ops::on(dir, config, start + ops::ON_BUDGET),
        Action::ScreenOff => ops::screen_off(dir, config, start + ops::SCREEN_OFF_BUDGET),
        Action::PowerOff => ops::off(dir, config, start + ops::OFF_BUDGET, Lookup::Resolve),
    };
    let took = start.elapsed().as_secs_f32();
    match result {
        Ok(outcome) => {
            eprintln!("wl-lgtv: {}: {outcome} ({took:.1} s)", action_word(action));
            Event::Done(outcome.state)
        }
        Err(err) => {
            let failure = Failure::of(&err);
            let next = match failure {
                Failure::Retry => "will retry",
                Failure::Fatal => "not retrying until the screen changes",
            };
            eprintln!(
                "wl-lgtv: {} failed: {err:#} ({took:.1} s; {next})",
                action_word(action)
            );
            Event::Failed(failure)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::mpsc::Sender;

    use crate::policy::TvState;
    use std::cell::Cell;

    fn reached(action: Action) -> TvState {
        match action {
            Action::TurnOn => TvState::On,
            Action::ScreenOff => TvState::ScreenOff,
            Action::PowerOff => TvState::Standby,
        }
    }

    /// Runs the loop on a fixed clock until the listener is "lost"; `during` sends messages while
    /// the n-th action runs. Returns the actions in order.
    fn drive(
        before: Vec<Message>,
        during: impl Fn(usize, &Sender<Message>),
    ) -> (Result<()>, Vec<Action>) {
        drive_with(before, || Time(Duration::from_secs(1)), during)
    }

    /// As [`drive`], with a clock. Stops after ten actions, so a broken loop fails instead of
    /// hanging.
    fn drive_with(
        before: Vec<Message>,
        now: impl Fn() -> Time,
        during: impl Fn(usize, &Sender<Message>),
    ) -> (Result<()>, Vec<Action>) {
        let (tx, rx) = channel();
        for message in before {
            tx.send(message).unwrap();
        }
        let actions = RefCell::new(Vec::new());
        let result = run_loop(
            &rx,
            Policy::new(Some(Duration::from_secs(600))),
            now,
            |action| {
                actions.borrow_mut().push(action);
                let n = actions.borrow().len();
                during(n, &tx);
                if n >= 10 {
                    tx.send(Message::Lost("safety stop".into())).unwrap();
                }
                Event::Done(reached(action))
            },
        );
        (result, actions.into_inner())
    }

    #[test]
    fn follows_the_screen_and_stops_when_the_listener_is_lost() {
        let (result, actions) = drive(
            vec![Message::Screen(Screen::On), Message::Screen(Screen::Off)],
            |n, tx| {
                if n == 2 {
                    tx.send(Message::Lost("gone".into())).unwrap();
                }
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "gone");
        assert_eq!(actions, [Action::TurnOn, Action::ScreenOff]);
    }

    #[test]
    fn flapping_during_an_action_keeps_only_where_it_ended() {
        let (_, actions) = drive(vec![Message::Screen(Screen::On)], |n, tx| {
            if n == 1 {
                for screen in [Screen::Off, Screen::On, Screen::Off] {
                    tx.send(Message::Screen(screen)).unwrap();
                }
            } else {
                tx.send(Message::Lost("gone".into())).unwrap();
            }
        });
        assert_eq!(actions, [Action::TurnOn, Action::ScreenOff]);
    }

    #[test]
    fn the_standby_deadline_powers_the_tv_off() {
        // Every clock reading is 400 s after the last: the screen goes off at 800 s, the
        // screen-off runs at 1200 s, and by the next reading (2000 s) the 600 s have passed.
        let clock = Cell::new(Time(Duration::ZERO));
        let tick = || {
            clock.set(clock.get() + Duration::from_secs(400));
            clock.get()
        };
        let (result, actions) = drive_with(vec![Message::Screen(Screen::Off)], tick, |n, tx| {
            if n == 2 {
                tx.send(Message::Lost("gone".into())).unwrap();
            }
        });
        assert_eq!(result.unwrap_err().to_string(), "gone");
        assert_eq!(actions, [Action::ScreenOff, Action::PowerOff]);
    }

    #[test]
    fn waits_are_capped_and_never_negative() {
        let t = |secs| Time(Duration::from_secs(secs));
        assert_eq!(wait_for(t(110), t(100)), Duration::from_secs(10));
        assert_eq!(wait_for(t(700), t(100)), MAX_WAIT);
        assert_eq!(wait_for(t(100), t(110)), Duration::ZERO);
    }

    #[test]
    fn a_closed_channel_ends_the_session() {
        let (tx, rx) = channel();
        drop(tx);
        let result = run_loop(
            &rx,
            Policy::new(None),
            || Time(Duration::ZERO),
            |_| unreachable!(),
        );
        assert!(result.is_err());
    }

    #[test]
    fn nothing_but_power_off_runs_while_the_system_stops() {
        for action in [Action::TurnOn, Action::ScreenOff] {
            assert_eq!(shutdown_guard(action, || Ok(false)), None);
            assert_eq!(
                shutdown_guard(action, || Ok(true)),
                Some(Event::Failed(Failure::Fatal))
            );
            assert_eq!(
                shutdown_guard(action, || Err(anyhow::anyhow!("no bus"))),
                Some(Event::Failed(Failure::Retry))
            );
        }
        assert_eq!(
            shutdown_guard(Action::PowerOff, || panic!("not asked")),
            None
        );
    }

    #[test]
    fn boot_time_moves_forward() {
        let a = boot_time();
        std::thread::sleep(Duration::from_millis(5));
        assert!(boot_time() > a);
    }
}
