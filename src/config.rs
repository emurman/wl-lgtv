// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! The user's configuration: `config.toml` in the state directory.
//!
//! Read-only to the program. Values the program learns at run time (the TV's IP, the client key,
//! the pinned public key) live in `state.toml` instead, so this file only ever holds what the user
//! typed. Every field validates itself while deserializing, so a `Config` that exists is valid.

use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::paths::StateDir;

/// Upstream's escalation delay: powering off 10 min after screen-off lands the TV in Always Ready
/// before its own ~13 min deep-standby timer fires (DESIGN.md §4).
const DEFAULT_STANDBY_DELAY_SECS: u64 = 600;

/// Longer delays are almost certainly typos, and unbounded ones overflow `Instant` arithmetic.
const MAX_STANDBY_DELAY_SECS: u64 = 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The TV's mDNS name (e.g. `LGwebOSTV.local`) or IP address.
    pub host: Host,
    /// The TV's MAC address, the target of the wake-on-LAN packet.
    pub mac: MacAddr,
    #[serde(default, rename = "standby_delay_secs")]
    standby_delay: StandbyDelay,
}

impl Config {
    pub fn load(dir: &StateDir) -> Result<Self> {
        let path = dir.config();
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => anyhow::bail!(
                "{} does not exist: create it with the TV's `host` and `mac` (see README)",
                path.display()
            ),
            Err(err) => return Err(err).with_context(|| format!("cannot read {}", path.display())),
        };
        Self::parse(&text).with_context(|| format!("invalid configuration in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        Ok(toml::from_str(text)?)
    }

    /// How long after screen-off the TV goes into standby; `None` means never.
    pub fn standby_delay(&self) -> Option<Duration> {
        self.standby_delay.0
    }
}

/// `standby_delay_secs` in the file: 0 means never, otherwise 1 s to 1 day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StandbyDelay(Option<Duration>);

impl Default for StandbyDelay {
    fn default() -> Self {
        Self(Some(Duration::from_secs(DEFAULT_STANDBY_DELAY_SECS)))
    }
}

impl<'de> Deserialize<'de> for StandbyDelay {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match u64::deserialize(deserializer)? {
            0 => Ok(Self(None)),
            secs if secs <= MAX_STANDBY_DELAY_SECS => Ok(Self(Some(Duration::from_secs(secs)))),
            secs => Err(serde::de::Error::custom(format!(
                "{secs} s is more than a day; use 0 to never put the TV into standby"
            ))),
        }
    }
}

/// Where the TV is: a literal IP address, or a name that is resolved while the system is running
/// (DESIGN.md §2). Written without scheme or port.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Host {
    Ip(IpAddr),
    Name(String),
}

impl FromStr for Host {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if let Ok(ip) = s.parse::<IpAddr>() {
            return Ok(Host::Ip(ip));
        }
        let is_name_char = |c: char| c.is_ascii_alphanumeric() || c == '-' || c == '.';
        if s.is_empty() || !s.chars().all(is_name_char) || s.starts_with(['.', '-']) {
            return Err(format!(
                "`{s}` is not a host name or IP address; write it without scheme or port, \
                 e.g. \"LGwebOSTV.local\" or \"192.168.1.50\""
            ));
        }
        Ok(Host::Name(s.to_owned()))
    }
}

impl fmt::Display for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Host::Ip(ip) => ip.fmt(f),
            Host::Name(name) => f.write_str(name),
        }
    }
}

impl<'de> Deserialize<'de> for Host {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

/// A MAC address, written `aa:bb:cc:dd:ee:ff` or `aa-bb-cc-dd-ee-ff`, any case. Only unicast
/// addresses: anything else can never be a wake-on-LAN target.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MacAddr(pub [u8; 6]);

impl FromStr for MacAddr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let invalid = || format!("`{s}` is not a MAC address like \"aa:bb:cc:dd:ee:ff\"");
        let separator = if s.contains(':') { ':' } else { '-' };
        let mut bytes = [0u8; 6];
        let mut parts = s.split(separator);
        for byte in &mut bytes {
            let part = parts.next().ok_or_else(invalid)?;
            // from_str_radix alone would accept "+3", so check the digits first.
            if part.len() != 2 || !part.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid());
            }
            *byte = u8::from_str_radix(part, 16).map_err(|_| invalid())?;
        }
        if parts.next().is_some() {
            return Err(invalid());
        }
        if bytes == [0; 6] || bytes[0] & 1 == 1 {
            return Err(format!(
                "`{s}` is not a device's MAC address (all-zero, broadcast or multicast)"
            ));
        }
        Ok(MacAddr(bytes))
    }
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let [a, b, c, d, e, g] = self.0;
        write!(f, "{a:02x}:{b:02x}:{c:02x}:{d:02x}:{e:02x}:{g:02x}")
    }
}

