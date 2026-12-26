# Design notes

Decisions that are easy to undo by accident. Each one has the reason and the evidence behind it,
so a future change can weigh what it gives up.

## 1. Follow the desktop's own screen power state, keep no idle timer

wl-lgtv does not measure idleness. The desktop already decides when the screen goes off (KDE:
*System Settings → Power Management → Turn off screen*), and wl-lgtv follows that decision:

- Screen off → TV screen off. Ten minutes later → TV power off (standby, see 4).
- Screen on → TV on.

The signal comes from the compositor as an event, not from polling:

- KDE Plasma (KWin): `org_kde_kwin_dpms`. One `org_kde_kwin_dpms` object per `wl_output`; its
  `mode` event reports `0` On, `1` Standby, `2` Suspend, `3` Off, followed by `done`.
- wlroots compositors (Sway, Hyprland, …): `zwlr_output_power_management_v1`. Not implemented yet.

**Why not `ext-idle-notify-v1`:** it reports *user* idleness after a timeout the client must
choose, which would be a second idle setting next to the desktop's, free to drift from it.

**Why not upstream's approach:** lgpowercontrol polls `/sys/class/drm/card*-*/dpms` every second
from a root service, and `kscreen-doctor -o` every five seconds for the dim state. That is the
right trade-off for a root service that must work on any desktop, X11 included. wl-lgtv runs inside
the Wayland session and drops the dim warning, so it can wait for events instead.

**Tested** on KDE Plasma 6.8 with an NVIDIA GPU and an LG C5: `Off` arrived about 0.3 s after the
screen was blanked and `On` within 0.05 s of it waking. KWin sent `Off` twice for one blank, so
**repeated modes must be deduplicated.** Between events the listener uses no CPU.

## 2. Configure by name, never resolve at shutdown

The TV is configured by mDNS name (`LGwebOSTV.local`) plus MAC, so nobody has to maintain an IP
address. Wake-on-LAN needs only the MAC. Everything else needs an IP, which is resolved **while the
system is running** and remembered in the state file. Shutdown uses the remembered IP and never
resolves.

**Why:** with upstream configured by name (`LGTV_IP="LGwebOSTV.local"`), the TV stayed on at
shutdown. On Fedora, `avahi-daemon` (which answers `.local` lookups) stopped about five seconds
before upstream's TV-off step ran, so the name no longer resolved and the step gave up with
"unreachable". Configured with a plain IP, the same shutdown turned the TV off.

## 3. Turn the TV off when the unit stops, not from a shutdown oneshot

Boot and shutdown are handled by one system unit, `Type=oneshot` with `RemainAfterExit=yes`: TV on
in `ExecStart`, TV off in `ExecStopPost`. It is ordered
`After=network-online.target NetworkManager.service avahi-daemon.service dbus.service`. systemd stops units in
reverse start order, so this one stops **before** NetworkManager and avahi go down.

- **The off runs in `ExecStopPost`, not `ExecStop`.** systemd skips `ExecStop` for a unit whose
  start failed, timed out or was still running, so a power-off during a slow boot-time wake would
  leave the TV on. `ExecStopPost` runs in all of those cases. The start command also logs its
  error and exits 0 (and `ExecStart=-…`). `TimeoutStartSec=60`, `TimeoutStopSec=15`.
- **Only power-off turns the TV off.** `power stop` asks systemd (`systemctl list-jobs` for
  `poweroff.target` and `halt.target`, within 2 s) and turns the TV off only when one of them has a job. A
  reboot, kexec, soft-reboot, manual `systemctl stop` or package upgrade leaves the TV alone. If
  the query fails (no answer in time, or `systemctl` exits with an error) it turns the TV off
  anyway: a wrong off during a reboot is undone by the next boot.
- **Known limit:** if the screen woke moments before a power-off, the TV may still be booting
  from the wake packet when `power stop` asks it. It then answers "Try Again Later", which counts
  as already in standby, and it finishes waking after the PC is off. This needs a screen wake and
  a power-off within about five seconds of each other.
- **A refused off is tried twice more, a second apart.** The TV's control service can be down while
  the TV is on; the TV then refuses the connection at once (seen on the C5, 2026-12-26). The
  retries add about 2 s, 4 s at most: someone is waiting to see whether the TV goes off. A try
  that times out is not repeated.
- When that fails too, it logs "TV left on, nothing will retry", because nothing will.

**Why:** upstream's shutdown oneshot is ordered only against `network.target`, and in testing it
started while NetworkManager was already quitting. It worked with a plain IP, but as a race,
not a guarantee.

## 4. Facts about the TV

Observed on an LG C5 (2025), unless a source is given.

