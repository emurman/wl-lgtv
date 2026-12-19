// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! wl-lgtv: event-driven power control for an LG webOS TV used as a Wayland monitor.
//!
//! See `docs/DESIGN.md` for the decisions behind the module layout.

pub mod addr;
pub mod cli;
pub mod config;
pub mod dpms;
pub mod exit;
pub mod ops;
pub mod paths;
pub mod policy;
pub mod power;
pub mod session;
pub mod state;
pub mod system;
pub mod tv;
pub mod wol;
