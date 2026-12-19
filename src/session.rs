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
use crate::policy::{Action, Event, Failure, Policy, Time};

/// The longest single wait while a deadline is pending. The channel's timeout runs on a clock
/// that stops during suspend, so a wait begun before a suspend would end late; waking at least
/// this often notices that the boot-time deadline has passed. With no deadline pending, the loop
/// waits for the next event without any timeout.
const MAX_WAIT: Duration = Duration::from_secs(30);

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
                policy.handle(now(), Event::Screen(screen));
            }
            continue;
        }
        let message = match decision.wake_at {
            None => rx.recv().ok(),
            Some(at) => {
                let wait = at.0.saturating_sub(now().0).min(MAX_WAIT);
                match rx.recv_timeout(wait) {
                    Ok(message) => Some(message),
                    Err(RecvTimeoutError::Timeout) => continue,
                    Err(RecvTimeoutError::Disconnected) => None,
                }
            }
        };
        match message {
            Some(Message::Screen(screen)) => policy.handle(now(), Event::Screen(screen)),
            Some(Message::Lost(why)) => bail!(why),
            None => bail!("the screen listener stopped"),
        }
    }
}

/// Runs one operation and logs what happened (the journal, under the user unit).
fn act(dir: &StateDir, config: &Config, action: Action) -> Event {
    let start = Instant::now();
    let result = match action {
        Action::TurnOn => ops::on(dir, config, start + ops::ON_BUDGET),
        Action::ScreenOff => ops::screen_off(dir, config, start + ops::SCREEN_OFF_BUDGET),
        Action::PowerOff => ops::off(dir, config, start + ops::OFF_BUDGET, Lookup::Resolve),
    };
    let took = start.elapsed().as_secs_f32();
    match result {
        Ok(outcome) => {
            eprintln!("wl-lgtv: {action:?}: {outcome} ({took:.1} s)");
            Event::Done(outcome.state)
        }
        Err(err) => {
            let failure = Failure::of(&err);
            let next = match failure {
                Failure::Retry => "will retry",
                Failure::Fatal => "not retrying until the screen changes",
            };
            eprintln!("wl-lgtv: {action:?} failed: {err:#} ({took:.1} s; {next})");
            Event::Failed(failure)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::mpsc::Sender;

    use crate::policy::{Screen, TvState};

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
        let (tx, rx) = channel();
        for message in before {
            tx.send(message).unwrap();
        }
        let actions = RefCell::new(Vec::new());
        let result = run_loop(
            &rx,
            Policy::new(Some(Duration::from_secs(600))),
            || Time(Duration::from_secs(1)),
            |action| {
                actions.borrow_mut().push(action);
                during(actions.borrow().len(), &tx);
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
    fn boot_time_moves_forward() {
        let a = boot_time();
        std::thread::sleep(Duration::from_millis(5));
        assert!(boot_time() > a);
    }
}
