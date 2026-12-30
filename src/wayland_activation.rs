//! Raising the window on Wayland with an activation token (`xdg_activation_v1`).
//!
//! A Wayland client cannot raise itself: the compositor wants a token proving that the
//! user asked for it. A file manager gives one to the program it launches (in
//! `XDG_ACTIVATION_TOKEN`); a launch forwarded to the running instance hands it over (see
//! [`crate::single_instance`]), and it is spent here. winit 0.30 only accepts a token when
//! creating a window, and its `focus_window` does nothing on Wayland, so the request is
//! made on a second connection to winit's display, as in [`crate::wayland_dnd`].

use std::ffi::c_void;

use wayland_backend::client::{Backend, ObjectId};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::protocol::wl_surface::WlSurface;
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

/// Ask the compositor to activate `surface` with `token`. It decides: a token it does not
/// accept leaves the window where it is (KWin then marks it as demanding attention).
///
/// # Safety
/// `display` must be a connected `wl_display`, and `surface` a live `wl_surface` on it.
pub unsafe fn activate(
    display: *mut c_void,
    surface: *mut c_void,
    token: &str,
) -> Result<(), String> {
    // SAFETY: the caller guarantees `display` is a live wl_display.
    let backend = unsafe { Backend::from_foreign_display(display.cast()) };
    let conn = Connection::from_backend(backend);
    let (globals, queue) =
        registry_queue_init::<State>(&conn).map_err(|e| format!("registry: {e}"))?;
    let activation: XdgActivationV1 = globals
        .bind(&queue.handle(), 1..=1, ())
        .map_err(|e| format!("no xdg_activation_v1: {e}"))?;
    // SAFETY: the caller guarantees `surface` is a live wl_surface.
    let id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface.cast()) }
        .map_err(|e| format!("surface: {e}"))?;
    let surface = WlSurface::from_id(&conn, id).map_err(|e| format!("surface: {e}"))?;
    activation.activate(token.to_owned(), &surface);
    activation.destroy();
    conn.flush().map_err(|e| format!("flush: {e}"))
}

struct State;

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &XdgActivationV1,
        _: <XdgActivationV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}
