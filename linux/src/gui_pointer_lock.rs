//! Wrapper around `native/wlpointer.c`: Wayland pointer lock + relative motion for game mode.

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use std::ffi::c_void;

extern "C" {
    fn uulan_pointer_lock_start(
        display: *mut c_void,
        surface: *mut c_void,
        seat: *mut c_void,
    ) -> *mut c_void;
    fn uulan_pointer_lock_poll(ctx: *mut c_void, dx: *mut i32, dy: *mut i32, status: *mut i32);
    fn uulan_pointer_lock_stop(ctx: *mut c_void);
}

pub struct PointerLock {
    ctx: *mut c_void,
}

unsafe impl Send for PointerLock {}

impl PointerLock {
    /// Locks the pointer to `window`'s surface. None when the display is not Wayland or the
    /// compositor has no pointer-constraints / relative-pointer protocols.
    pub fn start(window: &impl IsA<gtk::Window>) -> Option<PointerLock> {
        use glib::translate::ToGlibPtr;
        let display = gdk::Display::default()?;
        let seat = display.default_seat()?;
        let native = window.as_ref().native()?;
        let surface = native.surface()?;
        let d: *mut gdk::ffi::GdkDisplay = display.to_glib_none().0;
        let s: *mut gdk::ffi::GdkSurface = surface.to_glib_none().0;
        let se: *mut gdk::ffi::GdkSeat = seat.to_glib_none().0;
        let ctx = unsafe {
            uulan_pointer_lock_start(d as *mut c_void, s as *mut c_void, se as *mut c_void)
        };
        (!ctx.is_null()).then_some(PointerLock { ctx })
    }

    /// Drains queued events; returns the relative motion since the last poll and whether the
    /// compositor has actually activated the pointer lock.
    pub fn poll(&self) -> (i32, i32, bool) {
        let (mut dx, mut dy, mut status) = (0i32, 0i32, 0i32);
        unsafe {
            uulan_pointer_lock_poll(self.ctx, &mut dx, &mut dy, &mut status);
        }
        (dx, dy, status & 1 != 0)
    }
}

impl Drop for PointerLock {
    fn drop(&mut self) {
        unsafe { uulan_pointer_lock_stop(self.ctx) };
    }
}
