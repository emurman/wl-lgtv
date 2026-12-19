// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! The session's decisions, with no I/O and no clock of its own (DESIGN.md §5).
//!
//! It keeps two things: the TV state the desktop **wants** (from screen events and the standby
//! deadline) and the one last **confirmed** by an action. Whenever they differ it names the action
//! that closes the gap; a failed action is retried with backoff for as long as they still differ.
//!
//! The session loop calls [`Policy::decide`], runs the action it returns (one at a time), reports
//! the result with [`Policy::handle`], and otherwise sleeps until the returned wake time or the
//! next event. **Every action returned must be answered by exactly one `Done` or `Failed`**:
//! until then no other action is returned.

use std::ops::Add;
use std::time::Duration;

use crate::tv::TvError;

/// A point on a clock that keeps counting during suspend (`CLOCK_BOOTTIME`), so the standby
/// deadline still passes while the computer sleeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Time(pub Duration);

impl Add<Duration> for Time {
    type Output = Time;

    fn add(self, rhs: Duration) -> Time {
        Time(self.0 + rhs)
    }
}

/// The desktop's screen power state, as the compositor reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Screen {
    On,
    Off,
}

/// What the TV is doing, as far as wl-lgtv is concerned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TvState {
    /// On, picture showing.
    On,
    /// On, screen off: the picture comes straight back.
    ScreenOff,
    /// Powered off (standby).
    Standby,
}

impl TvState {
    /// Whether being in `self` is good enough when `wanted` is desired. A TV in standby has a dark
    /// screen too, so it is never woken just to turn its screen off.
    fn satisfies(self, wanted: TvState) -> bool {
        matches!(
            (self, wanted),
            (TvState::On, TvState::On)
                | (TvState::ScreenOff | TvState::Standby, TvState::ScreenOff)
                | (TvState::Standby, TvState::Standby)
        )
    }

    /// The action that brings the TV into this state.
    fn action(self) -> Action {
        match self {
            TvState::On => Action::TurnOn,
            TvState::ScreenOff => Action::ScreenOff,
            TvState::Standby => Action::PowerOff,
        }
    }
}

/// What the session should do to the TV: `ops::on`, `ops::screen_off` or `ops::off`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    TurnOn,
    ScreenOff,
    PowerOff,
}

/// How a failed action is treated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The network, or a TV that is asleep or still starting: try again later.
    Retry,
    /// Waiting will not fix it (not paired, or the certificate changed). Not retried until the
    /// desired state changes, so a `pair` in between is picked up at the next screen change.
    Fatal,
}

impl Failure {
    /// Errors that are not [`TvError`]s (a busy lock, a state file that cannot be written) are
    /// retried.
    pub fn of(err: &anyhow::Error) -> Failure {
        match err.downcast_ref::<TvError>() {
            Some(TvError::NotPaired | TvError::KeyChanged { .. } | TvError::Tls(_)) => {
                Failure::Fatal
            }
            _ => Failure::Retry,
        }
    }
}

/// Something that happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The compositor reported the screen's power state. Repeats are ignored: KWin sends `Off`
    /// twice for one blank (DESIGN.md §1).
    Screen(Screen),
    /// The computer woke from suspend: the TV may have changed state meanwhile.
    Resumed,
    /// The action [`Policy::decide`] returned succeeded and left the TV in this state.
    Done(TvState),
    /// The action [`Policy::decide`] returned failed.
    Failed(Failure),
}

/// What to do now, and when to call [`Policy::decide`] again if no event comes first. A wake time
/// is always later than the `now` it was decided at.
#[must_use = "an action must be run and answered with Done or Failed"]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub action: Option<Action>,
    pub wake_at: Option<Time>,
}

/// Retry delays after the first, second and third failure; every later one waits the last.
const BACKOFF: [Duration; 4] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(60),
    Duration::from_secs(300),
];

