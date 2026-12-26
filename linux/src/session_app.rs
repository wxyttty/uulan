//! A single native GTK4 viewer session window, run as a child of the GPUI main window
//! (`--session-window`). Events go to the parent as `@@UULAN@@{json}` lines on stdout.

use crate::gui_session::{self, Session, SessionEndKind};
use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use gtk4 as gtk;
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::TryRecvError;
use std::thread;
use std::time::Duration;
use uulan_core::config::{Appearance, Config, Settings};
use uulan_core::session::SessionRequest;

struct State {
    app: gtk::Application,
    splash: RefCell<Option<gtk::ApplicationWindow>>,
    session: RefCell<Option<Session>>,
    req: RefCell<SessionRequest>,
    connecting: RefCell<bool>,
    timer: RefCell<Option<glib::SourceId>>,
}

fn emit(v: serde_json::Value) {
    println!("@@UULAN@@{}", v);
    use std::io::Write;
    let _ = std::io::stdout().flush();
}

fn opt<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn system_dark(a: Appearance) -> bool {
    match a {
        Appearance::Dark => true,
        Appearance::Light => false,
        Appearance::System => gtk::Settings::default().is_some_and(|s| {
            let theme = s
                .gtk_theme_name()
                .map(|t| t.to_string())
                .unwrap_or_default();
            theme.to_ascii_lowercase().contains("dark")
        }),
    }
}

