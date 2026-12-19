// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! The operations behind the commands, built from `tv`, `wol`, `addr` and `state`. Each one holds
//! the state lock for its whole run, so the two units never talk to the TV at once (DESIGN.md §5).

use std::net::IpAddr;
use std::thread::sleep;
use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::addr;
use crate::config::Config;
use crate::paths::StateDir;
use crate::state::{self, State};
use crate::tv::{CertPin, Connection, Trust, TvError};
use crate::wol;

const GET_POWER_STATE: &str = "com.webos.service.tvpower/power/getPowerState";
const TURN_OFF_SCREEN: &str = "com.webos.service.tvpower/power/turnOffScreen";
const TURN_ON_SCREEN: &str = "com.webos.service.tvpower/power/turnOnScreen";
const POWER_OFF: &str = "system/turnOff";

/// Wake budget, ported from upstream: 15 polls one second apart cover the network coming back
/// after resume plus the TV itself (about 4 s from Always Ready, 5 s from deep standby, 10 s
/// without it), with room for a lost packet.
const WAKE_ATTEMPTS: u32 = 15;
const WAKE_INTERVAL: Duration = Duration::from_secs(1);

/// The only power states that mean the TV is awake; anything else, including states never seen
/// before, means it is not (upstream's `AWAKE_STATES`).
const AWAKE_STATES: [&str; 3] = ["Active", "Screen Off", "Screen Saver"];

/// How long a command waits for another one to finish with the TV: longer than `on`'s wake loop.
const LOCK_WAIT: Duration = Duration::from_secs(30);