#[derive(Debug)]
pub struct Policy {
    /// `None` is "never power off" (`standby_delay_secs = 0`).
    standby_delay: Option<Duration>,
    /// The last screen state reported, and since when.
    screen: Option<(Screen, Time)>,
    /// `None` until an action confirms a state, and again after a resume or a failed action (a
    /// failed `on` may still have woken the TV).
    confirmed: Option<TvState>,
    /// The state the action handed out and not yet answered was meant to reach.
    running: Option<TvState>,
    /// Failures in a row while trying to reach `failing_for`.
    failures: u32,
    failing_for: Option<TvState>,
    retry_at: Option<Time>,
    /// Set by a fatal failure: no more attempts at this state until the screen changes, an
    /// action succeeds, or the computer resumes.
    given_up_on: Option<TvState>,
}

impl Policy {
    pub fn new(standby_delay: Option<Duration>) -> Self {
        Policy {
            standby_delay,
            screen: None,
            confirmed: None,
            running: None,
            failures: 0,
            failing_for: None,
            retry_at: None,
            given_up_on: None,
        }
    }

    pub fn handle(&mut self, now: Time, event: Event) {
        match event {
            Event::Screen(screen) => {
                if self.screen.map(|(old, _)| old) != Some(screen) {
                    self.screen = Some((screen, now));
                    // A `pair` may have happened meanwhile.
                    self.given_up_on = None;
                }
            }
            Event::Resumed => {
                self.confirmed = None;
                self.forget_failures();
                self.given_up_on = None;
            }
            Event::Done(state) => {
                debug_assert!(self.running.is_some(), "Done without an action");
                self.running = None;
                self.confirmed = Some(state);
                self.forget_failures();
                self.given_up_on = None;
            }
            Event::Failed(failure) => {
                debug_assert!(self.running.is_some(), "Failed without an action");
                // Blame the state the action was for, not what is wanted now: the screen may have
                // changed while it ran.
                let target = self.running.take();
                self.confirmed = None;
                match failure {
                    Failure::Fatal => {
                        self.forget_failures();
                        self.given_up_on = target;
                    }
                    Failure::Retry => {
                        if self.failing_for != target {
                            self.forget_failures();
                            self.failing_for = target;
                        }
                        let delay = BACKOFF[(self.failures as usize).min(BACKOFF.len() - 1)];
                        self.failures += 1;
                        self.retry_at = Some(now + delay);
                    }
                }
            }
        }
    }

    /// The action to run now, if any. Once one is returned, no other is until its result arrives.
    pub fn decide(&mut self, now: Time) -> Decision {
        let wanted = self.desired(now);
        let retry_at = self.pending_retry(wanted).filter(|&at| at > now);
        let wake_at = [self.standby_at(now), retry_at].into_iter().flatten().min();
        let idle = Decision {
            action: None,
            wake_at,
        };
        let Some(wanted) = wanted else {
            return idle;
        };
        if self.running.is_some()
            || self.confirmed.is_some_and(|state| state.satisfies(wanted))
            || self.given_up_on == Some(wanted)
            || retry_at.is_some()
        {
            return idle;
        }
        self.running = Some(wanted);
        Decision {
            action: Some(wanted.action()),
            wake_at,
        }
    }

    /// What the desktop wants of the TV now: nothing before the first screen event.
    fn desired(&self, now: Time) -> Option<TvState> {
        let (screen, since) = self.screen?;
        Some(match (screen, self.standby_delay) {
            (Screen::On, _) => TvState::On,
            (Screen::Off, Some(delay)) if now >= since + delay => TvState::Standby,
            (Screen::Off, _) => TvState::ScreenOff,
        })
    }

    /// When the screen-off turns into standby, if that is still ahead.
    fn standby_at(&self, now: Time) -> Option<Time> {
        match (self.screen, self.standby_delay) {
            (Some((Screen::Off, since)), Some(delay)) if now < since + delay => Some(since + delay),
            _ => None,
        }
    }

