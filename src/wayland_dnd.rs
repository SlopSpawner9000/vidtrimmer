//! File drag & drop on Wayland.
//!
//! winit 0.30 doesn't implement the Wayland data-device protocol, so eframe never sees dropped
//! files there. We open our own event queue on the window's existing Wayland connection, bind
//! `wl_data_device_manager`, and accept `text/uri-list` drops. Paths are sent over a channel;
//! the egui context is woken so the app notices immediately.

use eframe::egui;
use std::collections::HashMap;
use std::io::Read;
use std::os::fd::AsFd;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::Arc;
use wayland_client::backend::{Backend, ObjectId};
use wayland_client::protocol::wl_data_device::{self, WlDataDevice};
use wayland_client::protocol::wl_data_device_manager::{DndAction, WlDataDeviceManager};
use wayland_client::protocol::wl_data_offer::{self, WlDataOffer};
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, event_created_child};

const URI_LIST: &str = "text/uri-list";

pub struct DropTarget {
    rx: Receiver<PathBuf>,
    /// true while a file drag is hovering over the window
    hovering: Arc<AtomicBool>,
}

impl DropTarget {
    /// Next dropped file, if any.
    pub fn poll(&self) -> Option<PathBuf> {
        self.rx.try_recv().ok()
    }

    pub fn hovering(&self) -> bool {
        self.hovering.load(Ordering::Relaxed)
    }
}

/// Start listening for drops. Returns `None` when not running on Wayland.
pub fn start(cc: &eframe::CreationContext<'_>) -> Option<DropTarget> {
    use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
    let display = match cc.display_handle().ok()?.as_raw() {
        RawDisplayHandle::Wayland(h) => h.display.as_ptr(),
        _ => return None,
    };
    // SAFETY: the display pointer comes from winit and stays valid for the life of the window;
    // a foreign backend never closes it.
    let backend = unsafe { Backend::from_foreign_display(display.cast()) };
    let conn = Connection::from_backend(backend);

    let (tx, rx) = channel();
    let hovering = Arc::new(AtomicBool::new(false));
    let mut state = State {
        conn: conn.clone(),
        tx,
        ctx: cc.egui_ctx.clone(),
        hovering: hovering.clone(),
        seat: None,
        manager: None,
        device: None,
        offers: HashMap::new(),
        current: None,
    };
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    std::thread::Builder::new()
        .name("wayland-dnd".into())
        .spawn(move || {
            // libwayland lets several threads read the same connection, each dispatching its own queue
            while queue.blocking_dispatch(&mut state).is_ok() {}
        })
        .ok()?;
    Some(DropTarget { rx, hovering })
}

struct State {
    conn: Connection,
    tx: Sender<PathBuf>,
    ctx: egui::Context,
    hovering: Arc<AtomicBool>,
    seat: Option<WlSeat>,
    manager: Option<WlDataDeviceManager>,
    device: Option<WlDataDevice>,
    /// mime types advertised per offer
    offers: HashMap<ObjectId, Vec<String>>,
    /// the offer currently dragged over us, if it carries files
    current: Option<WlDataOffer>,
}

impl State {
    fn try_create_device(&mut self, qh: &QueueHandle<Self>) {
        if self.device.is_none()
            && let (Some(seat), Some(manager)) = (&self.seat, &self.manager)
        {
            self.device = Some(manager.get_data_device(seat, qh, ()));
        }
    }

    fn set_hover(&self, on: bool) {
        self.hovering.store(on, Ordering::Relaxed);
        self.ctx.request_repaint();
    }

