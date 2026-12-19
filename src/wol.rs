// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Wake-on-LAN: the "magic packet" that brings the TV out of standby. Needs only the MAC, no IP,
//! no pairing and no TLS (DESIGN.md §2).

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};

use crate::config::MacAddr;

const WOL_PORT: u16 = 9;

/// Six `0xff` bytes, then the MAC sixteen times.
pub fn magic_packet(mac: &MacAddr) -> [u8; 102] {
    let mut packet = [0xff; 102];
    for chunk in packet[6..].as_chunks_mut::<6>().0 {
        *chunk = mac.0;
    }
    packet
}

/// Sends the packet as a broadcast, which reaches a sleeping TV on the same subnet, and unicast to
/// the TV's last address, which reaches one across a router (as upstream does). Failures are
/// returned only for logging: callers resend every second anyway.
pub fn send(mac: &MacAddr, last_ip: Option<IpAddr>) -> io::Result<()> {
    let packet = magic_packet(mac);
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    let broadcast = socket.send_to(&packet, (Ipv4Addr::BROADCAST, WOL_PORT));
    if let Some(ip @ IpAddr::V4(_)) = last_ip {
        socket.send_to(&packet, SocketAddr::new(ip, WOL_PORT))?;
    }
    broadcast.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_layout() {
        let mac = MacAddr([0x30, 0x34, 0xdb, 0xc5, 0xb1, 0xce]);
        let packet = magic_packet(&mac);
        assert_eq!(packet[..6], [0xff; 6]);
        for repeat in packet[6..].as_chunks::<6>().0 {
            assert_eq!(*repeat, mac.0);
        }
    }
}