    /// The retry time, if the failures on record are for `wanted`. A new desired state is tried at
    /// once.
    fn pending_retry(&self, wanted: Option<TvState>) -> Option<Time> {
        self.retry_at.filter(|_| self.failing_for == wanted)
    }

    fn forget_failures(&mut self) {
        self.failures = 0;
        self.failing_for = None;
        self.retry_at = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DELAY: Duration = Duration::from_secs(600);

    fn at(secs: u64) -> Time {
        Time(Duration::from_secs(secs))
    }

    fn at_secs(secs: u64) -> Time {
        at(secs)
    }

    /// A policy driven by a script; `act` asserts the decision at a given time.
    struct Run {
        policy: Policy,
    }

    impl Run {
        fn new(delay: Option<Duration>) -> Self {
            Run {
                policy: Policy::new(delay),
            }
        }

        fn event(&mut self, secs: u64, event: Event) -> &mut Self {
            self.policy.handle(at(secs), event);
            self
        }

        fn screen(&mut self, secs: u64, screen: Screen) -> &mut Self {
            self.event(secs, Event::Screen(screen))
        }

        fn decide(&mut self, secs: u64) -> Decision {
            self.policy.decide(at(secs))
        }

        /// Asserts that `action` is due at `secs` and reports it done.
        fn runs(&mut self, secs: u64, action: Action, result: TvState) -> &mut Self {
            assert_eq!(self.decide(secs).action, Some(action), "at {secs} s");
            self.event(secs, Event::Done(result))
        }

        fn idle(&mut self, secs: u64) -> Option<Time> {
            let decision = self.decide(secs);
            assert_eq!(decision.action, None, "at {secs} s");
            // Otherwise the session loop would spin.
            assert!(
                decision.wake_at.is_none_or(|at| at > at_secs(secs)),
                "wake time {:?} not after {secs} s",
                decision.wake_at
            );
            decision.wake_at
        }
    }

    #[test]
    fn nothing_happens_before_the_first_screen_event() {
        let mut run = Run::new(Some(DELAY));
        assert_eq!(run.idle(0), None);
        assert_eq!(run.idle(10_000), None);
    }

    #[test]
    fn startup_event_turns_the_tv_on_once() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On)
            .runs(0, Action::TurnOn, TvState::On);
        assert_eq!(run.idle(1), None);
        // A repeated On changes nothing.
        run.screen(2, Screen::On);
        assert_eq!(run.idle(2), None);
    }

    #[test]
    fn screen_off_then_standby_at_the_deadline() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On)
            .runs(0, Action::TurnOn, TvState::On)
            .screen(100, Screen::Off)
            .runs(100, Action::ScreenOff, TvState::ScreenOff);
        assert_eq!(run.idle(101), Some(at(700)));
        assert_eq!(run.idle(699), Some(at(700)));
        run.runs(700, Action::PowerOff, TvState::Standby);
        assert_eq!(run.idle(701), None);
    }

    #[test]
    fn a_repeated_off_does_not_restart_the_standby_timer() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On)
            .runs(0, Action::TurnOn, TvState::On)
            .screen(100, Screen::Off)
            .screen(100, Screen::Off)
            .runs(100, Action::ScreenOff, TvState::ScreenOff)
            .screen(400, Screen::Off);
        assert_eq!(run.idle(400), Some(at(700)));
        run.runs(700, Action::PowerOff, TvState::Standby);
    }

    #[test]
    fn screen_on_before_standby_cancels_it() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::Off)
            .runs(0, Action::ScreenOff, TvState::ScreenOff)
            .screen(300, Screen::On)
            .runs(300, Action::TurnOn, TvState::On);
        assert_eq!(run.idle(700), None);
        assert_eq!(run.idle(5_000), None);
        // The next off starts a fresh ten minutes.
        run.screen(6_000, Screen::Off)
            .runs(6_000, Action::ScreenOff, TvState::ScreenOff);
        assert_eq!(run.idle(6_001), Some(at(6_600)));
    }

    #[test]
    fn screen_on_after_standby_wakes_the_tv() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::Off)
            .runs(0, Action::ScreenOff, TvState::ScreenOff)
            .runs(600, Action::PowerOff, TvState::Standby)
            .screen(2_000, Screen::On)
            .runs(2_000, Action::TurnOn, TvState::On);
    }

    #[test]
    fn a_tv_already_in_standby_is_not_woken_to_blank_it() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::Off)
            .runs(0, Action::ScreenOff, TvState::Standby);
        // Not even at the deadline: it already is in standby.
        assert_eq!(run.idle(600), None);
    }

    #[test]
    fn standby_delay_zero_never_powers_off() {
        let mut run = Run::new(None);
        run.screen(0, Screen::Off)
            .runs(0, Action::ScreenOff, TvState::ScreenOff);
        assert_eq!(run.idle(1_000_000), None);
    }

    #[test]
    fn failures_back_off_5_15_60_then_every_5_minutes() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On);
        let mut now = 0;
        for delay in [5, 15, 60, 300, 300] {
            assert_eq!(run.decide(now).action, Some(Action::TurnOn), "at {now} s");
            run.event(now, Event::Failed(Failure::Retry));
            assert_eq!(run.idle(now), Some(at(now + delay)));
            assert_eq!(run.idle(now + delay - 1), Some(at(now + delay)));
            now += delay;
        }
        // A success resets the backoff.
        run.runs(now, Action::TurnOn, TvState::On);
        run.screen(now + 1, Screen::Off);
        assert_eq!(run.decide(now + 1).action, Some(Action::ScreenOff));
        run.event(now + 1, Event::Failed(Failure::Retry));
        assert_eq!(run.idle(now + 1), Some(at(now + 6)));
    }

    #[test]
    fn a_new_desired_state_is_tried_at_once_despite_the_backoff() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On);
        assert_eq!(run.decide(0).action, Some(Action::TurnOn));
        run.event(0, Event::Failed(Failure::Retry))
            .screen(1, Screen::Off);
        assert_eq!(run.decide(1).action, Some(Action::ScreenOff));
        // The escalation, too: failing screen-offs do not hold back the power-off.
        run.event(1, Event::Failed(Failure::Retry));
        assert_eq!(run.idle(2), Some(at(6)));
        for now in [6, 21, 81, 381] {
            assert_eq!(run.decide(now).action, Some(Action::ScreenOff));
            run.event(now, Event::Failed(Failure::Retry));
        }
        assert_eq!(run.decide(601).action, Some(Action::PowerOff));
    }

    #[test]
    fn a_fatal_failure_waits_for_the_next_screen_change() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On);
        assert_eq!(run.decide(0).action, Some(Action::TurnOn));
        run.event(0, Event::Failed(Failure::Fatal));
        assert_eq!(run.idle(1_000), None);
        // The user pairs again; the next change works.
        run.screen(2_000, Screen::Off)
            .runs(2_000, Action::ScreenOff, TvState::ScreenOff);
    }

    #[test]
    fn a_fatal_failure_does_not_outlive_a_screen_change() {
        // The session started before `pair`; the user pairs, and every later change works.
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On);
        assert_eq!(run.decide(0).action, Some(Action::TurnOn));
        run.event(0, Event::Failed(Failure::Fatal))
            .screen(2_000, Screen::Off)
            .runs(2_000, Action::ScreenOff, TvState::ScreenOff)
            .screen(2_100, Screen::On)
            .runs(2_100, Action::TurnOn, TvState::On);
    }

    #[test]
    fn a_failed_wake_during_a_blank_does_not_leave_the_tv_on() {
        // In standby; a nudge wakes the screen, the packet wakes the TV, `on` then fails, and the
        // screen blanks again before the result arrives.
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::Off)
            .runs(0, Action::ScreenOff, TvState::Standby)
            .screen(1_000, Screen::On);
        assert_eq!(run.decide(1_000).action, Some(Action::TurnOn));
        run.screen(1_020, Screen::Off)
            .event(1_040, Event::Failed(Failure::Retry));
        // The TV may be on now: blank it at once, not after a backoff meant for `on`.
        assert_eq!(run.decide(1_040).action, Some(Action::ScreenOff));
    }

    #[test]
    fn a_past_retry_time_is_never_a_wake_time() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::Off)
            .runs(0, Action::ScreenOff, TvState::ScreenOff)
            .screen(100, Screen::On);
        assert_eq!(run.decide(100).action, Some(Action::TurnOn));
        run.screen(120, Screen::Off)
            .event(130, Event::Failed(Failure::Retry));
        assert_eq!(run.decide(130).action, Some(Action::ScreenOff));
        run.event(131, Event::Done(TvState::ScreenOff));
        // `idle` checks that every wake time lies ahead: only the standby, 10 min after 120 s.
        for now in [131, 136, 200, 719] {
            assert_eq!(run.idle(now), Some(at(720)));
        }
    }

    #[test]
    fn one_action_at_a_time() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On);
        assert_eq!(run.decide(0).action, Some(Action::TurnOn));
        // Events while it runs change what is wanted, not what is running.
        run.screen(1, Screen::Off);
        assert_eq!(run.idle(1), Some(at(601)));
        run.event(5, Event::Done(TvState::On))
            .runs(5, Action::ScreenOff, TvState::ScreenOff);
    }

    #[test]
    fn flapping_during_an_action_ends_in_the_latest_state() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On)
            .runs(0, Action::TurnOn, TvState::On)
            .screen(10, Screen::Off);
        assert_eq!(run.decide(10).action, Some(Action::ScreenOff));
        run.screen(11, Screen::On)
            .screen(12, Screen::Off)
            .screen(13, Screen::On)
            .event(14, Event::Done(TvState::ScreenOff))
            .runs(14, Action::TurnOn, TvState::On);
        assert_eq!(run.idle(15), None);
    }

    #[test]
    fn resume_reasserts_the_desired_state() {
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::On)
            .runs(0, Action::TurnOn, TvState::On)
            .event(5_000, Event::Resumed)
            .runs(5_000, Action::TurnOn, TvState::On);

        // A fatal failure is forgotten too: the TV may have been re-paired meanwhile.
        run.event(6_000, Event::Resumed);
        assert_eq!(run.decide(6_000).action, Some(Action::TurnOn));
        run.event(6_000, Event::Failed(Failure::Fatal))
            .event(7_000, Event::Resumed)
            .runs(7_000, Action::TurnOn, TvState::On);
    }

    #[test]
    fn the_standby_deadline_counts_time_spent_suspended() {
        // Off at 0, suspended from 60 s until 1000 s on a clock that kept counting.
        let mut run = Run::new(Some(DELAY));
        run.screen(0, Screen::Off)
            .runs(0, Action::ScreenOff, TvState::ScreenOff)
            .event(1_000, Event::Resumed)
            .runs(1_000, Action::PowerOff, TvState::Standby);
    }

    #[test]
    fn failures_are_classified() {
        let err = |e: TvError| anyhow::Error::new(e).context("on");
        assert_eq!(Failure::of(&err(TvError::NotPaired)), Failure::Fatal);
        let pin = crate::tv::CertPin([0; 32]);
        assert_eq!(
            Failure::of(&err(TvError::KeyChanged {
                pinned: pin,
                seen: pin
            })),
            Failure::Fatal
        );
        for retry in [
            TvError::Asleep,
            TvError::TimedOut,
            TvError::NotReady("booting".into()),
            TvError::Unreachable("no route".into()),
        ] {
            assert_eq!(Failure::of(&err(retry)), Failure::Retry);
        }
        assert_eq!(
            Failure::of(&anyhow::anyhow!("the lock is busy")),
            Failure::Retry
        );
    }
}
