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
    send_to_port(mac, last_ip, WOL_PORT)
}

fn send_to_port(mac: &MacAddr, last_ip: Option<IpAddr>, port: u16) -> io::Result<()> {
    let packet = magic_packet(mac);
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    socket.set_broadcast(true)?;
    let broadcast = socket.send_to(&packet, (Ipv4Addr::BROADCAST, port));
    if let Some(ip @ IpAddr::V4(_)) = last_ip {
        socket.send_to(&packet, SocketAddr::new(ip, port))?;
    }
    broadcast.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn magic_packet_layout() {
        let mac = MacAddr([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        let packet = magic_packet(&mac);
        assert_eq!(packet[..6], [0xff; 6]);
        for repeat in packet[6..].as_chunks::<6>().0 {
            assert_eq!(*repeat, mac.0);
        }
    }

    #[test]
    fn send_reaches_the_last_address() {
        let mac = MacAddr([0xaa, 0xbb, 0xcc, 0xdd, 0xee, 0xff]);
        let tv = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        tv.set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let port = tv.local_addr().unwrap().port();
        // The broadcast half may fail in a sandbox without a network; only the unicast is checked.
        let _ = send_to_port(&mac, Some(Ipv4Addr::LOCALHOST.into()), port);
        let mut buf = [0; 200];
        let (len, _) = tv.recv_from(&mut buf).unwrap();
        assert_eq!(buf[..len], magic_packet(&mac));
    }
}
