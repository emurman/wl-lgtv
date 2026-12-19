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
        outputs: HashMap::new(),
        last: None,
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

struct Output {
    output: wl_output::WlOutput,
    dpms: OrgKdeKwinDpms,
    /// The mode reported since the last `done`.
    pending: Option<u32>,
    /// The mode as of the last `done`.
    mode: Option<u32>,
}

struct Listener {
    manager: OrgKdeKwinDpmsManager,
    /// By the output's global name.
    outputs: HashMap<u32, Output>,
    last: Option<Screen>,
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
        self.outputs.insert(
            name,
            Output {
                output,
                dpms,
                pending: None,
                mode: None,
            },
        );
    }

    fn remove_output(&mut self, name: u32) {
        if let Some(gone) = self.outputs.remove(&name) {
            gone.dpms.release();
            if gone.output.version() >= 3 {
                gone.output.release();
            }
            self.report();
        }
    }

    /// Sends the screen state if it changed. Repeats are dropped here already; the policy ignores
    /// them too.
    fn report(&mut self) {
        let Some(screen) = screen_of(self.outputs.values().filter_map(|o| o.mode)) else {
            return;
        };
        if self.last != Some(screen) {
            self.last = Some(screen);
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
        let Some(output) = state.outputs.get_mut(name) else {
            return;
        };
        match event {
            org_kde_kwin_dpms::Event::Mode { mode } => output.pending = Some(mode),
            org_kde_kwin_dpms::Event::Done => {
                if output.pending.is_some() {
                    output.mode = output.pending.take();
                }
                state.report();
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

    #[test]
    fn any_output_on_means_on() {
        assert_eq!(screen_of([3, 0, 3]), Some(Screen::On));
        assert_eq!(screen_of([3, 3]), Some(Screen::Off));
        assert_eq!(screen_of([1]), Some(Screen::Off));
        assert_eq!(screen_of([2]), Some(Screen::Off));
        assert_eq!(screen_of([]), None);
    }
}
