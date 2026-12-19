// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! The state directory and the files in it (DESIGN.md §5).

use std::path::{Path, PathBuf};

/// Default location: on the root filesystem, so the shutdown path never depends on `/home`.
pub const DEFAULT_DIR: &str = "/var/lib/wl-lgtv";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StateDir(PathBuf);

impl StateDir {
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self(dir.into())
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Written by the user; read-only to the program.
    pub fn config(&self) -> PathBuf {
        self.0.join("config.toml")
    }

    /// Client key, last good IP, pinned TV public key; written by the program.
    pub fn state(&self) -> PathBuf {
        self.0.join("state.toml")
    }

    /// `flock`ed around TV operations and state updates, shared by both units.
    pub fn lock(&self) -> PathBuf {
        self.0.join("lock")
    }
}