    fn receive_files(&mut self, offer: &WlDataOffer) {
        let Ok((mut reader, writer)) = std::io::pipe() else { return };
        offer.receive(URI_LIST.into(), writer.as_fd());
        // our copy of the write end must close, or read_to_end never sees EOF
        drop(writer);
        let _ = self.conn.flush();
        let mut buf = Vec::new();
        if reader.read_to_end(&mut buf).is_ok() {
            for path in parse_uri_list(&buf) {
                let _ = self.tx.send(path);
            }
        }
        if offer.version() >= 3 {
            offer.finish();
        }
        offer.destroy();
        self.offers.remove(&offer.id());
        self.ctx.request_repaint();
    }
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(state: &mut Self, registry: &WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        if let wl_registry::Event::Global { name, interface, version } = event {
            match interface.as_str() {
                "wl_seat" if state.seat.is_none() => {
                    state.seat = Some(registry.bind::<WlSeat, _, _>(name, version.min(1), qh, ()));
                }
                "wl_data_device_manager" if state.manager.is_none() => {
                    state.manager = Some(registry.bind::<WlDataDeviceManager, _, _>(name, version.min(3), qh, ()));
                }
                _ => return,
            }
            state.try_create_device(qh);
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(_: &mut Self, _: &WlSeat, _: <WlSeat as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlDataDeviceManager, ()> for State {
    fn event(_: &mut Self, _: &WlDataDeviceManager, _: <WlDataDeviceManager as Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
}

impl Dispatch<WlDataDevice, ()> for State {
    fn event(state: &mut Self, _: &WlDataDevice, event: wl_data_device::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        match event {
            wl_data_device::Event::DataOffer { id } => {
                state.offers.insert(id.id(), Vec::new());
            }
            wl_data_device::Event::Enter { serial, id, .. } => {
                let Some(offer) = id else { return };
                let has_files = state.offers.get(&offer.id()).is_some_and(|m| m.iter().any(|m| m == URI_LIST));
                if has_files {
                    offer.accept(serial, Some(URI_LIST.into()));
                    if offer.version() >= 3 {
                        offer.set_actions(DndAction::Copy, DndAction::Copy);
                    }
                    state.current = Some(offer);
                    state.set_hover(true);
                } else {
                    offer.accept(serial, None);
                }
            }
            wl_data_device::Event::Leave => {
                if let Some(offer) = state.current.take() {
                    state.offers.remove(&offer.id());
                    offer.destroy();
                }
                state.set_hover(false);
            }
            wl_data_device::Event::Drop => {
                if let Some(offer) = state.current.take() {
                    state.receive_files(&offer);
                }
                state.set_hover(false);
            }
            wl_data_device::Event::Selection { id: Some(offer) } => {
                // clipboard offers: we don't use them
                state.offers.remove(&offer.id());
                offer.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(State, WlDataDevice, [
        wl_data_device::EVT_DATA_OFFER_OPCODE => (WlDataOffer, ()),
    ]);
}

impl Dispatch<WlDataOffer, ()> for State {
    fn event(state: &mut Self, offer: &WlDataOffer, event: wl_data_offer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_data_offer::Event::Offer { mime_type } = event
            && let Some(m) = state.offers.get_mut(&offer.id())
        {
            m.push(mime_type);
        }
    }
}

/// `file://` URIs from a text/uri-list payload, percent-decoded.
fn parse_uri_list(data: &[u8]) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    String::from_utf8_lossy(data)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.strip_prefix("file://"))
        // optional host part: file://localhost/path or file://hostname/path
        .map(|rest| match rest.find('/') {
            Some(i) => &rest[i..],
            None => rest,
        })
        .map(|p| PathBuf::from(std::ffi::OsString::from_vec(percent_decode(p))))
        .collect()
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uri_list() {
        let data = b"# comment\r\nfile:///home/me/My%20Clip%2B1.mp4\r\nfile://localhost/tmp/a.mkv\r\nhttps://x/y\r\n";
        assert_eq!(
            parse_uri_list(data),
            vec![PathBuf::from("/home/me/My Clip+1.mp4"), PathBuf::from("/tmp/a.mkv")]
        );
    }

    #[test]
    fn percent_edge() {
        assert_eq!(percent_decode("a%2"), b"a%2");
        assert_eq!(percent_decode("%41%zz"), b"A%zz");
    }
}
