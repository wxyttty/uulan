//! The local privacy cover: one layer-shell surface per output, excluded from capture by
//! niri's `block-out-from "screen-capture"` rule for our namespace (`uulan-privacy-cover`).
//! Runs as a child of the host (`--privacy-cover`); Esc or a click takes it down so the host
//! can tell the viewer PRIVACY_OFF_AT_HOST.

#![allow(deprecated)]
use gtk::glib::{self, object::ObjectType};
use gtk::prelude::*;
use gtk4 as gtk;
use std::ffi::{c_char, c_int, c_void, CString};
use std::path::Path;

extern "C" {
    fn gtk_layer_init_for_window(window: *mut c_void);
    fn gtk_layer_set_namespace(window: *mut c_void, name_space: *const c_char);
    fn gtk_layer_set_layer(window: *mut c_void, layer: c_int);
    fn gtk_layer_set_monitor(window: *mut c_void, monitor: *mut c_void);
    fn gtk_layer_set_anchor(window: *mut c_void, edge: c_int, anchor: glib::ffi::gboolean);
    fn gtk_layer_set_exclusive_zone(window: *mut c_void, exclusive_zone: c_int);
    fn gtk_layer_set_keyboard_mode(window: *mut c_void, mode: c_int);
}

const NAMESPACE: &str = "uulan-privacy-cover";
const LAYER_OVERLAY: c_int = 3;
const EDGE_LEFT: c_int = 0;
const EDGE_TOP: c_int = 2;
const DEAD_ZONE: c_int = -1;
const KEYBOARD_NONE: c_int = 0;
const KEYBOARD_EXCLUSIVE: c_int = 1;

pub fn run(image: Option<&Path>) -> anyhow::Result<()> {
    gtk::init().map_err(|e| anyhow::anyhow!("gtk init: {e}"))?;
    let app = gtk::Application::builder()
        .application_id("org.uulan.privacy-cover")
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let provider = gtk::CssProvider::new();
    provider.load_from_data(
        "window { background-color: #000; color: #fff; } \
         label { color: #fff; font-size: 20px; }",
    );
    gtk::style_context_add_provider_for_display(
        &gtk::gdk::Display::default().ok_or_else(|| anyhow::anyhow!("no display"))?,
        &provider,
        gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
    );
    let image_path = image.map(|p| p.to_path_buf());
    app.connect_activate(move |app| {
        let display = gtk::gdk::Display::default().expect("display");
        let monitors = display.monitors();
        let n = monitors.n_items();
        for i in 0..n {
            let Some(monitor) = monitors.item(i).and_downcast::<gtk::gdk::Monitor>() else {
                continue;
            };
            let win = gtk::ApplicationWindow::new(app);
            win.set_decorated(false);
            win.set_title(Some("uulan 隐私屏"));
            let wptr = win.as_ptr() as *mut c_void;
            // Layer-shell initialization must happen before the window is realized.
            unsafe {
                gtk_layer_init_for_window(wptr);
                let ns = CString::new(NAMESPACE).unwrap();
                gtk_layer_set_namespace(wptr, ns.as_ptr());
                gtk_layer_set_layer(wptr, LAYER_OVERLAY);
                gtk_layer_set_monitor(wptr, monitor.as_ptr() as *mut c_void);
                for edge in [EDGE_LEFT, 1, EDGE_TOP, 3] {
                    gtk_layer_set_anchor(wptr, edge, 1);
                }
                gtk_layer_set_exclusive_zone(wptr, DEAD_ZONE);
                // One surface owns the keyboard so Esc always reaches the cover.
                gtk_layer_set_keyboard_mode(
                    wptr,
                    if i == 0 {
                        KEYBOARD_EXCLUSIVE
                    } else {
                        KEYBOARD_NONE
                    },
                );
            }
            let content = gtk::Box::new(gtk::Orientation::Vertical, 0);
            content.set_halign(gtk::Align::Fill);
            content.set_valign(gtk::Align::Fill);
            if let Some(path) = image_path.as_ref().filter(|p| p.exists()) {
                let pic = gtk::Picture::for_filename(path);
                pic.set_content_fit(gtk::ContentFit::Contain);
                pic.set_hexpand(true);
                pic.set_vexpand(true);
                content.append(&pic);
            } else {
                let label = gtk::Label::new(Some("隐私屏已开启\n按 Esc 或点击关闭"));
                label.set_hexpand(true);
                label.set_vexpand(true);
                label.set_justify(gtk::Justification::Center);
                content.append(&label);
            }
            win.set_child(Some(&content));
            let key = gtk::EventControllerKey::new();
            key.set_propagation_phase(gtk::PropagationPhase::Capture);
            let a = app.clone();
            key.connect_key_pressed(move |_, keyval, _, _| {
                if keyval == gtk::gdk::Key::Escape {
                    a.quit();
                    glib::Propagation::Stop
                } else {
                    glib::Propagation::Proceed
                }
            });
            win.add_controller(key);
            let click = gtk::GestureClick::new();
            let a = app.clone();
            click.connect_pressed(move |_, _, _, _| a.quit());
            win.add_controller(click);
            win.present();
        }
        if n == 0 {
            app.quit();
        }
    });
    app.run_with_args(&["uulan-linux"]);
    Ok(())
}
