// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Finding the TV's address. A name is resolved while the system is running, with a time limit,
//! and the address that last answered is the fallback. Shutdown never resolves: avahi, which
//! answers `.local` names, may already be gone (DESIGN.md §2).

use std::net::{IpAddr, ToSocketAddrs};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::config::Host;
use crate::tv::{TvError, WSS_PORT};

/// The most a lookup may take. A `.local` name the network knows resolves in milliseconds; one
/// it does not know makes nss-mdns wait about five seconds before failing.
pub const LOOKUP_WAIT: Duration = Duration::from_secs(3);

/// Whether a name may be resolved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    /// Resolve it, falling back to the last address that answered.
    Resolve,
    /// Never resolve: only a configured IP or the last address that answered. For shutdown.
    CachedOnly,
}

/// Where an address came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The configuration names an IP.
    Configured,
    /// A lookup just now.
    LookedUp,
    /// The address that last answered, when no lookup was allowed or it failed. Possibly stale.
    Remembered,
}

/// The address to try: a configured IP as is; for a name, a lookup bounded by `wait` if allowed,
/// else (or if it fails) `last`, the address that last answered.
pub fn find(
    host: &Host,
    last: Option<IpAddr>,
    lookup: Lookup,
    wait: Duration,
) -> Result<(IpAddr, Source), TvError> {
    find_with(host, last, lookup, |name| resolve_name(name, wait))
}

fn find_with(
    host: &Host,
    last: Option<IpAddr>,
    lookup: Lookup,
    resolve: impl FnOnce(&str) -> Result<IpAddr, TvError>,
) -> Result<(IpAddr, Source), TvError> {
    let remembered = |err| last.map(|ip| (ip, Source::Remembered)).ok_or(err);
    match (host, lookup) {
        (Host::Ip(ip), _) => Ok((*ip, Source::Configured)),
        (Host::Name(name), Lookup::Resolve) => resolve(name)
            .map(|ip| (ip, Source::LookedUp))
            .or_else(remembered),
        (Host::Name(name), Lookup::CachedOnly) => remembered(TvError::Unreachable(format!(
            "no remembered address for {name}, and names are not resolved during shutdown"
        ))),
    }
}

/// A fresh lookup with no fallback, for `pair`: the address it records must be the TV's now.
pub fn resolve(host: &Host, wait: Duration) -> Result<IpAddr, TvError> {
    match host {
        Host::Ip(ip) => Ok(*ip),
        Host::Name(name) => resolve_name(name, wait),
    }
}

/// Resolves through the system resolver (nss-mdns handles `.local`), preferring IPv4. The
/// resolver cannot be interrupted, so it runs on its own thread; one that outlives `wait` is left
/// to finish on its own and its answer is dropped.
fn resolve_name(name: &str, wait: Duration) -> Result<IpAddr, TvError> {
    // The command's deadline has passed: not worth a thread.
    if wait.is_zero() {
        return Err(TvError::TimedOut);
    }
    let owned = name.to_owned();
    match within(wait, move || lookup_system(&owned)) {
        Ok(Some(result)) => result,
        Ok(None) => Err(TvError::Unreachable(format!(
            "resolving {name} took longer than {} s",
            wait.as_secs_f32()
        ))),
        Err(err) => Err(TvError::Unreachable(format!(
            "cannot start resolving {name}: {err}"
        ))),
    }
}

/// Resolver threads still running, abandoned ones included, and the most allowed. The session
/// runs for days; a resolver that hangs must not leave a new thread behind on every retry.
static RUNNING: AtomicUsize = AtomicUsize::new(0);
const MAX_RUNNING: usize = 4;

/// Runs `f` on its own thread; `None` if it has not finished within `wait`.
fn within<T: Send + 'static>(
    wait: Duration,
    f: impl FnOnce() -> T + Send + 'static,
) -> std::io::Result<Option<T>> {
    /// One running lookup; released when dropped, also by a panic or a thread that never started.
    struct Slot;
    impl Drop for Slot {
        fn drop(&mut self) {
            RUNNING.fetch_sub(1, Ordering::SeqCst);
        }
    }
    let previous = RUNNING.fetch_add(1, Ordering::SeqCst);
    let slot = Slot;
    if previous >= MAX_RUNNING {
        return Err(std::io::Error::other("earlier lookups are still running"));
    }
    let (tx, rx) = mpsc::channel();
    thread::Builder::new()
        .name("resolve".into())
        .spawn(move || {
            let _slot = slot;
            // The receiver is gone if we stopped waiting; nothing to do then.
            let _ = tx.send(f());
        })?;
    Ok(rx.recv_timeout(wait).ok())
}

fn lookup_system(name: &str) -> Result<IpAddr, TvError> {
    let addrs: Vec<IpAddr> = (name, WSS_PORT)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn name() -> Host {
        "LGwebOSTV.local".parse().unwrap()
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn never(_: &str) -> Result<IpAddr, TvError> {
        panic!("must not resolve")
    }

    #[test]
    fn a_configured_ip_is_used_as_is() {
        let host = Host::Ip(ip("192.168.1.5"));
        for lookup in [Lookup::Resolve, Lookup::CachedOnly] {
            let found = find_with(&host, Some(ip("10.0.0.1")), lookup, never).unwrap();
            assert_eq!(found, (ip("192.168.1.5"), Source::Configured));
        }
    }

    #[test]
    fn a_name_resolves_and_falls_back_to_the_last_address() {
        let resolved = find_with(&name(), Some(ip("10.0.0.1")), Lookup::Resolve, |_| {
            Ok(ip("192.168.1.5"))
        });
        assert_eq!(resolved.unwrap(), (ip("192.168.1.5"), Source::LookedUp));

        let failed = |_: &str| Err(TvError::Unreachable("no avahi".into()));
        let fallback = find_with(&name(), Some(ip("10.0.0.1")), Lookup::Resolve, failed);
        assert_eq!(fallback.unwrap(), (ip("10.0.0.1"), Source::Remembered));
        assert!(matches!(
            find_with(&name(), None, Lookup::Resolve, failed),
            Err(TvError::Unreachable(why)) if why == "no avahi"
        ));
    }

    #[test]
    fn shutdown_never_resolves() {
        let found = find_with(&name(), Some(ip("10.0.0.1")), Lookup::CachedOnly, never);
        assert_eq!(found.unwrap(), (ip("10.0.0.1"), Source::Remembered));
        assert!(matches!(
            find_with(&name(), None, Lookup::CachedOnly, never),
            Err(TvError::Unreachable(_))
        ));
    }

    #[test]
    fn a_slow_lookup_is_abandoned() {
        let start = Instant::now();
        let slow = within(Duration::from_millis(50), || {
            thread::sleep(Duration::from_secs(2));
        });
        assert!(slow.unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(1));
        assert_eq!(within(Duration::from_secs(2), || 7).unwrap(), Some(7));
        assert!(matches!(
            resolve_name("localhost", Duration::ZERO),
            Err(TvError::TimedOut)
        ));
    }

    #[test]
    fn localhost_resolves_to_ipv4() {
        let found = resolve(&"localhost".parse().unwrap(), Duration::from_secs(5)).unwrap();
        assert_eq!(found, ip("127.0.0.1"));
    }
}