- Pairing uses an **unsigned** registration manifest. webOS 26 rejects the signed one every
  client inherited ("403 Pairing rejected: blacklisted certificate detected"); see upstream's
  `manifest.py`.
- In standby the TV answers the websocket on port 3001 by closing it with **1008 "Try Again
  Later (EWS)"**. Treat that as "asleep", not as an error.
- Wake from standby by magic packet: **~5 s** until the TV reports `Active`.
- C-series TVs drop into deep standby by themselves ~13 min after screen off and ignore
  connections while they get there. Powering off at 10 min lands in Always Ready instead, which
  wakes faster (upstream `monitor.py`).
- HDMI-CEC is not an option for this use: desktop GPUs, GeForce included, expose no CEC device
  (`/dev/cec*` is absent), and inline USB-CEC adapters cannot carry 4K 144 Hz HDR.

## 5. Architecture

### Processes

One binary in two roles, both running as the **desktop user, never root**. Root is needed only to
install the system unit.

| Role | Unit | Started by | Does |
|---|---|---|---|
| `wl-lgtv power start` / `stop` | system unit `wl-lgtv-power.service`, `User=<user>` | boot | TV on at boot, TV off at power-off (rules 2–3). Runs only at those two moments. |
| `wl-lgtv session` | user unit `wl-lgtv-session.service`, `Restart=on-failure` | graphical login | Long-running. Follows the compositor's screen power state (rule 1). |

Shared state lives in **`/var/lib/wl-lgtv/`**, created by the power unit's
`StateDirectory=wl-lgtv` and owned by the user. It sits on the root filesystem, which stays
mounted until after every unit has stopped, so the shutdown path never depends on `/home`
(often a separate mount, as in Fedora's default layout), and it exists before anyone logs in.

- `config.toml`: TV host (name or IP), MAC, standby delay (default 600 s, `0` = never). Written by
  the user, read-only to the program.
- `state.toml`: client key, last good IP, pinned TV certificate (SHA-256). Mode 0600 in a 0700 directory.
- `lock`: `flock`ed around every TV operation and every state read-modify-write, so the two
  processes neither talk to the TV at once nor lose each other's state updates.

The CLI subcommands (`pair`, `status`, `on`, `off`, `screen-off`) use the same code.

### Synchronous by design

Everything happens one step at a time, so there is no async runtime: plain threads, blocking I/O
and `std::sync::mpsc`. The session's main loop waits on its channel with `recv_timeout(next
deadline)`, executes TV operations itself (blocking, up to ~20 s for a wake), and afterwards drains
the channel keeping only the latest screen state, so on/off flapping during a wake does not queue
up stale work. A queued `Resumed` is kept and applied after the action's result.

### Modules

| Module | Kind | Responsibility |
|---|---|---|
| `config`, `state` | I/O | Load config; load and atomically save state (temp file, fsync, rename, under the lock). |
| `addr` | pure-ish | Find the TV's address: a configured IP as is; a name resolved with a 3 s limit (the resolver runs on its own thread, abandoned if late), falling back to the last address that answered. `Lookup::CachedOnly` never resolves (shutdown path, rule 2). Returns the IP and where it came from; `ops` stores it only after the TV accepted our client key. A 1008 refusal comes before that check, so it could be another LG TV with the same certificate and is not stored. `on` sends its first packet before any lookup, and while it only has the remembered address it retries the lookup every third poll (every poll if it has none). |
| `wol` | I/O | Magic packet to `255.255.255.255:9`, and unicast to the TV's address when one is known. |
| `tv` | I/O | webOS client: TLS websocket to `:3001` with explicit connect and read timeouts, unsigned registration manifest, request/response by id. Typed errors: `Asleep` (close 1008), `Unreachable`, `NotPaired`, `KeyChanged`, `Rejected`, `Protocol`. |
| `ops` | I/O | `on`, `off`, `screen_off`, `status`, built from `tv` + `wol` + `addr`, holding the lock. `on` ports upstream's wake sequence: magic packet, poll up to 15 × 1 s and resend the packet after every failed poll, treat `Active`/`Screen Off`/`Screen Saver` as awake, wait out `processing`, then `turn_screen_on` with `-102` counted as success. `off` and `screen_off` ask the power state first: a TV in standby or announcing a shutdown in `processing` (aiowebostv's phrases) is left alone, since `turnOff` could wake it, and `screen_off` on a screen that is already off is success. `off` waits only 2 s for `turnOff`'s reply; a TV that goes away without one counts as off (bscpylgtv). |
| `policy` | **pure** | Reconciler, no I/O and no clock reads. Holds the **desired** TV state (from screen events and the standby deadline) and the **last confirmed** one (from action results). Events: `Screen(On/Off)` (repeats ignored, so they do not restart the standby timer), `Resumed` (forgets the confirmed state), `Done(state)`, `Failed(Retry/Fatal)`. `decide(now)` returns the next action, if any, and when to ask again; time is passed in as a `CLOCK_BOOTTIME` reading. One action at a time. A TV in standby counts as having its screen off, so it is never woken just to blank it. A failed action is retried with backoff (5 s, 15 s, 60 s, then every 5 min) for as long as desired and confirmed differ; a new desired state is tried at once. Not paired, a changed certificate or a TLS failure is fatal: no retries until the desired state changes or a resume, which picks up a `pair` done meanwhile. |
| `dpms` | I/O | KWin `org_kde_kwin_dpms` listener on its own thread; sends `Screen(..)` into the channel. On if any output is on; zero outputs means no information, so the desired state is left unchanged. Losing the Wayland connection ends the thread, which ends the process with an error (systemd restarts it). |
| `sleep` | I/O | **Not built**: suspend is out of scope for now. It would listen for logind `PrepareForSleep(false)` and send `Resumed`, which the policy already handles. |
| `session` | glue | The main loop described above; logs to stderr (the journal). Before `on` or `screen-off` it asks `systemctl is-system-running` and skips them while the system is stopping, so the session cannot undo the shutdown (if systemd cannot answer, it postpones them to a retry). `off` always runs. |
| `cli` | glue | Argument parsing, exit codes (0 ok, 1 error, 2 unreachable, 3 not paired, as upstream). |

Dependencies: `tungstenite` + `rustls` (blocking TLS websocket), `wayland-client` +
`wayland-protocols-plasma`, `rustix` (the boot-time clock), `serde` + `toml`,
`sha2`, `clap`, `anyhow` (error context in the binary; typed errors where callers branch on them).
systemd is asked through the `systemctl` command rather than a D-Bus library, which keeps the
binary small.

### Data flow

```
KWin ──dpms──▶ dpms thread ──┐
logind ─wake─▶ sleep thread ─┼─channel─▶ session loop ──▶ policy ──action──▶ ops (lock) ──▶ TV
           wake_at timeout ──┘                 ▲                                  │
                                               └──────────── Done / Failed ───────┘
