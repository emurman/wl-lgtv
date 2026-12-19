// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! The operations behind the commands, built from `tv`, `wol`, `addr` and `state`. Each one holds
//! the state lock for its whole run, so the two units never talk to the TV at once (DESIGN.md §5).

use std::cell::{Cell, RefCell};
use std::fmt;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{Value, json};

use crate::addr::{self, Lookup, Source};
use crate::config::Config;
use crate::paths::StateDir;
use crate::policy::TvState;
use crate::state::{self, State};
use crate::tv::{CertPin, Connection, Trust, TvError};
use crate::wol;

const GET_POWER_STATE: &str = "com.webos.service.tvpower/power/getPowerState";
const TURN_OFF_SCREEN: &str = "com.webos.service.tvpower/power/turnOffScreen";
const TURN_ON_SCREEN: &str = "com.webos.service.tvpower/power/turnOnScreen";
const POWER_OFF: &str = "system/turnOff";

/// How long each command may take in all, waiting for the lock included. Every step is capped by
/// what is left, so a stalling TV cannot stretch a command past it. The system unit will pass a
/// tighter deadline to `off` to fit `TimeoutStopSec` (DESIGN.md §3).
pub const PAIR_BUDGET: Duration = Duration::from_secs(180);
pub const STATUS_BUDGET: Duration = Duration::from_secs(20);
pub const ON_BUDGET: Duration = Duration::from_secs(45);
pub const OFF_BUDGET: Duration = Duration::from_secs(20);
pub const SCREEN_OFF_BUDGET: Duration = Duration::from_secs(20);

/// Wake budget, ported from upstream: 15 polls one second apart cover the network coming back
/// after resume plus the TV itself (about 4 s from Always Ready, 5 s from deep standby, 10 s
/// without it), with room for a lost packet. The operation's deadline can end it sooner.
const WAKE_ATTEMPTS: u32 = 15;
const WAKE_INTERVAL: Duration = Duration::from_secs(1);

/// How long `off` waits for `turnOff`'s reply. A TV that is shutting down may never send one, so
/// silence or a closed connection after the request went out counts as success (bscpylgtv).
const OFF_REPLY_WAIT: Duration = Duration::from_secs(2);

/// The only power states that mean the TV is awake; anything else, including states never seen
/// before, means it is not (upstream's `AWAKE_STATES`).
const AWAKE_STATES: [&str; 3] = ["Active", "Screen Off", "Screen Saver"];

/// `processing` phrases of a TV on its way to standby while `state` still says `Active`. The TV
/// sends variants such as "Request Power Off Logo" and "Prepare Active Standby" (aiowebostv's
/// `POWER_OFF_PROCESSING`); "Request Screen Saver" is not one.
const GOING_DOWN: [&str; 3] = ["power off", "active standby", "suspend"];

/// What `on`, `off` or `screen-off` achieved: the state they left the TV in, for the session's
/// policy, and a line for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    pub state: TvState,
    pub text: String,
}

impl Outcome {
    fn new(state: TvState, text: impl Into<String>) -> Self {
        Outcome {
            state,
            text: text.into(),
        }
    }

