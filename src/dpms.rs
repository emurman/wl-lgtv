// Copyright (C) 2026 emurman
// Derived from lgpowercontrol, Copyright (C) bassidus and contributors
// (https://github.com/bassidus/lgpowercontrol).
// SPDX-License-Identifier: GPL-3.0-or-later

//! Follows KWin's screen power state through `org_kde_kwin_dpms` (DESIGN.md §1): one object per
//! output, each reporting its mode (0 On, 1 Standby, 2 Suspend, 3 Off) and then `done`. Runs on
//! its own thread and uses no CPU between events.

use std::collections::HashMap;
use std::sync::mpsc::Sender;
use std::thread;

use anyhow::{Context, Result};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{wl_output, wl_registry};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_plasma::dpms::client::org_kde_kwin_dpms::{self, OrgKdeKwinDpms};
use wayland_protocols_plasma::dpms::client::org_kde_kwin_dpms_manager::OrgKdeKwinDpmsManager;

use crate::policy::Screen;

const MODE_ON: u32 = 0;

/// What the listener thread sends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// The screen state changed.
    Screen(Screen),
    /// The Wayland connection is gone; the thread has ended.
    Lost(String),
}

/// The desktop's screen state from the outputs' modes: on if any output is on. No outputs with a
/// known mode means no information.
pub fn screen_of(modes: impl IntoIterator<Item = u32>) -> Option<Screen> {
    let mut any = false;
    for mode in modes {
        if mode == MODE_ON {
            return Some(Screen::On);
        }
        any = true;
    }
    any.then_some(Screen::Off)
}

/// Connects to the compositor and starts the listener thread. Errors here (no Wayland session, a
/// compositor without `org_kde_kwin_dpms`) are returned at once; later ones arrive as
/// [`Message::Lost`].
pub fn spawn(tx: Sender<Message>) -> Result<()> {
    let conn = Connection::connect_to_env().context("cannot connect to the Wayland compositor")?;
    let (globals, mut queue) =
        registry_queue_init::<Listener>(&conn).context("cannot list the compositor's globals")?;
    let qh = queue.handle();
    let manager: OrgKdeKwinDpmsManager = globals.bind(&qh, 1..=1, ()).context(
        "the compositor does not offer org_kde_kwin_dpms; only KDE Plasma (KWin) is supported",
    )?;
    let mut listener = Listener {
        manager,
        objects: HashMap::new(),
        tracker: Tracker::default(),
        tx,
    };
    for global in globals.contents().clone_list() {
        if global.interface == wl_output::WlOutput::interface().name {
            listener.add_output(
                &globals.registry().clone(),
                &qh,
                global.name,
                global.version,
            );
        }
    }
    thread::Builder::new()
        .name("dpms".into())
        .spawn(move || listen(&mut queue, &mut listener))
        .context("cannot start the screen listener")?;
    Ok(())
}

fn listen(queue: &mut EventQueue<Listener>, listener: &mut Listener) {
    let err = loop {
        if let Err(err) = queue.blocking_dispatch(listener) {
            break err;
        }
    };
    let _ = listener
        .tx
        .send(Message::Lost(format!("Wayland connection lost: {err}")));
}

/// Each output's power state, kept apart from the Wayland objects so it can be tested.
#[derive(Debug, Default)]
struct Tracker {
    /// By the output's global name.
    outputs: HashMap<u32, Seen>,
    /// The screen state last sent.
    last: Option<Screen>,
}

#[derive(Debug, Default)]
struct Seen {
    /// An output without DPMS reports On forever (`dpms.xml`), so it must not count.
    supported: bool,
    /// The mode reported since the last `done`.
    pending: Option<u32>,
    /// The mode as of the last `done`; `None` until the first.
    mode: Option<u32>,
}

impl Tracker {
    fn added(&mut self, name: u32) {
        self.outputs.insert(
            name,
            Seen {
                supported: true,
                ..Seen::default()
            },
        );
    }

    fn supported(&mut self, name: u32, supported: bool) {
        if let Some(seen) = self.outputs.get_mut(&name) {
            seen.supported = supported;
        }
    }

    fn mode(&mut self, name: u32, mode: u32) {
        if let Some(seen) = self.outputs.get_mut(&name) {
            seen.pending = Some(mode);
        }
    }

    /// The output's state is complete; returns the screen state if it changed.
    fn done(&mut self, name: u32) -> Option<Screen> {
        let seen = self.outputs.get_mut(&name)?;
        if seen.pending.is_some() {
            seen.mode = seen.pending.take();
        }
        self.change()
    }

    fn removed(&mut self, name: u32) -> Option<Screen> {
        self.outputs.remove(&name)?;
        self.change()
    }

    /// The screen state if it differs from the last one sent. Nothing until every output has
    /// reported once, so a second output's first report cannot flip the TV straight back.
    fn change(&mut self) -> Option<Screen> {
        if self.outputs.values().any(|seen| seen.mode.is_none()) {
            return None;
        }
        let modes = self
            .outputs
            .values()
            .filter(|seen| seen.supported)
            .filter_map(|seen| seen.mode);
        let screen = screen_of(modes)?;
        (self.last != Some(screen)).then(|| {
            self.last = Some(screen);
            screen
        })
    }
}