impl fmt::Debug for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MacAddr({self})")
    }
}

impl<'de> Deserialize<'de> for MacAddr {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff];

    fn err(text: &str) -> String {
        format!("{:#}", Config::parse(text).unwrap_err())
    }

    #[test]
    fn minimal_config_gets_default_standby_delay() {
        let config =
            Config::parse("host = \"LGwebOSTV.local\"\nmac = \"aa:bb:cc:dd:ee:ff\"\n").unwrap();
        assert_eq!(config.host, Host::Name("LGwebOSTV.local".into()));
        assert_eq!(config.mac, MacAddr(MAC));
        assert_eq!(config.standby_delay(), Some(Duration::from_secs(600)));
    }

    #[test]
    fn ip_host_dashed_mac_and_never_standby() {
        let config = Config::parse(
            "host = \"10.0.0.2\"\nmac = \"AA-BB-CC-DD-EE-FF\"\nstandby_delay_secs = 0\n",
        )
        .unwrap();
        assert_eq!(config.host, Host::Ip("10.0.0.2".parse().unwrap()));
        assert_eq!(config.mac, MacAddr(MAC));
        assert_eq!(config.standby_delay(), None);
        assert_eq!(
            "fe80::1".parse::<Host>().unwrap(),
            Host::Ip("fe80::1".parse().unwrap())
        );
    }

    #[test]
    fn host_rejects_scheme_port_and_whitespace() {
        for bad in [
            "",
            " tv.local ",
            "http://tv",
            "tv:3001",
            "tv/x",
            ".tv",
            "-tv",
            "t v",
        ] {
            assert!(bad.parse::<Host>().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn mac_rejects_malformed_input() {
        for bad in [
            "",
            "aa:bb:cc:dd:ee",
            "aa:bb:cc:dd:ee:ff:00",
            "aa:bb:cc:dd:ee:fg",
            "3:34:db:c5:b1:ce",
            "303:4:db:c5:b1:ce",
            "aa:bb-cc:dd:ee:ff",
            "+3:34:db:c5:b1:ce",
        ] {
            assert!(bad.parse::<MacAddr>().is_err(), "accepted {bad:?}");
        }
        assert_eq!(MacAddr(MAC).to_string(), "aa:bb:cc:dd:ee:ff");
    }

    #[test]
    fn mac_rejects_non_unicast() {
        for bad in [
            "00:00:00:00:00:00",
            "ff:ff:ff:ff:ff:ff",
            "01:00:5e:00:00:01",
        ] {
            assert!(bad.parse::<MacAddr>().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn errors_name_the_offending_field() {
        assert!(err("mac = \"aa:bb:cc:dd:ee:ff\"\n").contains("host"));
        assert!(err("host = \"tv\"\n").contains("mac"));
        assert!(err("host = \"tv\"\nmac = \"aa:bb:cc:dd:ee:ff\"\nhots = \"x\"\n").contains("hots"));
        assert!(err("host = \"tv\"\nmac = 123\n").contains("mac"));
        assert!(
            err("host = \"tv\"\nmac = \"aa:bb:cc:dd:ee:ff\"\nstandby_delay_secs = -1\n")
                .contains("standby_delay_secs")
        );
        assert!(
            err("host = \"tv\"\nmac = \"aa:bb:cc:dd:ee:ff\"\nstandby_delay_secs = \"600\"\n")
                .contains("standby_delay_secs")
        );
        assert!(err("host = \"tv\"\nmac = \"aa:bb:cc:dd:ee:ff\"\nstandby_delay_secs = 9223372036854775807\n")
            .contains("more than a day"));
    }

    #[test]
    fn load_names_the_file_and_hints_on_first_run() {
        let dir = tempfile::tempdir().unwrap();
        let dir = StateDir::new(dir.path());
        let msg = format!("{:#}", Config::load(&dir).unwrap_err());
        assert!(
            msg.contains("config.toml") && msg.contains("create it"),
            "{msg}"
        );

        std::fs::write(dir.config(), "host = \"tv\"\nmac = \"nope\"\n").unwrap();
        let msg = format!("{:#}", Config::load(&dir).unwrap_err());
        assert!(msg.contains("config.toml") && msg.contains("nope"), "{msg}");
    }
}