    fn already_standby(detail: Option<&str>) -> Self {
        let text = match detail {
            Some(detail) => format!("TV already in standby ({detail})"),
            None => "TV already in standby".into(),
        };
        Outcome::new(TvState::Standby, text)
    }
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// Pairs with the TV (the user accepts a prompt on its screen) and pins its certificate.
///
/// Always a fresh pairing, also after a `KeyChanged`: the old key is never sent to a device whose
/// certificate is not the pinned one, and only the real TV can show the prompt.
pub fn pair(dir: &StateDir, config: &Config, deadline: Instant) -> Result<String> {
    let lock = state::lock(dir, deadline.saturating_duration_since(Instant::now()))?;
    // A broken state file must not block the one command that rewrites it.
    let old = State::load(dir).unwrap_or_else(|err| {
        eprintln!("wl-lgtv: {err:#}; pairing replaces it");
        State::default()
    });
    let ip = addr::resolve(&config.host, lookup_wait(deadline))?;
    let mut conn = Connection::open(ip, Trust::FirstUse, deadline)?;
    eprintln!("Accept the prompt on the TV's screen (waiting up to two minutes)...");
    let key = conn.register(None, true)?;
    let cert = conn.cert();
    let state = State {
        client_key: Some(key),
        tv_cert_sha256: Some(cert),
        last_ip: Some(ip),
    };
    state.save(dir, &lock)?;
    let mut out = format!("paired with {} ({ip}), certificate {cert}", config.host);
    if let Some(previous) = old.tv_cert_sha256.filter(|previous| *previous != cert) {
        out.push_str(&format!("\nthe certificate changed: it was {previous}"));
    }
    Ok(out)
}

/// The TV's power state as `state=...`, like upstream's `status`. A TV in standby answers with
/// "Try Again Later", which is reported as `state=Standby` rather than as an error.
pub fn status(dir: &StateDir, config: &Config, deadline: Instant) -> Result<String> {
    let mut tv = Tv::open(dir, config, deadline, Lookup::Resolve)?;
    let ip = tv.ip()?;
    match tv.call(ip, |conn| conn.request(GET_POWER_STATE, json!({}))) {
        Ok(reply) => {
            tv.remember(ip);
            Ok(describe_power_state(&reply))
        }
        // Not remembered: the TV closes before it checks our key, so this does not prove it is
        // ours rather than another LG TV with the same certificate (DESIGN.md §5).
        Err(TvError::Asleep) => Ok("state=Standby".into()),
        Err(err) => Err(err.into()),
    }
}

/// Wakes the TV and turns its screen on, following upstream's sequence: magic packet, then poll
/// once a second, resending the packet after every poll that does not reach the TV or finds it in
/// standby; once it is awake, turn the screen on (`-102`, "already on", counts as success).
pub fn on(dir: &StateDir, config: &Config, deadline: Instant) -> Result<Outcome> {
    let mut tv = Tv::open(dir, config, deadline, Lookup::Resolve)?;
    // No lookup before the first packet: it can take seconds, and the broadcast needs no address.
    let target = RefCell::new(Target::new(tv.cached_ip()));
    let wake_failed = Cell::new(false);
    let wake = || {
        if let Err(err) = wol::send(&config.mac, target.borrow().ip) {
            // Once is enough: it is resent every second and would fail the same way.
            if !wake_failed.replace(true) {
                eprintln!("wl-lgtv: sending the wake-up packet failed: {err}");
            }
        }
    };
    let poll = || {
        let ip = target.borrow_mut().next(|| tv.find())?;
        tv.call(ip, poll_and_turn_on)
    };
    let woke = wake_until_on(deadline, Instant::now, std::thread::sleep, wake, poll)?;
    if let Some(ip) = target.into_inner().ip {
        tv.remember(ip);
    }
    Ok(Outcome::new(
        TvState::On,
        format!(
            "TV on (was {}, attempt {}/{WAKE_ATTEMPTS})",
            woke.state, woke.attempt
        ),
    ))
}

/// Where `on` polls. The lookup waits until the first packet is out. While only the remembered
/// address is known, which may be stale (the TV got a new DHCP lease while asleep), the lookup is
/// tried again every few polls: a TV that was not answering mDNS may once it is up.
struct Target {
    ip: Option<IpAddr>,
    looked_up: bool,
    polls: u32,
}

/// How often `on` retries a failed lookup, in polls. A failing lookup can cost seconds.
const RELOOKUP_EVERY: u32 = 3;

impl Target {
    fn new(cached: Option<IpAddr>) -> Self {
        Target {
            ip: cached,
            looked_up: false,
            polls: 0,
        }
    }

