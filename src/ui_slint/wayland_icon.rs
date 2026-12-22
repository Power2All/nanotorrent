//! The window icon on Wayland.
//!
//! Wayland has no call for a window icon in its core protocol: the compositor
//! looks for a `.desktop` file named after the window's app id
//! (`org.nanotorrent.NanoTorrent`) and uses its `Icon=`. When that file is
//! missing or named differently - a binary run from `target/`, or an AppImage
//! integrated by a tool that wrote `org.nanotorrent.nanotorrent.desktop` -
//! KDE shows a generic "W" instead.
//!
//! `xdg-toplevel-icon-v1` lets a window send its own pixels (KWin 6.1 and
//! later, and other compositors that implement it). winit 0.30 does not speak
//! it, but it hands out the raw `xdg_toplevel` and `wl_display`, which is
//! enough to send it from here on a queue of our own. Where the compositor
//! lacks the protocol nothing changes: the `.desktop` lookup still applies.

use std::ffi::c_void;
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};

use raw_window_handle::{HasDisplayHandle, RawDisplayHandle};
use slint::ComponentHandle;
use slint::winit_030::WinitWindowAccessor;
use slint::winit_030::winit::platform::wayland::WindowExtWayland;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_buffer::WlBuffer;
use wayland_client::protocol::wl_registry::{self, WlRegistry};
use wayland_client::protocol::wl_shm::{self, WlShm};
use wayland_client::protocol::wl_shm_pool::WlShmPool;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle, delegate_noop};
use wayland_protocols::xdg::shell::client::xdg_toplevel::XdgToplevel;
use wayland_protocols::xdg::toplevel_icon::v1::client::xdg_toplevel_icon_manager_v1::XdgToplevelIconManagerV1;
use wayland_protocols::xdg::toplevel_icon::v1::client::xdg_toplevel_icon_v1::XdgToplevelIconV1;

const ICON_PNG: &[u8] = include_bytes!("../../res/app-256.png");

/// Give a window its icon once its native window exists. Slint creates that
/// when its event loop gets there, which can be after `show()` returned, so
/// this waits for it - `tries` times 20 ms, as `minimize_once_created` does.
pub fn set<T: ComponentHandle + 'static>(weak: slint::Weak<T>, tries: u32) {
    let Some(c) = weak.upgrade() else { return };
    let sent = c.window().with_winit_window(|w| {
        let Ok(display) = w.display_handle() else { return };
        // X11 windows carry the icon Slint gives them; this is Wayland only.
        let RawDisplayHandle::Wayland(display) = display.as_raw() else { return };
        let Some(toplevel) = w.xdg_toplevel() else { return };
        if let Err(err) = send(display.display.as_ptr(), toplevel.as_ptr()) {
            // A compositor without the protocol lands here, every time.
            tracing::debug!("Wayland window icon not set: {err:#}");
        }
    });
    if sent.is_some() {
        // The icon is double-buffered: it applies on the window's next commit.
        c.window().request_redraw();
    } else if tries > 0 {
        slint::Timer::single_shot(std::time::Duration::from_millis(20), move || set(weak, tries - 1));
    }
}

/// Every event these objects can send is of no interest: the manager's
/// preferred sizes included, since one 256 px icon is scaled down fine.
struct State;

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(_: &mut Self, _: &WlRegistry, _: wl_registry::Event, _: &GlobalListContents, _: &Connection, _: &QueueHandle<Self>) {}
}
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: ignore WlShmPool);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore XdgToplevelIconManagerV1);
delegate_noop!(State: ignore XdgToplevelIconV1);

/// Send the icon for `toplevel` over winit's own connection, on a separate
/// event queue so winit's is never dispatched from here.
fn send(display: *mut c_void, toplevel: *mut c_void) -> anyhow::Result<()> {
    // SAFETY: both pointers come from the winit window this is called inside
    // `with_winit_window` for, so they are alive for the call, and this is
    // the thread winit runs on. A foreign display is not closed when the
    // Backend made from it is dropped.
    let conn = Connection::from_backend(unsafe { Backend::from_foreign_display(display.cast()) });
    let toplevel = XdgToplevel::from_id(&conn, unsafe { ObjectId::from_ptr(XdgToplevel::interface(), toplevel.cast()) }?)?;

    let (globals, mut queue) = registry_queue_init::<State>(&conn)?;
    let qh = queue.handle();
    let manager: XdgToplevelIconManagerV1 = globals.bind(&qh, 1..=1, ())?;
    let shm: WlShm = globals.bind(&qh, 1..=1, ())?;

    let (size, pixels) = argb(ICON_PNG)?;
    let fd = memfd(&pixels)?;
    let pool = shm.create_pool(fd.as_fd(), i32::try_from(pixels.len())?, &qh, ());
    let buffer = pool.create_buffer(0, size, size, size * 4, wl_shm::Format::Argb8888, &qh, ());
    let icon = manager.create_icon(&qh, ());
    icon.add_buffer(&buffer, 1);
    manager.set_icon(&toplevel, Some(&icon));
    // The protocol allows the icon to go once it is set, and its buffer once
    // the icon has gone; the toplevel keeps what it was given.
    icon.destroy();
    buffer.destroy();
    pool.destroy();
    manager.destroy();
    queue.roundtrip(&mut State)?;
    Ok(())
}

/// A square PNG as wl_shm's ARGB8888: premultiplied, little-endian B, G, R, A.
fn argb(png_bytes: &[u8]) -> anyhow::Result<(i32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(png_bytes));
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let mut reader = decoder.read_info()?;
    let mut buf = vec![0; reader.output_buffer_size().unwrap_or(0)];
    let frame = reader.next_frame(&mut buf)?;
    anyhow::ensure!(
        frame.width == frame.height && frame.color_type == png::ColorType::Rgba,
        "the icon is not a square RGBA image"
    );
    let premultiply = |c: u8, a: u8| ((u16::from(c) * u16::from(a) + 127) / 255) as u8;
    let pixels = buf[..frame.buffer_size()]
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [premultiply(p[2], p[3]), premultiply(p[1], p[3]), premultiply(p[0], p[3]), p[3]])
        .collect();
    Ok((i32::try_from(frame.width)?, pixels))
}

/// `bytes` in an anonymous in-memory file, for the compositor to map.
fn memfd(bytes: &[u8]) -> std::io::Result<OwnedFd> {
    // SAFETY: a valid C string and flags; the result is checked before use.
    let fd = unsafe { libc::memfd_create(c"nanotorrent-icon".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: a new descriptor nothing else owns.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(bytes)?;
    Ok(file.into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_icon_converts_to_premultiplied_argb() {
        let (size, px) = super::argb(super::ICON_PNG).unwrap();
        assert_eq!(size, 256);
        assert_eq!(px.len(), 256 * 256 * 4);
        // Premultiplied: no colour channel exceeds its pixel's alpha.
        assert!(px.as_chunks::<4>().0.iter().all(|p| p[0] <= p[3] && p[1] <= p[3] && p[2] <= p[3]));
        // Not blank: the icon has opaque pixels.
        assert!(px.as_chunks::<4>().0.iter().any(|p| p[3] == 255));
    }
}
