// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Process exit codes. The numbers match upstream's `lgpowercontrol` so scripts written for it
//! keep working.

use std::process::ExitCode;

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Ok = 0,
    Error = 1,
    Unreachable = 2,
    NotPaired = 3,
}

impl From<Exit> for ExitCode {
    fn from(exit: Exit) -> Self {
        ExitCode::from(exit as u8)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_match_upstream() {
        assert_eq!(
            [Exit::Ok, Exit::Error, Exit::Unreachable, Exit::NotPaired].map(|e| e as u8),
            [0, 1, 2, 3]
        );
    }
}