    /// The address for this poll; `find` is [`Tv::find`].
    fn next(
        &mut self,
        find: impl FnOnce() -> Result<(IpAddr, Source), TvError>,
    ) -> Result<IpAddr, TvError> {
        // With no address at all there is nothing else to try, so every poll looks up.
        let lookup_due =
            !self.looked_up && (self.ip.is_none() || self.polls.is_multiple_of(RELOOKUP_EVERY));
        self.polls += 1;
        if lookup_due {
            match find() {
                Ok((ip, source)) => {
                    self.ip = Some(ip);
                    self.looked_up = source != Source::Remembered;
                }
                Err(err) if self.ip.is_none() => return Err(err),
                Err(_) => {}
            }
        }
        self.ip
            .ok_or_else(|| TvError::Unreachable("no address for the TV yet".into()))
    }
}

/// Puts the TV into standby. A TV that already is, or is on its way there, counts as success and
/// is left alone: `turnOff` could otherwise wake it (bscpylgtv checks first for that reason).
/// At shutdown pass [`Lookup::CachedOnly`]: names are not resolved then (DESIGN.md §2).
pub fn off(dir: &StateDir, config: &Config, deadline: Instant, lookup: Lookup) -> Result<Outcome> {
    command(dir, config, deadline, lookup, turn_off)
}

/// Turns the TV's screen off and leaves the TV on, so the picture comes straight back. A screen
/// that is already off, or a TV in standby, counts as success.
pub fn screen_off(dir: &StateDir, config: &Config, deadline: Instant) -> Result<Outcome> {
    command(dir, config, deadline, Lookup::Resolve, turn_screen_off)
}

fn command(
    dir: &StateDir,
    config: &Config,
    deadline: Instant,
    lookup: Lookup,
    f: fn(&mut Connection) -> Result<Outcome, TvError>,
) -> Result<Outcome> {
    let mut tv = Tv::open(dir, config, deadline, lookup)?;
    let ip = tv.ip()?;
    match tv.call(ip, f) {
        Ok(done) => {
            tv.remember(ip);
            Ok(done)
        }
        // Not remembered, as in `status`.
        Err(TvError::Asleep) => Ok(Outcome::already_standby(None)),
        Err(err) => Err(err.into()),
    }
}

/// How long a lookup may take: [`addr::LOOKUP_WAIT`], or less if the deadline is closer.
fn lookup_wait(deadline: Instant) -> Duration {
    addr::LOOKUP_WAIT.min(deadline.saturating_duration_since(Instant::now()))
}

fn turn_off(conn: &mut Connection) -> Result<Outcome, TvError> {
    let reply = conn.request(GET_POWER_STATE, json!({}))?;
    if let Some(state) = standby_or_going_down(&reply) {
        return Ok(Outcome::already_standby(Some(&state)));
    }
    let sent = conn.send_request(POWER_OFF, json!({}))?;
    match conn.reply(sent, OFF_REPLY_WAIT) {
        Ok(_) => Ok(Outcome::new(TvState::Standby, "TV off")),
        // The request went out; a TV that shuts down need not answer it first.
        Err(TvError::Asleep | TvError::TimedOut | TvError::Unreachable(_)) => Ok(Outcome::new(
            TvState::Standby,
            "TV off (sent; the TV did not confirm before going away)",
        )),
        Err(err) => Err(err),
    }
}

fn turn_screen_off(conn: &mut Connection) -> Result<Outcome, TvError> {
    let reply = conn.request(GET_POWER_STATE, json!({}))?;
    if let Some(state) = standby_or_going_down(&reply) {
        return Ok(Outcome::already_standby(Some(&state)));
    }
    if power_state(&reply) == "Screen Off" {
        return Ok(Outcome::new(TvState::ScreenOff, "TV screen already off"));
    }
    // standbyMode "active" keeps the screen recoverable over the network; "passive" would not.
    conn.request(TURN_OFF_SCREEN, json!({"standbyMode": "active"}))?;
    Ok(Outcome::new(TvState::ScreenOff, "TV screen off"))
}

fn power_state(reply: &Value) -> &str {
    reply.get("state").and_then(Value::as_str).unwrap_or("")
}

/// `Some(description)` if the TV is in standby or on its way there: a state outside
/// [`AWAKE_STATES`], or a shutdown announced in `processing`.
fn standby_or_going_down(reply: &Value) -> Option<String> {
    let state = power_state(reply);
    let processing = reply
        .get("processing")
        .and_then(Value::as_str)
        .unwrap_or("");
    let lower = processing.to_lowercase();
    if !AWAKE_STATES.contains(&state) {
        Some(if state.is_empty() { "no state" } else { state }.to_owned())
    } else if GOING_DOWN.iter().any(|phrase| lower.contains(phrase)) {
        Some(format!("{state}, {processing}"))
    } else {
        None
    }
}

#[derive(Debug)]
enum Poll {
    /// Awake, screen turned on.
    On(String),
    /// Mid-transition: wait for the next poll.
    Transition(String),
    /// In standby: the packet did not land, send it again.
    Standby(String),
    /// Awake, but turning the screen on failed: try again at the next poll, without a packet.
    ScreenOnFailed { state: String, err: TvError },
}

#[derive(Debug, PartialEq, Eq)]
struct Woke {
    state: String,
    attempt: u32,
}

/// Upstream's wake loop with its effects passed in, so tests can drive it with a fake clock:
/// `wake` sends the magic packet, `poll` asks the TV and turns its screen on once it is awake.
/// Polls up to [`WAKE_ATTEMPTS`] times, and stops sooner if the next poll would start after the
/// deadline. Giving up returns the last error, so its exit code tells a TV that could not be
/// reached (2) from one that refused (1).
fn wake_until_on(
    deadline: Instant,
    now: impl Fn() -> Instant,
    mut sleep: impl FnMut(Duration),
    mut wake: impl FnMut(),
    mut poll: impl FnMut() -> Result<Poll, TvError>,
) -> Result<Woke> {
    wake();
    let mut last: Option<TvError> = None;
    let mut last_state = String::from("no reply");
    for attempt in 1..=WAKE_ATTEMPTS {
        if now() + WAKE_INTERVAL >= deadline {
            break;
        }
        // Also gives the source time to be ready, which avoids a "No Signal" flash (upstream).
        sleep(WAKE_INTERVAL);
        match poll() {
            Ok(Poll::On(state)) => return Ok(Woke { state, attempt }),
            Ok(Poll::Transition(state)) => (last, last_state) = (None, state),
            Ok(Poll::ScreenOnFailed { state, err }) => (last, last_state) = (Some(err), state),
            Ok(Poll::Standby(state)) => {
                (last, last_state) = (None, state);
                wake();
            }
            // Nothing a few more seconds can fix: give up at once with the real reason.
            Err(err @ (TvError::NotPaired | TvError::KeyChanged { .. } | TvError::Tls(_))) => {
                return Err(err.into());
            }
            Err(err) => {
                last_state = err.to_string();
                last = Some(err);
                wake();
            }
        }
    }
    let gave_up = format!("the TV did not wake in time (last: {last_state})");
    Err(match last {
        Some(err) => anyhow::Error::new(err).context(gave_up),
        None => TvError::Unreachable(gave_up).into(),
    })
}

fn poll_and_turn_on(conn: &mut Connection) -> Result<Poll, TvError> {
    let reply = conn.request(GET_POWER_STATE, json!({}))?;
    match classify(&reply) {
        Poll::On(state) => match conn.request(TURN_ON_SCREEN, json!({"standbyMode": "active"})) {
            Ok(_) => Ok(Poll::On(state)),
            // Ambiguous on its own, but the state above already proved the TV awake.
            Err(TvError::Rejected {
                code: Some(code), ..
            }) if code == "-102" => Ok(Poll::On(state)),
            Err(err @ TvError::Rejected { .. }) => Ok(Poll::ScreenOnFailed { state, err }),
            Err(err) => Err(err),
        },
        other => Ok(other),
    }
}

/// Mid-transition replies carry `processing`; their state cannot be trusted either way.
fn classify(reply: &Value) -> Poll {
    let state = power_state(reply).to_owned();
    let processing = reply
        .get("processing")
        .and_then(Value::as_str)
        .unwrap_or("");
    if !processing.is_empty() {
        Poll::Transition(format!("{state} ({processing})"))
    } else if AWAKE_STATES.contains(&state.as_str()) {
        Poll::On(state)
    } else {
        Poll::Standby(state)
    }
}

fn describe_power_state(reply: &Value) -> String {
    let state = reply
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    match reply.get("processing").and_then(Value::as_str) {
        Some(processing) => format!("state={state} processing={processing}"),
        None => format!("state={state}"),
    }
}

/// A paired TV, with the state lock held for as long as this lives.
struct Tv<'a> {
    dir: &'a StateDir,
    config: &'a Config,
    state: State,
    key: String,
    pin: CertPin,
    deadline: Instant,
    lookup: Lookup,
    lock: state::Lock,
}

