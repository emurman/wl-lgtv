// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Two questions for systemd, asked through `systemctl` rather than a D-Bus library, which keeps
//! the binary small. Each answer must arrive within a time limit: at shutdown every second counts.

use std::io::Read;
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};

/// Whether a power-off or halt is queued, which tells a power-off from a reboot (DESIGN.md §3).
pub fn powering_off(wait: Duration) -> Result<bool> {
    let jobs = systemctl(
        &[
            "list-jobs",
            "--no-legend",
            "--plain",
            "poweroff.target",
            "halt.target",
        ],
        wait,
    )?;
    Ok(has_power_off_job(&jobs))
}

/// Whether the system is shutting down, when the session must not turn the TV back on.
pub fn stopping(wait: Duration) -> Result<bool> {
    // Exits non-zero for every state but "running"; the printed state is the answer.
    Ok(systemctl(&["is-system-running"], wait)?.trim() == "stopping")
}

/// `list-jobs` prints one `ID UNIT TYPE STATE` line per job.
fn has_power_off_job(jobs: &str) -> bool {
    jobs.lines().any(|line| {
        matches!(
            line.split_whitespace().nth(1),
            Some("poweroff.target" | "halt.target")
        )
    })
}

/// Runs `systemctl` and returns what it printed, killing it if it takes longer than `wait`.
fn systemctl(args: &[&str], wait: Duration) -> Result<String> {
    let mut child = Command::new("systemctl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("cannot run systemctl")?;
    let deadline = Instant::now() + wait;
    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("systemctl {} took longer than {wait:?}", args[0]);
        }
        sleep(Duration::from_millis(10));
    }
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout.read_to_string(&mut out)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn power_off_jobs_are_recognised() {
        assert!(has_power_off_job("1234 poweroff.target start waiting\n"));
        assert!(has_power_off_job("17 halt.target start waiting\n"));
        assert!(!has_power_off_job(""));
        assert!(!has_power_off_job("99 reboot.target start waiting\n"));
    }
}