/// Pairs with the TV (the user accepts a prompt on its screen) and pins its certificate.
///
/// Always a fresh pairing, also after a `KeyChanged`: the old key is never sent to a device whose
/// certificate is not the pinned one, and only the real TV can show the prompt.
pub fn pair(dir: &StateDir, config: &Config) -> Result<String> {
    let lock = state::lock(dir, LOCK_WAIT)?;
    // A broken state file must not block the one command that rewrites it.
    let old = State::load(dir).unwrap_or_else(|err| {
        eprintln!("wl-lgtv: {err:#}; pairing replaces it");
        State::default()
    });
    let ip = addr::resolve(&config.host)?;
    let mut conn = Connection::open(ip, Trust::FirstUse)?;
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
pub fn status(dir: &StateDir, config: &Config) -> Result<String> {
    let mut tv = Tv::open(dir, config)?;
    let ip = tv.ip()?;
    match tv.call(ip, |conn| conn.request(GET_POWER_STATE, json!({}))) {
        Ok(reply) => {
            tv.remember(ip)?;
            Ok(describe_power_state(&reply))
        }
        Err(TvError::Asleep) => Ok("state=Standby".into()),
        Err(err) => Err(err.into()),
    }
}

/// Wakes the TV and turns its screen on, following upstream's sequence: magic packet, then poll
/// once a second, resending the packet after every poll that does not find the TV awake; once it
/// is awake, turn the screen on (`-102`, "already on", counts as success).
pub fn on(dir: &StateDir, config: &Config) -> Result<String> {
    let mut tv = Tv::open(dir, config)?;
    let mut ip = tv.ip().ok();
    let wake = |ip: Option<IpAddr>| {
        if let Err(err) = wol::send(&config.mac, ip) {
            eprintln!("wl-lgtv: sending the wake-up packet failed: {err}");
        }
    };
    wake(ip);
    let mut last = String::from("no reply");
    for attempt in 1..=WAKE_ATTEMPTS {
        // Also gives the source time to be ready, which avoids a "No Signal" flash (upstream).
        sleep(WAKE_INTERVAL);
        // A name that did not resolve before the wake may resolve once the TV is up.
        let Some(target) = ip.or_else(|| tv.ip().ok()) else {
            wake(None);
            continue;
        };
        ip = Some(target);
        match tv.call(target, poll_and_turn_on) {
            Ok(Poll::On(state)) => {
                tv.remember(target)?;
                return Ok(format!(
                    "TV on (was {state}, attempt {attempt}/{WAKE_ATTEMPTS})"
                ));
            }
            Ok(Poll::Transition(state)) => last = state,
            Ok(Poll::Standby(state)) => {
                last = state;
                wake(ip);
            }
            // Nothing a few more seconds can fix: give up at once with the real reason.
            Err(err @ (TvError::NotPaired | TvError::KeyChanged { .. } | TvError::Tls(_))) => {
                return Err(err.into());
            }
            Err(err) => {
                last = err.to_string();
                wake(ip);
            }
        }
    }
    Err(TvError::Unreachable(format!(
        "the TV did not wake within {WAKE_ATTEMPTS} s (last: {last})"
    ))
    .into())
}

/// Puts the TV into standby. A TV that already is counts as success.
pub fn off(dir: &StateDir, config: &Config) -> Result<String> {
    command(dir, config, POWER_OFF, json!({}), "TV off")
}

/// Turns the TV's screen off and leaves the TV on, so the picture comes straight back.
pub fn screen_off(dir: &StateDir, config: &Config) -> Result<String> {
    // standbyMode "active" keeps the screen recoverable over the network; "passive" would not.
    command(
        dir,
        config,
        TURN_OFF_SCREEN,
        json!({"standbyMode": "active"}),
        "TV screen off",
    )
}

fn command(
    dir: &StateDir,
    config: &Config,
    uri: &str,
    payload: Value,
    done: &str,
) -> Result<String> {
    let mut tv = Tv::open(dir, config)?;
    let ip = tv.ip()?;
    match tv.call(ip, |conn| conn.request(uri, payload)) {
        Ok(_) => {
            tv.remember(ip)?;
            Ok(done.to_owned())
        }
        Err(TvError::Asleep) => Ok("TV already in standby".into()),
        Err(err) => Err(err.into()),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Poll {
    On(String),
    Transition(String),
    Standby(String),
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
            Err(err) => Err(err),
        },
        other => Ok(other),
    }
}

/// Mid-transition replies carry `processing`; their state cannot be trusted either way.
fn classify(reply: &Value) -> Poll {
    let state = reply
        .get("state")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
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
    lock: state::Lock,
}

impl<'a> Tv<'a> {
    fn open(dir: &'a StateDir, config: &'a Config) -> Result<Self> {
        let lock = state::lock(dir, LOCK_WAIT)?;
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
            lock,
        })
    }

    /// The configured host, falling back to the last address that answered.
    fn ip(&self) -> Result<IpAddr, TvError> {
        addr::resolve(&self.config.host).or_else(|err| self.state.last_ip.ok_or(err))
    }

    /// One connection: open with the pinned certificate, register without a prompt, run `f`.
    fn call<T>(
        &self,
        ip: IpAddr,
        f: impl FnOnce(&mut Connection) -> Result<T, TvError>,
    ) -> Result<T, TvError> {
        let mut conn = Connection::open(ip, Trust::Pinned(self.pin))?;
        conn.register(Some(&self.key), false)?;
        f(&mut conn)
    }

    fn remember(&mut self, ip: IpAddr) -> Result<()> {
        if self.state.last_ip != Some(ip) {
            self.state.last_ip = Some(ip);
            self.state.save(self.dir, &self.lock)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
            assert_eq!(classify(&json!({"state": awake})), Poll::On(awake.into()));
        }
        assert_eq!(
            classify(&json!({"state": "Active Standby"})),
            Poll::Standby("Active Standby".into())
        );
        assert_eq!(
            classify(&json!({"state": "Something New"})),
            Poll::Standby("Something New".into())
        );
        assert!(matches!(
            classify(&json!({"state": "Active", "processing": "Request Power Off"})),
            Poll::Transition(_)
        ));
    }

    #[test]
    fn commands_without_pairing_are_not_paired() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path());
        let config = Config::parse("host = \"192.0.2.1\"\nmac = \"30:34:db:c5:b1:ce\"\n").unwrap();
        for result in [
            status(&dir, &config),
            on(&dir, &config),
            off(&dir, &config),
            screen_off(&dir, &config),
        ] {
            let err = result.unwrap_err();
            assert!(
                matches!(err.downcast_ref::<TvError>(), Some(TvError::NotPaired)),
                "{err:#}"
            );
        }
    }
}