struct Listener {
    manager: OrgKdeKwinDpmsManager,
    /// The Wayland objects for each output, by its global name.
    objects: HashMap<u32, (wl_output::WlOutput, OrgKdeKwinDpms)>,
    tracker: Tracker,
    tx: Sender<Message>,
}

impl Listener {
    fn add_output(
        &mut self,
        registry: &wl_registry::WlRegistry,
        qh: &QueueHandle<Self>,
        name: u32,
        version: u32,
    ) {
        let output: wl_output::WlOutput = registry.bind(name, version.min(4), qh, ());
        let dpms = self.manager.get(&output, qh, name);
        self.objects.insert(name, (output, dpms));
        self.tracker.added(name);
        eprintln!("wl-lgtv: output {name} added");
    }

    fn remove_output(&mut self, name: u32) {
        let Some((output, dpms)) = self.objects.remove(&name) else {
            return;
        };
        dpms.release();
        if output.version() >= 3 {
            output.release();
        }
        eprintln!("wl-lgtv: output {name} removed");
        let change = self.tracker.removed(name);
        if self.objects.is_empty() {
            eprintln!(
                "wl-lgtv: warning: no outputs left; cannot follow the screen until one returns"
            );
        }
        self.send(change);
    }

    fn send(&self, change: Option<Screen>) {
        if let Some(screen) = change {
            let _ = self.tx.send(Message::Screen(screen));
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Listener {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } if interface == wl_output::WlOutput::interface().name => {
                state.add_output(registry, qh, name, version);
            }
            wl_registry::Event::GlobalRemove { name } => state.remove_output(name),
            _ => {}
        }
    }
}

impl Dispatch<OrgKdeKwinDpms, u32> for Listener {
    fn event(
        state: &mut Self,
        _: &OrgKdeKwinDpms,
        event: org_kde_kwin_dpms::Event,
        name: &u32,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            org_kde_kwin_dpms::Event::Supported { supported } => {
                let supported = supported != 0;
                if !supported {
                    eprintln!("wl-lgtv: output {name} has no DPMS; it is ignored");
                }
                state.tracker.supported(*name, supported);
            }
            org_kde_kwin_dpms::Event::Mode { mode } => state.tracker.mode(*name, mode),
            org_kde_kwin_dpms::Event::Done => {
                let change = state.tracker.done(*name);
                state.send(change);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for Listener {
    fn event(
        _: &mut Self,
        _: &wl_output::WlOutput,
        _: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<OrgKdeKwinDpmsManager, ()> for Listener {
    fn event(
        _: &mut Self,
        _: &OrgKdeKwinDpmsManager,
        _: <OrgKdeKwinDpmsManager as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ON: u32 = 0;
    const OFF: u32 = 3;

    fn report(tracker: &mut Tracker, name: u32, mode: u32) -> Option<Screen> {
        tracker.mode(name, mode);
        tracker.done(name)
    }

    #[test]
    fn repeats_are_dropped() {
        let mut tracker = Tracker::default();
        tracker.added(1);
        assert_eq!(report(&mut tracker, 1, ON), Some(Screen::On));
        assert_eq!(report(&mut tracker, 1, OFF), Some(Screen::Off));
        // KWin sends Off twice for one blank.
        assert_eq!(report(&mut tracker, 1, OFF), None);
        // A `done` without a new mode keeps the old one.
        assert_eq!(tracker.done(1), None);
        assert_eq!(report(&mut tracker, 1, ON), Some(Screen::On));
    }

    #[test]
    fn waits_until_every_output_has_reported() {
        let mut tracker = Tracker::default();
        tracker.added(1);
        tracker.added(2);
        assert_eq!(report(&mut tracker, 1, OFF), None);
        assert_eq!(report(&mut tracker, 2, ON), Some(Screen::On));
        assert_eq!(report(&mut tracker, 2, OFF), Some(Screen::Off));
    }

    #[test]
    fn outputs_without_dpms_do_not_count() {
        let mut tracker = Tracker::default();
        tracker.added(1);
        tracker.added(2);
        tracker.supported(2, false);
        assert_eq!(report(&mut tracker, 2, ON), None);
        assert_eq!(report(&mut tracker, 1, OFF), Some(Screen::Off));
    }

    #[test]
    fn an_output_that_leaves_and_returns() {
        let mut tracker = Tracker::default();
        tracker.added(1);
        assert_eq!(report(&mut tracker, 1, OFF), Some(Screen::Off));
        // The TV's HDMI drops in standby: no outputs is no information, nothing is sent.
        assert_eq!(tracker.removed(1), None);
        // It comes back on: that is news. Back in the same state: it is not.
        tracker.added(7);
        assert_eq!(report(&mut tracker, 7, ON), Some(Screen::On));
        assert_eq!(tracker.removed(7), None);
        tracker.added(8);
        assert_eq!(report(&mut tracker, 8, ON), None);
        assert_eq!(tracker.removed(99), None);
    }

    #[test]
    fn any_output_on_means_on() {
        assert_eq!(screen_of([3, 0, 3]), Some(Screen::On));
        assert_eq!(screen_of([3, 3]), Some(Screen::Off));
        assert_eq!(screen_of([1]), Some(Screen::Off));
        assert_eq!(screen_of([2]), Some(Screen::Off));
        assert_eq!(screen_of([]), None);
    }
}
