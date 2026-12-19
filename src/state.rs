// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! `state.toml`: what the program learns at run time and must remember.
//!
//! Holds a credential (the client key), so it is private (0600) and replaced atomically: write a
//! temp file, fsync, rename, fsync the directory. Both units write it, so every read-modify-write
//! happens while holding the [`Lock`], which [`State::save`] demands (DESIGN.md §5).

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::net::IpAddr;
use std::os::unix::fs::OpenOptionsExt;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::paths::StateDir;
use crate::tv::CertPin;

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// Issued by the TV at pairing; proves this client was accepted.
    pub client_key: Option<String>,
    /// SHA-256 of the TV's TLS certificate, recorded at pairing.
    pub tv_cert_sha256: Option<CertPin>,
    /// The TV's address the last time it answered; used when the name cannot be resolved.
    pub last_ip: Option<IpAddr>,
}

impl State {
    pub fn load(dir: &StateDir) -> Result<Self> {
        let path = dir.state();
        match std::fs::read_to_string(&path) {
            Ok(text) => {
                toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(err) => Err(err).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    pub fn save(&self, dir: &StateDir, _held: &Lock) -> Result<()> {
        let path = dir.state();
        let tmp = dir.path().join(".state.toml.tmp");
        let text = toml::to_string(self)?;
        let write = || -> std::io::Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            file.write_all(text.as_bytes())?;
            file.sync_all()?;
            std::fs::rename(&tmp, &path)?;
            File::open(dir.path())?.sync_all()
        };
        write().with_context(|| format!("cannot write {}", path.display()))
    }
}

/// The exclusive lock shared by both units (`flock` on `lock`); released when dropped.
pub struct Lock {
    _file: File,
}

/// Takes the lock, waiting up to `wait` for another wl-lgtv to finish with the TV.
pub fn lock(dir: &StateDir, wait: Duration) -> Result<Lock> {
    let path = dir.lock();
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)
        .with_context(|| format!("cannot open {}", path.display()))?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Lock { _file: file }),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => bail!(
                "another wl-lgtv is still using the TV after {} s ({} is locked)",
                wait.as_secs_f32(),
                path.display()
            ),
            Err(std::fs::TryLockError::Error(err)) => {
                return Err(err).with_context(|| format!("cannot lock {}", path.display()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn missing_file_is_empty_state_and_round_trips() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path());
        assert_eq!(State::load(&dir).unwrap(), State::default());

        let state = State {
            client_key: Some("abc123".into()),
            tv_cert_sha256: Some(CertPin([7; 32])),
            last_ip: Some("192.168.1.50".parse().unwrap()),
        };
        state
            .save(&dir, &lock(&dir, Duration::ZERO).unwrap())
            .unwrap();
        assert_eq!(State::load(&dir).unwrap(), state);
        let mode = std::fs::metadata(dir.state()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(!dir.path().join(".state.toml.tmp").exists());
    }

    #[test]
    fn lock_is_exclusive_and_waits_a_bounded_time() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = StateDir::new(tmp.path());
        let held = lock(&dir, Duration::ZERO).unwrap();
        let start = Instant::now();
        assert!(lock(&dir, Duration::from_millis(200)).is_err());
        assert!(start.elapsed() >= Duration::from_millis(200));
        drop(held);
        assert!(lock(&dir, Duration::ZERO).is_ok());
    }
}
