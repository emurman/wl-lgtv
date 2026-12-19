// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! The operations behind the commands, built from `tv`, `addr` and `state`. Each one holds the
//! state lock for its whole run (DESIGN.md §5). `on`, `off` and `screen-off` arrive in the next
//! piece.

use anyhow::Result;
use serde_json::{Value, json};

use crate::addr;
use crate::config::Config;
use crate::paths::StateDir;
use crate::state::{self, State};
use crate::tv::{Connection, Trust, TvError};

const GET_POWER_STATE: &str = "com.webos.service.tvpower/power/getPowerState";

/// Pairs with the TV (the user accepts a prompt on its screen) and pins its certificate.
/// With `repin`, keeps the existing pairing and only records the TV's current certificate.
pub fn pair(dir: &StateDir, config: &Config, repin: bool) -> Result<String> {
    let _lock = state::lock(dir)?;
    let mut state = State::load(dir)?;
    let ip = addr::resolve(&config.host)?;
    let mut conn = Connection::open(ip, Trust::FirstUse)?;
    if repin {
        // Registering with the existing key, without a prompt, proves this is the paired TV.
        let key = state.client_key.clone().ok_or(TvError::NotPaired)?;
        conn.register(Some(&key), false)?;
    } else {
        eprintln!("Accept the prompt on the TV's screen (waiting up to two minutes)...");
        state.client_key = Some(conn.register(None, true)?);
    }
    state.tv_cert_sha256 = Some(conn.cert());
    state.last_ip = Some(ip);
    state.save(dir)?;
    Ok(format!(
        "paired with {} ({ip}), certificate {}",
        config.host,
        conn.cert()
    ))
}

/// The TV's power state as `state=...`, like upstream's `status`. A TV in standby answers with
/// "Try Again Later", which is reported as `state=Standby` rather than as an error.
pub fn status(dir: &StateDir, config: &Config) -> Result<String> {
    let _lock = state::lock(dir)?;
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
        state.save(dir)?;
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
        let config = Config::parse("host = \"192.0.2.1\"\nmac = \"30:34:db:c5:b1:ce\"\n").unwrap();
        let err = status(&StateDir::new(tmp.path()), &config).unwrap_err();
        assert!(
            matches!(err.downcast_ref::<TvError>(), Some(TvError::NotPaired)),
            "{err:#}"
        );
    }
}