```

### Startup and edge cases

- The first `Mode` event arrives when the listener binds (with the screen on: `On`). It sets the
  desired state like any other event; with the confirmed state unknown, the policy acts on it. A
  redundant TV-on costs one request (`-102` from an already-on screen is success).
- The TV's certificate is pinned: `pair` records its SHA-256, and every later connection must
  present the same certificate. The custom rustls verifier still verifies the handshake signature
  against it (`verify_tls12_signature` / `verify_tls13_signature`), so a copied certificate without
  its private key is useless. A mismatch is a loud `KeyChanged` error, never retried, and the
  client key is not sent. The fix is a fresh `pair`, which needs the prompt on the TV's screen;
  there is deliberately no "re-pin with the old key", since that would hand the key to whatever
  answered. Wake-on-LAN needs no TLS, so the TV still wakes even with a stale pin.
- Every step has a deadline that unrelated traffic cannot extend (10 s per registration or request,
  130 s for the pairing prompt), and the whole operation has one too: the lock wait, the connect,
  the handshakes and every request are capped by the time it has left. The CLI gives `on` 45 s,
  `off`, `screen-off` and `status` 20 s each, and `pair` 3 min; `power stop` has 12 s, inside
  `TimeoutStopSec=15`. Name lookups get at most 3 s, or less if the deadline is closer.
- **What the pin does not do:** the C5's certificate (CN "LGE TV SSG", issued by "LGE SSG
  Intermediate CA", valid 2018–2034) is very likely the same on many LG TVs. The pin stops an
  arbitrary device on the network from posing as the TV; it cannot stop someone who extracted
  LG's key from firmware. For the same reason the whole certificate is pinned rather than only its
  public key: key pinning would need an X.509 parser for no practical gain.
- Suspend: the standby deadline is measured with a clock that keeps counting during suspend
  (`CLOCK_BOOTTIME`), and `Resumed` re-asserts the desired state.

### Testing

- `policy`: unit tests with a fake clock. Dedupe, escalation at the deadline, screen on before and
  after standby, failure and backoff, flapping, startup event, `Resumed`, standby delay `0`.
- `addr`, `state`, `config`, `wol` packet layout: unit tests on temp dirs and byte arrays.
- `tv`: tests against a local fake webOS server (port of upstream's `tests/virtual-webos-tv`) for
  register, request/response, close 1008, key mismatch.
- Manual hardware checks: the C5's TLS
  parameters work with rustls (`openssl s_client` first); real power-off, reboot and boot.
  Checked: the C5 does **not** drop HDMI hotplug in standby, so KWin keeps the output and the
  session wakes the TV from standby (tested 2026-12-19).
