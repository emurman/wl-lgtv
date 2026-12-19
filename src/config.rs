// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! The user's configuration: `config.toml` in the state directory.
//!
//! Read-only to the program. Values the program learns at run time (the TV's IP, the client key,
//! the pinned public key) live in `state.toml` instead, so this file only ever holds what the user
//! typed.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

/// Where both units keep their files (DESIGN.md §5: on the root filesystem, not in `/home`).
pub const DEFAULT_DIR: &str = "/var/lib/wl-lgtv";
pub const FILE_NAME: &str = "config.toml";

/// Upstream's escalation delay: powering off 10 min after screen-off lands the TV in Always Ready
/// before its own ~13 min deep-standby timer fires (DESIGN.md §4).
const DEFAULT_STANDBY_DELAY_SECS: u64 = 600;

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The TV's mDNS name (e.g. `LGwebOSTV.local`) or IP address.
    pub host: String,
    /// The TV's MAC address, the target of the wake-on-LAN packet.
    pub mac: MacAddr,
    /// Seconds between the TV's screen going off and the TV going into standby; 0 = never.
    #[serde(default = "default_standby_delay_secs")]
    pub standby_delay_secs: u64,
}

fn default_standby_delay_secs() -> u64 {
    DEFAULT_STANDBY_DELAY_SECS
}

impl Config {
    pub fn path(dir: &Path) -> PathBuf {
        dir.join(FILE_NAME)
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = Self::path(dir);
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("invalid configuration in {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Config = toml::from_str(text)?;
        if config.host.trim().is_empty() {
            bail!("`host` is empty: set it to the TV's name (e.g. \"LGwebOSTV.local\") or IP");
        }
        Ok(config)
    }
}

/// A MAC address, written `aa:bb:cc:dd:ee:ff` or `aa-bb-cc-dd-ee-ff`, any case.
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
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MAC: [u8; 6] = [0x30, 0x34, 0xdb, 0xc5, 0xb1, 0xce];

    #[test]
    fn minimal_config_gets_default_standby_delay() {
        let config =
            Config::parse("host = \"LGwebOSTV.local\"\nmac = \"30:34:db:c5:b1:ce\"\n").unwrap();
        assert_eq!(config.host, "LGwebOSTV.local");
        assert_eq!(config.mac, MacAddr(MAC));
        assert_eq!(config.standby_delay_secs, 600);
    }

    #[test]
    fn standby_delay_zero_is_allowed() {
        let config = Config::parse(
            "host = \"10.0.0.2\"\nmac = \"30:34:db:c5:b1:ce\"\nstandby_delay_secs = 0\n",
        )
        .unwrap();
        assert_eq!(config.standby_delay_secs, 0);
    }

    #[test]
    fn mac_accepts_dashes_and_upper_case() {
        assert_eq!(
            "30-34-DB-C5-B1-CE".parse::<MacAddr>().unwrap(),
            MacAddr(MAC)
        );
        assert_eq!(MacAddr(MAC).to_string(), "30:34:db:c5:b1:ce");
    }

    #[test]
    fn mac_rejects_malformed_input() {
        for bad in [
            "",
            "30:34:db:c5:b1",
            "30:34:db:c5:b1:ce:00",
            "30:34:db:c5:b1:cg",
            "3:34:db:c5:b1:ce",
            "303:4:db:c5:b1:ce",
            "30:34-db:c5:b1:ce",
            "+3:34:db:c5:b1:ce",
        ] {
            assert!(bad.parse::<MacAddr>().is_err(), "accepted {bad:?}");
        }
    }

    #[test]
    fn missing_or_empty_fields_are_errors() {
        assert!(Config::parse("mac = \"30:34:db:c5:b1:ce\"\n").is_err());
        assert!(Config::parse("host = \"LGwebOSTV.local\"\n").is_err());
        assert!(Config::parse("host = \"  \"\nmac = \"30:34:db:c5:b1:ce\"\n").is_err());
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let err = Config::parse("host = \"tv\"\nmac = \"30:34:db:c5:b1:ce\"\nhots = \"x\"\n")
            .unwrap_err();
        assert!(format!("{err:#}").contains("hots"), "{err:#}");
    }

    #[test]
    fn load_names_the_file_in_errors() {
        let dir = tempfile::tempdir().unwrap();
        let err = Config::load(dir.path()).unwrap_err();
        assert!(format!("{err:#}").contains("config.toml"), "{err:#}");

        std::fs::write(Config::path(dir.path()), "host = \"tv\"\nmac = \"nope\"\n").unwrap();
        let err = Config::load(dir.path()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("config.toml") && msg.contains("nope"), "{msg}");
    }
}