impl<'a> Tv<'a> {
    fn open(
        dir: &'a StateDir,
        config: &'a Config,
        deadline: Instant,
        lookup: Lookup,
    ) -> Result<Self> {
        let lock = state::lock(dir, deadline.saturating_duration_since(Instant::now()))?;
        let state = State::load(dir)?;
        let (Some(key), Some(pin)) = (state.client_key.clone(), state.tv_cert_sha256) else {
            return Err(TvError::NotPaired.into());
        };
        Ok(Tv {
            dir,
            config,
            state,
            key,
            pin,
            deadline,
            lookup,
            lock,
        })
    }

    /// The TV's address: looked up (if allowed, within the time left), else the last that answered.
    fn ip(&self) -> Result<IpAddr, TvError> {
        self.find().map(|(ip, _)| ip)
    }

    fn find(&self) -> Result<(IpAddr, Source), TvError> {
        let wait = lookup_wait(self.deadline);
        addr::find(&self.config.host, self.state.last_ip, self.lookup, wait)
    }

    /// The address without any lookup: a configured IP, or the last that answered.
    fn cached_ip(&self) -> Option<IpAddr> {
        addr::find(
            &self.config.host,
            self.state.last_ip,
            Lookup::CachedOnly,
            Duration::ZERO,
        )
        .ok()
        .map(|(ip, _)| ip)
    }

