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
    let args = [
        "list-jobs",
        "--no-legend",
        "--plain",
        "poweroff.target",
        "halt.target",
    ];
    let (success, jobs) = run("systemctl", &args, wait)?;
    // It exits 0 also when there are no jobs; a failure (no bus, refused) is no answer at all.
    if !success {
        bail!("systemctl list-jobs failed");
    }
    Ok(has_power_off_job(&jobs))
}

/// Whether the system is shutting down, when the session must not turn the TV back on.
pub fn stopping(wait: Duration) -> Result<bool> {
    // Exits non-zero for every state but "running", so the printed state is the answer; nothing
    // printed means it failed.
    let (_, state) = run("systemctl", &["is-system-running"], wait)?;
    match state.trim() {
        "" => bail!("systemctl is-system-running gave no answer"),
        state => Ok(state == "stopping"),
    }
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

/// Runs `program` and returns whether it succeeded and what it printed, killing it if it takes
/// longer than `wait`. Its error output goes to ours, so the journal shows why it failed.
fn run(program: &str, args: &[&str], wait: Duration) -> Result<(bool, String)> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .with_context(|| format!("cannot run {program}"))?;
    let deadline = Instant::now() + wait;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => sleep(Duration::from_millis(10)),
            outcome => {
                let _ = child.kill();
                let _ = child.wait();
                outcome?;
                bail!("{program} {} took longer than {wait:?}", args[0]);
            }
        }
    };
    let mut out = String::new();
    if let Some(mut stdout) = child.stdout.take() {
        stdout.read_to_string(&mut out)?;
    }
    Ok((status.success(), out))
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

    #[test]
    fn status_output_and_time_limit() {
        let wait = Duration::from_secs(5);
        assert_eq!(run("true", &[], wait).unwrap(), (true, String::new()));
        assert_eq!(run("false", &[], wait).unwrap(), (false, String::new()));
        let (ok, out) = run("sh", &["-c", "echo stopping; exit 3"], wait).unwrap();
        assert_eq!((ok, out.as_str()), (false, "stopping\n"));
        let start = Instant::now();
        assert!(run("sleep", &["5"], Duration::from_millis(100)).is_err());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(run("/nonexistent/systemctl", &[], wait).is_err());
    }
}
