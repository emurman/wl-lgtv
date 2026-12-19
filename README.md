# wl-lgtv

Event-driven power control for an LG webOS TV used as a desktop monitor on Wayland.

- **Boot** → TV on. **Shutdown** → TV off (reboots leave it alone).
- **Your desktop turns the screen off** → the TV's screen goes off; ten minutes later the TV goes
  into standby.
- **Screen back on** → TV on again, woken over the network.

There is no idle timer to configure: wl-lgtv follows the desktop's own screen-off setting. The
compositor announces each change as a Wayland event (`org_kde_kwin_dpms` on KDE Plasma), so the
daemon sleeps until something actually happens. No polling loops.

> **Status:** work in progress, not usable yet.

Why it is built this way: [docs/DESIGN.md](docs/DESIGN.md).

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