#[allow(deprecated)]
fn apply_css() {
    let cfg = Config::load();
    let dark = system_dark(cfg.ui.appearance);
    if let Some(display) = gtk::gdk::Display::default() {
        let p = gtk::CssProvider::new();
        p.load_from_data(&crate::style::css(dark));
        gtk::style_context_add_provider_for_display(
            &display,
            &p,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

pub fn run(args: &[String]) -> anyhow::Result<()> {
    let addr = opt(args, "--addr")
        .ok_or_else(|| anyhow::anyhow!("--session-window needs --addr"))?
        .to_string();
    let port: u16 = opt(args, "--port")
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(uulan_core::proto::DEFAULT_PORT);
    let password = opt(args, "--password").unwrap_or("").to_string();
    let display_id: u32 = opt(args, "--display-id")
        .map(|s| s.parse())
        .transpose()?
        .unwrap_or(0);
    let host_os: Option<u8> = opt(args, "--host-os").map(|s| s.parse()).transpose()?;
    let native: Option<(u32, u32)> = opt(args, "--native").and_then(|s| {
        let (w, h) = s.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    });
    let screen: Option<(u16, u16, u16)> = opt(args, "--screen").and_then(|s| {
        let (size, pct) = s.split_once('@').unwrap_or((s, "100"));
        let (w, h) = size.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?, pct.parse().ok()?))
    });
    let size_override: Option<(u16, u16)> = opt(args, "--size-override").and_then(|s| {
        let (w, h) = s.split_once('x')?;
        Some((w.parse().ok()?, h.parse().ok()?))
    });
    let bitrate_override: Option<u32> = opt(args, "--bitrate").and_then(|s| s.parse().ok());
    let remember = args.iter().any(|a| a == "--remember");
    let game = args.iter().any(|a| a == "--game");

    // Settings arrive as one JSON document on stdin (the parent's in-memory settings).
    let settings: Settings = {
        use std::io::Read;
        let mut s = String::new();
        std::io::stdin().read_to_string(&mut s).ok();
        serde_json::from_str(&s).unwrap_or_else(|_| Config::load().settings)
    };
    let req = SessionRequest {
        addr,
        port,
        password,
        display_id,
        native,
        host_os,
        settings,
        hevc_available: true,
        size_override,
        bitrate_override,
        screen,
        second_screen: None,
    };

    let app = gtk::Application::builder()
        .application_id("org.uulan.uulan.session")
        .flags(gio::ApplicationFlags::NON_UNIQUE)
        .build();
    let state: Rc<RefCell<Option<Rc<State>>>> = Rc::new(RefCell::new(None));
    let args_state = state.clone();
    app.connect_activate(move |app| {
        if args_state.borrow().is_some() {
            return;
        }
        let splash = show_splash(app, &req.addr, req.port);
        let st = Rc::new(State {
            app: app.clone(),
            splash: RefCell::new(Some(splash)),
            session: RefCell::new(None),
            req: RefCell::new(req.clone()),
            connecting: RefCell::new(false),
            timer: RefCell::new(None),
        });
        *args_state.borrow_mut() = Some(st.clone());
        apply_css();
        start_connect(&st, req.clone(), remember, game);
    });
    app.run_with_args::<&str>(&["uulan-linux"]);
    Ok(())
}

fn show_splash(app: &gtk::Application, addr: &str, port: u16) -> gtk::ApplicationWindow {
    let win = gtk::ApplicationWindow::builder()
        .application(app)
        .title("uulan 远程桌面")
        .default_width(420)
        .default_height(120)
        .build();
    let label = gtk::Label::new(Some(&format!("正在连接 {addr}:{port}…")));
    win.set_child(Some(&label));
    win.present();
    win
}

fn initial_viewport(fullscreen: bool) -> (u16, u16) {
    if fullscreen {
        if let Some(display) = gtk::gdk::Display::default() {
            let monitors = display.monitors();
            if let Some(monitor) = monitors.item(0).and_downcast::<gtk::gdk::Monitor>() {
                let geometry = monitor.geometry();
                let scale = monitor.scale_factor().max(1);
                let w = geometry.width().saturating_mul(scale);
                let h = geometry.height().saturating_mul(scale);
                if let (Ok(w), Ok(h)) = (u16::try_from(w), u16::try_from(h)) {
                    if w > 0 && h > 0 {
                        return (w, h);
                    }
                }
            }
        }
    }
    (1280, 720)
}

fn start_connect(st: &Rc<State>, req: SessionRequest, remember: bool, game: bool) {
    if st.connecting.replace(true) {
        return;
    }
    let (tx, rx) = std::sync::mpsc::channel();
    let r = req.clone();
    let viewport = initial_viewport(r.settings.fullscreen);
    thread::Builder::new()
        .name("connect".into())
        .spawn(move || {
            let mut r = r;
            r.resolve_native();
            let mut params = r.params(game);
            params.viewport = Some(viewport);
            let res = uulan_core::net::connect(&r.addr, r.port, &params)
                .map(|c| (r, c))
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(res);
        })
        .expect("spawn connect thread");
    let weak = Rc::downgrade(st);
    if let Some(old) = st.timer.borrow_mut().take() {
        old.remove();
    }
    let timer = glib::timeout_add_local(Duration::from_millis(30), move || match rx.try_recv() {
        Ok(res) => {
            if let Some(st) = weak.upgrade() {
                st.connecting.replace(false);
                *st.timer.borrow_mut() = None;
                finish_connect(&st, res, remember, game);
            }
            glib::ControlFlow::Break
        }
        Err(TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(TryRecvError::Disconnected) => {
            if let Some(st) = weak.upgrade() {
                st.connecting.replace(false);
                *st.timer.borrow_mut() = None;
                emit(serde_json::json!({"event":"exit","error":"连接线程意外结束"}));
                st.app.quit();
            }
            glib::ControlFlow::Break
        }
    });
    *st.timer.borrow_mut() = Some(timer);
}

fn finish_connect(
    st: &Rc<State>,
    res: Result<(SessionRequest, uulan_core::net::Client), String>,
    remember: bool,
    game: bool,
) {
    let (req, client) = match res {
        Ok(v) => v,
        Err(msg) => {
            emit(serde_json::json!({"event":"exit","error":msg}));
            st.app.quit();
            return;
        }
    };
    let info = &client.info;
    let displays: Vec<serde_json::Value> = info
        .displays
        .iter()
        .map(|d| serde_json::json!({"id":d.id,"width":d.width,"height":d.height,"main":d.main,"name":d.name}))
        .collect();
    emit(serde_json::json!({
        "event":"connected",
        "host_name":info.host_name,
        "host_id":info.host_id,
        "host_os":info.host_os,
        "display_id":info.display_id,
        "displays":displays,
    }));
    if let Some(w) = st.splash.borrow_mut().take() {
        w.destroy();
    }
    Appearance::set_current(Config::load().ui.appearance);
    let weak = Rc::downgrade(st);
    let on_end = Rc::new(move |kind: SessionEndKind| {
        if let Some(st) = weak.upgrade() {
            end_session(&st, kind);
        }
    });
    let on_settings: gui_session::SettingsFn = Rc::new(move |before, after| {
        emit(serde_json::json!({
            "event": "settings_saved",
            "before": before,
            "after": after,
        }));
    });
    let session = gui_session::open_session(
        &st.app,
        1,
        req.clone(),
        client,
        remember,
        game,
        on_end,
        on_settings,
    );
    st.session.borrow_mut().replace(session);
    st.req.replace(req);
}

fn end_session(st: &Rc<State>, kind: SessionEndKind) {
    let old = st.session.borrow_mut().take();
    if let Some(s) = old {
        let was_closing = s.mark_closing();
        let win = s.window();
        drop(s);
        if !was_closing {
            win.destroy();
        }
    }
    match kind {
        SessionEndKind::Closed => {
            emit(serde_json::json!({"event":"exit"}));
            st.app.quit();
        }
        SessionEndKind::Disconnected(msg) => {
            emit(serde_json::json!({"event":"exit","error":msg}));
            st.app.quit();
        }
        SessionEndKind::Reconnect {
            req,
            remember,
            game,
        } => {
            let splash = show_splash(&st.app, &req.addr, req.port);
            st.splash.borrow_mut().replace(splash);
            st.req.replace(req.clone());
            start_connect(st, req, remember, game);
        }
    }
}
