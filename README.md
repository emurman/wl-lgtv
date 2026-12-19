# wl-lgtv

Event-driven power control for an LG webOS TV used as a desktop monitor on Wayland.

- **Boot** → TV on. **Shutdown** → TV off (reboots leave it alone).
- **Your desktop turns the screen off** → the TV's screen goes off; ten minutes later the TV goes
  into standby.
- **Screen back on** → TV on again, woken over the network.

There is no idle timer to configure: wl-lgtv follows the desktop's own screen-off setting. The
compositor announces each change as a Wayland event (`org_kde_kwin_dpms` on KDE Plasma), so the
daemon sleeps until something actually happens. No polling loops.

> **Status:** early. Tested on one setup: an LG C5 (webOS 26) on KDE Plasma 6.8, Fedora 45.

Why it is built this way: [docs/DESIGN.md](docs/DESIGN.md).

## Requirements

- An LG webOS TV on the same network, with **TV On With Mobile** (Wake-on-LAN) enabled in its
  settings. It is needed on a wired connection too. **Always Ready** makes waking faster.
- KDE Plasma on Wayland. Other compositors are not supported yet.
- systemd, and avahi/nss-mdns if you configure the TV by name (`LGwebOSTV.local`).
- Rust and a C compiler, to build it (Fedora: `sudo dnf install cargo gcc`).

## Install

Build it and install the binary:

```sh
cargo build --release
sudo install -m 755 target/release/wl-lgtv /usr/local/bin/
```

Install the boot and shutdown unit. It runs as your user, and its first start creates
`/var/lib/wl-lgtv`, owned by you. That first start logs that `config.toml` does not exist yet,
which is expected:

```sh
sed "s/@USER@/$USER/" systemd/wl-lgtv-power.service \
  | sudo tee /etc/systemd/system/wl-lgtv-power.service > /dev/null
sudo systemctl daemon-reload
sudo systemctl enable --now wl-lgtv-power.service
```

Write `/var/lib/wl-lgtv/config.toml` (no `sudo` needed):

```toml
host = "LGwebOSTV.local"     # the TV's name or IP address
mac = "aa:bb:cc:dd:ee:ff"    # the TV's MAC address, for waking it
standby_delay_secs = 600     # standby this long after the screen goes off; 0 = never
```

The TV shows its IP and MAC address under *Settings → General → About This TV* (or the network
settings). Use the MAC of the connection the TV actually uses: wired and Wi-Fi have different
ones, and the wrong one never wakes it. `ip neigh` on the PC also lists it once the TV has been
reached.

Pair with the TV. Accept the prompt that appears on its screen:

```sh
wl-lgtv pair
```

Install the session unit, which follows the screen while you are logged in:

```sh
install -Dm 644 systemd/wl-lgtv-session.service ~/.config/systemd/user/wl-lgtv-session.service
systemctl --user daemon-reload
systemctl --user enable --now wl-lgtv-session.service
```

## Use

It runs by itself. To see what it did:

```sh
journalctl --user -u wl-lgtv-session    # screen off and on
journalctl -u wl-lgtv-power             # boot and shutdown
```

The same actions work by hand: `wl-lgtv status`, `on`, `off`, `screen-off`. Exit codes: 0 done,
1 error, 2 TV unreachable, 3 not paired.

After editing `config.toml`, restart the session so it reads the change:
`systemctl --user restart wl-lgtv-session`. Boot and shutdown read it every time.

## Uninstall

```sh
systemctl --user disable --now wl-lgtv-session.service
rm ~/.config/systemd/user/wl-lgtv-session.service
systemctl --user daemon-reload
sudo systemctl disable --now wl-lgtv-power.service   # stopping it leaves the TV on
sudo rm /etc/systemd/system/wl-lgtv-power.service /usr/local/bin/wl-lgtv
sudo systemctl daemon-reload
sudo rm -r /var/lib/wl-lgtv
```

## Origin

wl-lgtv is a Rust port of [lgpowercontrol](https://github.com/bassidus/lgpowercontrol) by bassidus
(GPL-3.0), based on version 4.4.1 (commit `7ad017a`), December 2026.

Changes from upstream: rewritten in Rust; follows the desktop's screen power state through
Wayland events instead of polling the DRM connector state and KDE's dim state; reduced scope
(no suspend handling, no shared-TV mode, no desktop notifications).

The webOS protocol handling is informed by [bscpylgtv](https://github.com/chros73/bscpylgtv) (MIT)
and [aiowebostv](https://github.com/home-assistant-libs/aiowebostv) (Apache-2.0). The idea goes back
to [LGTVCompanion](https://github.com/JPersson77/LGTVCompanion) (MIT) for Windows.

## AI disclosure

wl-lgtv is developed with heavy AI assistance: the code and documentation are largely written by
Claude (Anthropic), with each change reviewed by a separate AI reviewer and by the maintainer, and
the behaviour tested by the maintainer on real hardware (KDE Plasma, LG C5). Bug reports are
welcome.

## License

GPL-3.0-or-later. See [LICENSE](LICENSE).
