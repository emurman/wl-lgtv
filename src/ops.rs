// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! The operations behind the commands, built from `tv`, `addr` and `state`. Each one holds the
//! state lock for its whole run (DESIGN.md §5). `on`, `off` and `screen-off` arrive in the next
//! piece.

use std::time::Duration;

use anyhow::Result;
use serde_json::{Value, json};

use crate::addr;
use crate::config::Config;
use crate::paths::StateDir;
use crate::state::{self, State};
use crate::tv::{Connection, Trust, TvError};

const GET_POWER_STATE: &str = "com.webos.service.tvpower/power/getPowerState";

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
    let lock = state::lock(dir, LOCK_WAIT)?;
    let mut state = State::load(dir)?;
    let (key, pin) = match (state.client_key.clone(), state.tv_cert_sha256) {
        (Some(key), Some(pin)) => (key, pin),
        _ => return Err(TvError::NotPaired.into()),
    };
    let ip = addr::resolve(&config.host)?;
    let reply = Connection::open(ip, Trust::Pinned(pin)).and_then(|mut conn| {
        conn.register(Some(&key), false)?;
        conn.request(GET_POWER_STATE, json!({}))
    });
    let reply = match reply {
        Ok(reply) => reply,
        Err(TvError::Asleep) => return Ok("state=Standby".into()),
        Err(err) => return Err(err.into()),
    };
    if state.last_ip != Some(ip) {
        state.last_ip = Some(ip);
        state.save(dir, &lock)?;
    }
    Ok(describe_power_state(&reply))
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
    fn status_without_pairing_is_not_paired() {
        let tmp = tempfile::tempdir().unwrap();
        let config = Config::parse("host = \"192.0.2.1\"\nmac = \"aa:bb:cc:dd:ee:ff\"\n").unwrap();
        let err = status(&StateDir::new(tmp.path()), &config).unwrap_err();
        assert!(
            matches!(err.downcast_ref::<TvError>(), Some(TvError::NotPaired)),
            "{err:#}"
        );
    }
}