    /// One connection: open with the pinned certificate, register without a prompt, run `f`.
    fn call<T>(
        &self,
        ip: IpAddr,
        f: impl FnOnce(&mut Connection) -> Result<T, TvError>,
    ) -> Result<T, TvError> {
        let mut conn = Connection::open(ip, Trust::Pinned(self.pin), self.deadline)?;
        conn.register(Some(&self.key), false)?;
        f(&mut conn)
    }

    /// Records the address that answered. The command already worked, so a failed save is only
    /// logged: the next run resolves the name again.
    fn remember(&mut self, ip: IpAddr) {
        if self.state.last_ip == Some(ip) {
            return;
        }
        self.state.last_ip = Some(ip);
        if let Err(err) = self
            .state
            .save(self.dir, &self.lock)
            .context("remembering the TV's address")
        {
            eprintln!("wl-lgtv: {err:#}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    use crate::tv::fake_tv::{self, accept_key, later, serve};
    use tungstenite::Message;
    use tungstenite::protocol::CloseFrame;
    use tungstenite::protocol::frame::coding::CloseCode;

    #[test]
    fn power_state_lines() {
        assert_eq!(
            describe_power_state(&json!({"state": "Active"})),
            "state=Active"
        );
        assert_eq!(
            describe_power_state(
                &json!({"state": "Active Standby", "processing": "Request Power Off"})
            ),
            "state=Active Standby processing=Request Power Off"
        );
        assert_eq!(describe_power_state(&json!({})), "state=unknown");
    }

    #[test]
    fn classify_follows_upstream() {
        for awake in AWAKE_STATES {
            assert!(matches!(classify(&json!({"state": awake})), Poll::On(s) if s == awake));
        }
        assert!(matches!(
            classify(&json!({"state": "Active Standby"})),
            Poll::Standby(s) if s == "Active Standby"
        ));
        assert!(matches!(
            classify(&json!({"state": "Something New"})),
            Poll::Standby(s) if s == "Something New"
        ));
        assert!(matches!(
            classify(&json!({"state": "Active", "processing": "Request Power Off"})),
            Poll::Transition(_)
        ));
    }

    #[test]
    fn standby_or_going_down_follows_aiowebostv() {
        let check = |reply: Value| standby_or_going_down(&reply);
        assert_eq!(check(json!({"state": "Active"})), None);
        assert_eq!(check(json!({"state": "Screen Off"})), None);
        assert_eq!(
            check(json!({"state": "Active", "processing": "Request Screen Saver"})),
            None
        );
        for processing in [
            "Request Power Off Logo",
            "Prepare Active Standby",
            "Suspend",
        ] {
            assert!(
                check(json!({"state": "Active", "processing": processing})).is_some(),
                "{processing}"
            );
        }
        for state in ["Active Standby", "Suspend", "Power Off", "Something New"] {
            assert_eq!(check(json!({"state": state})).as_deref(), Some(state));
        }
        assert!(check(json!({})).is_some());
    }

    #[test]
    fn on_retries_the_lookup_while_on_a_remembered_address() {
        let stale: IpAddr = "10.0.0.1".parse().unwrap();
        let fresh: IpAddr = "10.0.0.2".parse().unwrap();
        let mut target = Target::new(Some(stale));
        let lookups = Cell::new(0);
        let mut poll = |answer: Result<(IpAddr, Source), TvError>| {
            target.next(|| {
                lookups.set(lookups.get() + 1);
                answer
            })
        };
        // Poll 1 looks up and only gets the remembered address back; polls 2 and 3 do not look up.
        assert_eq!(poll(Ok((stale, Source::Remembered))).unwrap(), stale);
        assert_eq!(poll(Ok((fresh, Source::LookedUp))).unwrap(), stale);
        assert_eq!(poll(Ok((fresh, Source::LookedUp))).unwrap(), stale);
        assert_eq!(lookups.get(), 1);
        // Poll 4 looks up again and gets the new lease; after that, no more lookups.
        assert_eq!(poll(Ok((fresh, Source::LookedUp))).unwrap(), fresh);
        for _ in 0..5 {
            assert_eq!(poll(Err(TvError::TimedOut)).unwrap(), fresh);
        }
        assert_eq!(lookups.get(), 2);

        // Without any address, a failed lookup is the poll's error, and the next poll retries.
        let mut target = Target::new(None);
        assert!(target.next(|| Err(TvError::TimedOut)).is_err());
        assert_eq!(
            target.next(|| Ok((fresh, Source::LookedUp))).unwrap(),
            fresh
        );
    }

    #[test]
    fn cached_only_never_resolves_a_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path());
        let remembered: IpAddr = "10.0.0.1".parse().unwrap();
        let state = State {
            client_key: Some("key".into()),
            tv_cert_sha256: Some(CertPin([1; 32])),
            last_ip: Some(remembered),
        };
        state
            .save(&dir, &state::lock(&dir, Duration::ZERO).unwrap())
            .unwrap();
        // `localhost` would resolve to 127.0.0.1, so getting the remembered address proves no
        // lookup happened.
        let config = Config::parse("host = \"localhost\"\nmac = \"aa:bb:cc:dd:ee:ff\"\n").unwrap();
        let tv = Tv::open(&dir, &config, later(), Lookup::CachedOnly).unwrap();
        assert_eq!(tv.ip().unwrap(), remembered);
        drop(tv);
        let tv = Tv::open(&dir, &config, later(), Lookup::Resolve).unwrap();
        assert_eq!(tv.ip().unwrap(), "127.0.0.1".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn commands_without_pairing_are_not_paired() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path());
        let config = Config::parse("host = \"192.0.2.1\"\nmac = \"aa:bb:cc:dd:ee:ff\"\n").unwrap();
        for result in [
            status(&dir, &config, later()).map(drop),
            on(&dir, &config, later()).map(drop),
            off(&dir, &config, later(), Lookup::CachedOnly).map(drop),
            screen_off(&dir, &config, later()).map(drop),
        ] {
            let err = result.unwrap_err();
            assert!(
                matches!(err.downcast_ref::<TvError>(), Some(TvError::NotPaired)),
                "{err:#}"
            );
        }
    }

    /// Runs `wake_until_on` on a fake clock with scripted polls; returns the result, the number
    /// of packets sent and the number of polls made.
    fn run_wake(
        budget: Duration,
        script: Vec<Result<Poll, TvError>>,
    ) -> (Result<Woke>, usize, usize) {
        let start = Instant::now();
        let clock = Cell::new(start);
        let packets = Cell::new(0);
        let mut script = script.into_iter();
        let polls = Cell::new(0);
        let result = wake_until_on(
            start + budget,
            || clock.get(),
            |d| clock.set(clock.get() + d),
            || packets.set(packets.get() + 1),
            || {
                polls.set(polls.get() + 1);
                script
                    .next()
                    .unwrap_or(Ok(Poll::Standby("Active Standby".into())))
            },
        );
        (result, packets.get(), polls.get())
    }

    fn standby() -> Result<Poll, TvError> {
        Ok(Poll::Standby("Active Standby".into()))
    }

    fn rejected(code: &str) -> TvError {
        TvError::Rejected {
            what: TURN_ON_SCREEN.into(),
            code: Some(code.into()),
            text: "failed".into(),
        }
    }

    #[test]
    fn wake_loop_returns_as_soon_as_the_tv_is_on() {
        let (result, packets, polls) = run_wake(ON_BUDGET, vec![Ok(Poll::On("Screen Off".into()))]);
        let woke = result.unwrap();
        assert_eq!(
            woke,
            Woke {
                state: "Screen Off".into(),
                attempt: 1
            }
        );
        assert_eq!((packets, polls), (1, 1));
    }

    #[test]
    fn wake_loop_resends_only_when_the_packet_did_not_land() {
        let (result, packets, polls) = run_wake(
            ON_BUDGET,
            vec![
                Err(TvError::Unreachable("no route".into())), // resend
                standby(),                                    // resend
                Ok(Poll::Transition("Active (Request Active)".into())), // wait
                Ok(Poll::ScreenOnFailed {
                    state: "Active".into(),
                    err: rejected("-1"),
                }), // retry without a packet
                Ok(Poll::On("Active".into())),
            ],
        );
        assert_eq!(result.unwrap().attempt, 5);
        assert_eq!((packets, polls), (3, 5));
    }

    #[test]
    fn wake_loop_gives_up_at_once_on_what_waiting_cannot_fix() {
        let (result, _, polls) = run_wake(ON_BUDGET, vec![standby(), Err(TvError::NotPaired)]);
        let err = result.unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(TvError::NotPaired)));
        assert_eq!(polls, 2);
    }

    #[test]
    fn wake_loop_gives_up_after_its_attempts_with_the_last_error() {
        let (result, packets, polls) = run_wake(Duration::from_secs(600), vec![]);
        let err = result.unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(TvError::Unreachable(_))));
        assert!(format!("{err:#}").contains("Active Standby"), "{err:#}");
        assert_eq!(
            (packets, polls),
            (1 + WAKE_ATTEMPTS as usize, WAKE_ATTEMPTS as usize)
        );

        // A TV that kept refusing to turn its screen on is an error (exit 1), not unreachable.
        let script = (0..WAKE_ATTEMPTS)
            .map(|_| {
                Ok(Poll::ScreenOnFailed {
                    state: "Active".into(),
                    err: rejected("-1"),
                })
            })
            .collect();
        let (result, _, _) = run_wake(Duration::from_secs(600), script);
        let err = result.unwrap_err();
        assert!(matches!(err.downcast_ref(), Some(TvError::Rejected { .. })));
    }

    #[test]
    fn wake_loop_stops_at_the_deadline() {
        // Polls at 1..=5 s; a sixth would start at 6 s, past the 5.5 s deadline.
        let (result, _, polls) = run_wake(Duration::from_millis(5500), vec![]);
        assert!(result.is_err());
        assert_eq!(polls, 5);
    }

    /// What the fake TV does with one request.
    enum Answer {
        Reply(Value),
        Close1008,
    }

    /// A registered connection to a fake TV that answers every request with `answer`. The
    /// returned channel yields the URIs it was asked, once the connection is dropped.
    fn fake_tv(
        answer: impl Fn(&str) -> Answer + Send + 'static,
    ) -> (Connection, mpsc::Receiver<String>) {
        let (tx, rx) = mpsc::channel();
        let (addr, pin) = serve(move |ws| {
            accept_key(ws);
            while let Ok(msg) = ws.read() {
                let Message::Text(text) = msg else { continue };
                let req: Value = serde_json::from_str(&text).unwrap();
                let uri = req["uri"].as_str().unwrap().trim_start_matches("ssap://");
                tx.send(uri.to_owned()).unwrap();
                match answer(uri) {
                    Answer::Reply(payload) => fake_tv::send(
                        ws,
                        json!({"type": "response", "id": req["id"], "payload": payload}),
                    ),
                    Answer::Close1008 => {
                        let frame = CloseFrame {
                            code: CloseCode::Policy,
                            reason: "Try Again Later".into(),
                        };
                        let _ = ws.close(Some(frame));
                    }
                }
            }
        });
        let mut conn = Connection::open_at(addr, Trust::Pinned(pin), later()).unwrap();
        conn.register(Some("key"), false).unwrap();
        (conn, rx)
    }

    /// Runs `f` against a fake TV in power state `state`, whose other requests get `other`.
    fn against(
        state: Value,
        other: impl Fn() -> Answer + Send + 'static,
        f: fn(&mut Connection) -> Result<Outcome, TvError>,
    ) -> (Result<Outcome, TvError>, Vec<String>) {
        let (mut conn, asked) = fake_tv(move |uri| {
            if uri == GET_POWER_STATE {
                let mut reply = state.clone();
                reply["returnValue"] = json!(true);
                Answer::Reply(reply)
            } else {
                other()
            }
        });
        let result = f(&mut conn);
        drop(conn);
        (result, asked.iter().collect())
    }

    fn ok() -> Answer {
        Answer::Reply(json!({"returnValue": true}))
    }

    #[test]
    fn off_turns_off_an_awake_tv() {
        let (result, asked) = against(json!({"state": "Active"}), ok, turn_off);
        assert_eq!(result.unwrap(), Outcome::new(TvState::Standby, "TV off"));
        assert_eq!(asked, [GET_POWER_STATE, POWER_OFF]);
    }

    #[test]
    fn off_counts_a_tv_that_goes_away_without_a_reply_as_off() {
        let (result, asked) = against(json!({"state": "Active"}), || Answer::Close1008, turn_off);
        let outcome = result.unwrap();
        assert_eq!(outcome.state, TvState::Standby);
        assert!(outcome.text.starts_with("TV off"), "{outcome}");
        assert_eq!(asked, [GET_POWER_STATE, POWER_OFF]);
    }

    #[test]
    fn off_leaves_a_tv_in_or_going_to_standby_alone() {
        for state in [
            json!({"state": "Active Standby"}),
            json!({"state": "Active", "processing": "Request Power Off Logo"}),
        ] {
            let (result, asked) = against(state, ok, turn_off);
            let outcome = result.unwrap();
            assert_eq!(outcome.state, TvState::Standby);
            assert!(outcome.text.starts_with("TV already in standby"));
            assert_eq!(asked, [GET_POWER_STATE]);
        }
    }

    #[test]
    fn off_still_reports_a_refusal() {
        let refuse = || Answer::Reply(json!({"returnValue": false, "errorText": "denied"}));
        let (result, _) = against(json!({"state": "Active"}), refuse, turn_off);
        assert!(matches!(result, Err(TvError::Rejected { .. })));
    }

    #[test]
    fn screen_off_turns_off_an_awake_screen_only() {
        let (result, asked) = against(json!({"state": "Active"}), ok, turn_screen_off);
        assert_eq!(
            result.unwrap(),
            Outcome::new(TvState::ScreenOff, "TV screen off")
        );
        assert_eq!(asked, [GET_POWER_STATE, TURN_OFF_SCREEN]);

        let (result, asked) = against(json!({"state": "Screen Off"}), ok, turn_screen_off);
        assert_eq!(
            result.unwrap(),
            Outcome::new(TvState::ScreenOff, "TV screen already off")
        );
        assert_eq!(asked, [GET_POWER_STATE]);

        let (result, asked) = against(json!({"state": "Active Standby"}), ok, turn_screen_off);
        assert_eq!(result.unwrap().state, TvState::Standby);
        assert_eq!(asked, [GET_POWER_STATE]);
    }
}
