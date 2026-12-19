// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Turning the configured host into an address. Caching and the shutdown rule (never resolve
//! during shutdown, DESIGN.md §2) arrive in a later piece.

use std::net::{IpAddr, ToSocketAddrs};

use crate::config::Host;
use crate::tv::{TvError, WSS_PORT};

/// Resolves a name through the system resolver (nss-mdns handles `.local`), preferring IPv4.
pub fn resolve(host: &Host) -> Result<IpAddr, TvError> {
    let name = match host {
        Host::Ip(ip) => return Ok(*ip),
        Host::Name(name) => name,
    };
    let addrs: Vec<IpAddr> = (name.as_str(), WSS_PORT)
        .to_socket_addrs()
        .map_err(|err| TvError::Unreachable(format!("cannot resolve {name}: {err}")))?
        .map(|addr| addr.ip())
        .collect();
    addrs
        .iter()
        .find(|ip| ip.is_ipv4())
        .or(addrs.first())
        .copied()
        .ok_or_else(|| TvError::Unreachable(format!("{name} resolved to no address")))
}
