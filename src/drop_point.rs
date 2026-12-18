//! Where files were dropped on the window, for the platforms whose drops winit reports.
//!
//! winit 0.30 sends `WindowEvent::DroppedFile` without the drop position (each backend
//! receives it, then discards it), and no pointer moves reach the window during a drag.
//! But the event is emitted while the drop is handled, so the pointer is still where the
//! files were released: [`pointer_in_window`] asks the platform for it.
//!
//! Wayland is not here: winit does not handle drops there, and [`crate::wayland_dnd`]
//! gets the position from the protocol itself.

use winit::raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawWindowHandle};
use winit::window::Window;

/// The pointer position in `window`'s client area, in physical pixels (the coordinates
/// of winit's `CursorMoved`). `None` when the platform cannot tell.
pub fn pointer_in_window(window: &Window) -> Option<(f32, f32)> {
    let handle = window.window_handle().ok()?.as_raw();
    let display = window.display_handle().ok()?.as_raw();
    platform_pointer(handle, display, window.scale_factor())
}

#[cfg(windows)]
fn platform_pointer(
    handle: RawWindowHandle,
    _: winit::raw_window_handle::RawDisplayHandle,
    _: f64,
) -> Option<(f32, f32)> {
    use windows_sys::Win32::Foundation::POINT;
    use windows_sys::Win32::Graphics::Gdi::ScreenToClient;
    use windows_sys::Win32::UI::WindowsAndMessaging::GetCursorPos;

    let RawWindowHandle::Win32(win32) = handle else {
        return None;
    };
    let mut point = POINT { x: 0, y: 0 };
    // SAFETY: `point` is a valid out-pointer; the HWND is winit's live window. Both
    // calls only read state. winit makes the process per-monitor DPI aware, so the
    // client coordinates are physical pixels, like `CursorMoved`.
    let ok = unsafe {
        GetCursorPos(&mut point) != 0 && ScreenToClient(win32.hwnd.get() as _, &mut point) != 0
    };
    ok.then_some((point.x as f32, point.y as f32))
}

#[cfg(target_os = "macos")]
fn platform_pointer(
    handle: RawWindowHandle,
    _: winit::raw_window_handle::RawDisplayHandle,
    scale: f64,
) -> Option<(f32, f32)> {
    use objc2_app_kit::NSView;

    let RawWindowHandle::AppKit(appkit) = handle else {
        return None;
    };
    // SAFETY: winit's content view, alive as long as the window; AppKit objects are used
    // on the main thread, where window events are handled.
    let view: &NSView = unsafe { appkit.ns_view.cast::<NSView>().as_ref() };
    let window = view.window()?;
    // Window coordinates (points, origin bottom-left) → the view's own.
    let in_window = window.mouseLocationOutsideOfEventStream();
    let p = view.convertPoint_fromView(in_window, None);
    let y = if view.isFlipped() {
        p.y
    } else {
        view.bounds().size.height - p.y
    };
    Some(((p.x * scale) as f32, (y * scale) as f32))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_pointer(
    handle: RawWindowHandle,
    display: winit::raw_window_handle::RawDisplayHandle,
    _: f64,
) -> Option<(f32, f32)> {
    use std::os::raw::{c_int, c_uint, c_ulong};
    use winit::raw_window_handle::RawDisplayHandle;

    let (RawWindowHandle::Xlib(window), RawDisplayHandle::Xlib(display)) = (handle, display) else {
        return None; // Wayland: see `wayland_dnd`
    };
    let display = display.display?;
    // libX11 is loaded already (winit uses it): this only looks the symbols up.
    let xlib = x11_dl::xlib::Xlib::open().ok()?;
    let (mut root, mut child): (c_ulong, c_ulong) = (0, 0);
    let (mut root_x, mut root_y, mut x, mut y): (c_int, c_int, c_int, c_int) = (0, 0, 0, 0);
    let mut mask: c_uint = 0;
    // SAFETY: winit's live display and window; every out-pointer is valid.
    let same_screen = unsafe {
        (xlib.XQueryPointer)(
            display.as_ptr().cast(),
            window.window,
            &mut root,
            &mut child,
            &mut root_x,
            &mut root_y,
            &mut x,
            &mut y,
            &mut mask,
        )
    };
    (same_screen != 0).then_some((x as f32, y as f32))
}

#[cfg(not(any(windows, unix)))]
fn platform_pointer(
    _: RawWindowHandle,
    _: winit::raw_window_handle::RawDisplayHandle,
    _: f64,
) -> Option<(f32, f32)> {
    None
}
